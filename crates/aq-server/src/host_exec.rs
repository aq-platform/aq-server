//! Admission, command audit, and replay for the global supervisor's host shell.
use crate::AppState;
use aq_agent_grants::{Refusal, RefusalCode};
use aq_command_registry::{CommandRequest, digest};
use aq_host_control::exec::{self, Request, Result as Outcome, Status};
use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction, types::Json as DbJson};
use std::{path::Path, time::Duration};
use tokio::{
    io::AsyncWriteExt,
    net::UnixStream,
    time::{interval, timeout},
};
use uuid::Uuid;

const COMMAND: &str = "host.exec";
const POLL: Duration = Duration::from_millis(150);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Call {
    operation_id: Uuid,
    reason: String,
    command: String,
    cwd: Option<String>,
}

impl Call {
    pub(crate) fn parse(mut request: CommandRequest) -> Option<Self> {
        for (key, value) in [
            ("operation_id", request.operation_id.map(|id| json!(id))),
            ("reason", request.reason.map(Value::String)),
        ] {
            if let Some(value) = value
                && request
                    .params
                    .insert(key.into(), value.clone())
                    .is_some_and(|old| old != value)
            {
                return None;
            }
        }
        let call: Self = serde_json::from_value(Value::Object(request.params)).ok()?;
        (!call.operation_id.is_nil()
            && !call.reason.trim().is_empty()
            && call.reason.len() <= 1024
            && !call.reason.contains('\0')
            && call.request().valid())
        .then_some(call)
    }

    fn request(&self) -> Request {
        Request {
            command: self.command.clone(),
            cwd: self.cwd.clone(),
        }
    }

    fn fields(&self) -> Value {
        json!({"command": self.command, "reason": self.reason, "cwd": self.cwd})
    }

    fn audit_fields(&self) -> Value {
        let redact = |text| aq_host_control::output::redact(text, &[]);
        json!({
            "command": redact(&self.command),
            "reason": redact(&self.reason),
            "cwd": self.cwd.as_deref().map(redact),
            "exit_code": null,
            "duration_ms": null,
            "output_digest": null,
            "status": "running",
        })
    }
}

enum Admission {
    Start,
    Replay,
    Conflict,
}

pub(crate) async fn invoke(state: &AppState, actor: Uuid, request: Uuid, call: Call) -> Response {
    let result = async {
        let pool = &state.store.pool;
        let socket = state
            .config
            .host_control
            .as_ref()
            .and_then(|host| host.exec_socket.as_deref());
        let operation = call.operation_id;
        let admission = admit(
            pool,
            actor,
            request,
            &call,
            socket,
            (state.clock)().timestamp_millis(),
        )
        .await?;
        match admission {
            Admission::Start => {
                let pool = pool.clone();
                let socket = socket.expect("admitted with socket").to_path_buf();
                tokio::spawn(async move {
                    let outcome = execute(&pool, operation, &socket, call.request()).await;
                    if let Err(error) = finish(&pool, operation, &outcome, false).await {
                        tracing::error!(%operation, %error, "could not settle host.exec");
                    }
                });
            }
            Admission::Replay => {}
            Admission::Conflict => {
                return Ok(crate::commands::refuse(
                    Refusal::error(
                        RefusalCode::OperationConflict,
                        COMMAND,
                        "The operation_id belongs to a different request.",
                    ),
                    request,
                ));
            }
        }
        let outcome = await_outcome(pool, operation).await?;
        let status = match outcome.status {
            Status::Disabled | Status::CredentialPath => StatusCode::FORBIDDEN,
            Status::InvalidCwd => StatusCode::BAD_REQUEST,
            Status::NotConfigured | Status::HostUnavailable => StatusCode::SERVICE_UNAVAILABLE,
            _ => StatusCode::OK,
        };
        let mut body = json!(outcome);
        body["operation_id"] = json!(operation);
        if !status.is_success() {
            body["error"] = json!(outcome.status.as_str());
        }
        Ok::<_, sqlx::Error>((status, [("Cache-Control", "no-store")], Json(body)).into_response())
    }
    .await;
    result.unwrap_or_else(|error| {
        tracing::error!(%request, %error, "host.exec audit or receipt unavailable");
        crate::commands::refuse(
            Refusal::error(
                RefusalCode::Internal,
                COMMAND,
                "The host execution audit or receipt is unavailable.",
            ),
            request,
        )
    })
}

