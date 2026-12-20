//! Receipts for the authenticated attempt's submitted workspace operations.
use super::*;
use crate::error::{AppError, db};
use sha2::{Digest, Sha256};

tokio::task_local! {
    pub(crate) static CURRENT: Option<Operation>;
}

#[derive(Clone)]
pub(crate) struct Operation {
    attempt: Uuid,
    id: Uuid,
    digest: String,
}

pub(crate) struct Receipt {
    pub(crate) status: StatusCode,
    pub(crate) body: Value,
}

impl Receipt {
    pub(crate) fn into_response(self) -> Response {
        response(self.status, self.body)
    }
}

type Stored = (String, i16, Value);

async fn stored<'e>(
    conn: impl sqlx::Executor<'e, Database = Postgres>,
    attempt: Uuid,
    operation: Uuid,
) -> sqlx::Result<Option<Stored>> {
    sqlx::query_as("SELECT request_digest,http_status,response FROM task_workspace_request_operations WHERE attempt_id=$1 AND operation_id=$2")
        .bind(attempt).bind(operation).fetch_optional(conn).await
}

fn receipt((_, status, body): Stored) -> Receipt {
    Receipt {
        status: StatusCode::from_u16(status as u16).expect("stored HTTP status"),
        body,
    }
}

pub(crate) async fn lookup(
    tx: &mut Transaction<'_, Postgres>,
    attempt: Uuid,
    operation: Uuid,
) -> sqlx::Result<Option<Value>> {
    Ok(stored(&mut **tx, attempt, operation).await?.map(|stored| {
        let Receipt { status, body } = receipt(stored);
        if status.is_success() {
            json!({"operation_id":operation,"state":"confirmed","result":body})
        } else {
            json!({"operation_id":operation,"state":"rejected","http_status":status.as_u16(),"refusal":body})
        }
    }))
}

impl Operation {
    pub(crate) fn new(
        attempt: Uuid,
        request: &aq_command_registry::CommandRequest,
    ) -> Option<Self> {
        let id = request
            .operation_id
            .or_else(|| request.params.get("operation_id")?.as_str()?.parse().ok())?;
        let mut params = request.params.clone();
        if params.get("operation_id") == Some(&json!(id)) {
            params.remove("operation_id");
        }
        Some(Self::from_payload(attempt, id, json!(params), ""))
    }

    pub(crate) fn malformed(attempt: Uuid, payload: Value) -> Option<Self> {
        let id = payload.get("operation_id")?.as_str()?.parse().ok()?;
        Some(Self::from_payload(attempt, id, payload, "malformed:"))
    }

    fn from_payload(attempt: Uuid, id: Uuid, mut payload: Value, prefix: &str) -> Self {
        payload.sort_all_objects();
        Self {
            attempt,
            id,
            digest: format!("{prefix}{:x}", Sha256::digest(payload.to_string())),
        }
    }

    async fn replay_from<'e>(
        &self,
        conn: impl sqlx::Executor<'e, Database = Postgres>,
    ) -> std::result::Result<Option<Receipt>, AppError> {
        let saved = stored(conn, self.attempt, self.id).await.map_err(db)?;
        if let Some(saved) = &saved
            && saved.0 != self.digest
        {
            return Err(AppError::Conflict(
                "Workspace operation ID already used with different parameters".into(),
            ));
        }
        Ok(saved.map(receipt))
    }

    pub(crate) async fn replay(
        &self,
        s: &AppState,
    ) -> std::result::Result<Option<Receipt>, AppError> {
        self.replay_from(&s.store.pool).await
    }

    pub(crate) async fn lock_and_replay(
        &self,
        tx: &mut Transaction<'_, Postgres>,
    ) -> std::result::Result<Option<Receipt>, AppError> {
        aq_agent_grants::store::lock_operation(tx, self.id)
            .await
            .map_err(db)?;
        let replay = self.replay_from(&mut **tx).await?;
        if replay.is_none() {
            let used: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM task_workspace_request_operations WHERE operation_id=$1)
                     OR EXISTS(SELECT 1 FROM agent_graph_operations WHERE operation_id=$1)
                     OR EXISTS(SELECT 1 FROM dashboard_operations WHERE operation_id=$1)",
            )
            .bind(self.id)
            .fetch_one(&mut **tx)
            .await
            .map_err(db)?;
            if used {
                return Err(AppError::Conflict(
                    "Workspace operation ID already used".into(),
                ));
            }
        }
        Ok(replay)
    }

    pub(crate) async fn save(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        receipt: &Receipt,
    ) -> std::result::Result<(), AppError> {
        sqlx::query("INSERT INTO task_workspace_request_operations(attempt_id,operation_id,request_digest,http_status,response) VALUES($1,$2,$3,$4,$5)")
            .bind(self.attempt).bind(self.id).bind(&self.digest).bind(receipt.status.as_u16() as i16)
            .bind(&receipt.body).execute(&mut **tx).await.map_err(db)?;
        Ok(())
    }

    pub(crate) async fn retain_refusal(
        &self,
        s: &AppState,
        refused: Response,
    ) -> std::result::Result<Response, AppError> {
        let (parts, body) = refused.into_parts();
        let bytes = axum::body::to_bytes(body, 64 * 1024)
            .await
            .map_err(|_| AppError::Internal)?;
        let body = serde_json::from_slice::<Value>(&bytes)
            .ok()
            .filter(Value::is_object);
        let structured = body.is_some();
        let receipt = Receipt {
            status: parts.status,
            body: body.unwrap_or_else(
                || json!({"error":"invalid_request","message":String::from_utf8_lossy(&bytes)}),
            ),
        };
        let mut tx = s.store.pool.begin().await.map_err(db)?;
        // Take the receipt's foreign-key lock before the operation lock, in the
        // same order as a successful request that has fenced its attempt.
        sqlx::query("SELECT 1 FROM execution_attempts WHERE attempt_id=$1 FOR KEY SHARE")
            .bind(self.attempt)
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
        if let Some(existing) = self.lock_and_replay(&mut tx).await? {
            return Ok(existing.into_response());
        }
        self.save(&mut tx, &receipt).await?;
        tx.commit().await.map_err(db)?;
        if structured {
            Ok(Response::from_parts(parts, axum::body::Body::from(bytes)))
        } else {
            Ok(receipt.into_response())
        }
    }
}