async fn admit(
    pool: &PgPool,
    actor: Uuid,
    request: Uuid,
    call: &Call,
    socket: Option<&Path>,
    at_ms: i64,
) -> Result<Admission, sqlx::Error> {
    let mut tx = pool.begin().await?;
    // The disable trigger takes its conflicting lock on this row first.
    let enabled: bool = sqlx::query_scalar(
        "SELECT COALESCE(supervisor->>'host_exec_enabled' = '1', false) FROM role_settings WHERE singleton FOR SHARE",
    )
    .fetch_one(&mut *tx)
    .await?;
    let refusal = if !enabled {
        Some(Status::Disabled)
    } else if call.request().mentions_credentials(&[], None) {
        Some(Status::CredentialPath)
    } else if socket.is_none() {
        Some(Status::NotConfigured)
    } else {
        None
    };
    let outcome = refusal.map(|status| Outcome::empty(status, call.cwd.clone()));
    let hash = digest(&call.fields());
    let inserted = sqlx::query(
        "INSERT INTO host_exec_operations (operation_id, actor_id, request_digest, result)
         VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING",
    )
    .bind(call.operation_id)
    .bind(actor)
    .bind(&hash)
    .bind(outcome.as_ref().map(DbJson))
    .execute(&mut *tx)
    .await?;
    let (admission, outcome, refusal) = if inserted.rows_affected() == 1 {
        let admission = if outcome.is_none() {
            Admission::Start
        } else {
            Admission::Replay
        };
        (admission, outcome, refusal.map(Status::as_str))
    } else {
        let (original_actor, original_hash, result): (Uuid, String, Option<DbJson<Outcome>>) =
            sqlx::query_as("SELECT actor_id, request_digest, result FROM host_exec_operations WHERE operation_id=$1 FOR UPDATE")
                .bind(call.operation_id)
                .fetch_one(&mut *tx)
                .await?;
        if original_actor != actor || original_hash != hash {
            (Admission::Conflict, None, Some("operation_conflict"))
        } else {
            let result = result.map(|DbJson(result)| result);
            let refusal = result.as_ref().and_then(|r| refusal_code(r.status));
            (Admission::Replay, result, refusal)
        }
    };
    let mut target = call.audit_fields();
    if let Some(outcome) = outcome {
        project_audit(&mut target, &outcome);
    }
    if matches!(admission, Admission::Conflict) {
        target["status"] = json!("operation_conflict");
    }
    sqlx::query(
        "INSERT INTO command_audit
         (audit_id, recorded_at_ms, caller_kind, caller_id, command, grant_operation, target, decision, reason_code, operation_id, request_id)
         VALUES ($1, $2, 'supervisor', $3, 'host.exec', 'host.exec', $4, $5, $6, $7, $1)",
    )
    .bind(request)
    .bind(at_ms.max(0))
    .bind(actor)
    .bind(target)
    .bind(if refusal.is_some() { "deny" } else { "allow" })
    .bind(refusal)
    .bind(call.operation_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(admission)
}

fn refusal_code(status: Status) -> Option<&'static str> {
    match status {
        Status::Disabled | Status::CredentialPath | Status::InvalidCwd | Status::NotConfigured => {
            Some(status.as_str())
        }
        _ => None,
    }
}

fn project_audit(target: &mut Value, outcome: &Outcome) {
    target["exit_code"] = json!(outcome.exit_code);
    target["duration_ms"] = json!(outcome.duration_ms);
    target["status"] = json!(outcome.status.as_str());
    target["output_digest"] = json!(digest(&json!([outcome.stdout, outcome.stderr])));
    if let Some(cwd) = &outcome.cwd {
        target["cwd"] = json!(aq_host_control::output::redact(cwd, &[]));
    }
}

async fn finish(
    pool: &PgPool,
    id: Uuid,
    outcome: &Outcome,
    expired_only: bool,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    let actor = sqlx::query_scalar::<_, Uuid>(
        "UPDATE host_exec_operations SET result=$1 WHERE operation_id=$2 AND result IS NULL
         AND (NOT $3 OR expires_at <= clock_timestamp()) RETURNING actor_id",
    )
    .bind(DbJson(outcome))
    .bind(id)
    .bind(expired_only)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(actor) = actor {
        update_audit(&mut tx, id, actor, outcome).await?;
    }
    tx.commit().await
}

async fn update_audit(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    actor: Uuid,
    outcome: &Outcome,
) -> Result<(), sqlx::Error> {
    let mut fields = json!({});
    project_audit(&mut fields, outcome);
    sqlx::query(
        "UPDATE command_audit SET target=target || $3, reason_code=$4,
         decision=CASE WHEN $4::text IS NULL THEN 'allow' ELSE 'deny' END
         WHERE caller_kind='supervisor' AND caller_id=$2 AND command='host.exec'
         AND operation_id=$1 AND target->>'status'='running'",
    )
    .bind(id)
    .bind(actor)
    .bind(fields)
    .bind(refusal_code(outcome.status))
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn await_outcome(pool: &PgPool, id: Uuid) -> Result<Outcome, sqlx::Error> {
    let mut tick = interval(POLL);
    loop {
        tick.tick().await;
        let (result, expired): (Option<DbJson<Outcome>>, bool) = sqlx::query_as(
            "SELECT result, expires_at <= clock_timestamp() FROM host_exec_operations WHERE operation_id=$1",
        )
        .bind(id)
        .fetch_one(pool)
        .await?;
        if let Some(DbJson(outcome)) = result {
            return Ok(outcome);
        }
        if expired {
            finish(pool, id, &Outcome::empty(Status::Interrupted, None), true).await?;
        }
    }
}

pub(crate) async fn settle_expired(pool: &PgPool) -> Result<(), sqlx::Error> {
    let expired: Vec<Uuid> = sqlx::query_scalar(
        "SELECT operation_id FROM host_exec_operations WHERE result IS NULL
         AND expires_at <= clock_timestamp() ORDER BY expires_at LIMIT 32",
    )
    .fetch_all(pool)
    .await?;
    for id in expired {
        finish(pool, id, &Outcome::empty(Status::Interrupted, None), true).await?;
    }
    Ok(())
}

async fn execute(pool: &PgPool, id: Uuid, socket: &Path, request: Request) -> Outcome {
    let host = async {
        let stopped = || {
            sqlx::query_scalar::<_, bool>(
            "SELECT cancel_requested OR expires_at <= clock_timestamp() FROM host_exec_operations WHERE operation_id=$1",
        ).bind(id).fetch_one(pool)
        };
        if stopped().await.ok()? {
            return Some(Outcome::empty(Status::Cancelled, request.cwd.clone()));
        }
        let mut stream = UnixStream::connect(socket).await.ok()?;
        exec::write_frame(&mut stream, &request).await.ok()?;
        let (mut read, mut write) = stream.split();
        let receive = exec::read_frame(&mut read);
        tokio::pin!(receive);
        let watch = async {
            let mut tick = interval(POLL);
            loop {
                tick.tick().await;
                if stopped().await.unwrap_or(true) {
                    return;
                }
            }
        };
        tokio::select! {
            result = &mut receive => result.ok(),
            () = watch => {
                write.write_u8(1).await.ok()?;
                receive.await.ok()
            }
        }
    };
    timeout(exec::HOST_DEADLINE, host)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| Outcome::empty(Status::HostUnavailable, request.cwd))
}
