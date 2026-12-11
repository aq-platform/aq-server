pub use aq_manual_sessions::Auth;
use aq_manual_sessions::Error;
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, State},
    http::{HeaderMap, StatusCode},
    routing::get,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgPool, Row};
use uuid::Uuid;
type Result<T> = std::result::Result<T, Error>;
#[derive(Clone)]
pub struct Service {
    pub(crate) pool: PgPool,
    pub(crate) owner: Auth,
}
impl Service {
    pub fn new(pool: PgPool, owner: Auth) -> Self {
        Self { pool, owner }
    }
    pub fn routes<S: Clone + Send + Sync + 'static>(&self) -> Router<S> {
        let routes = Router::new()
            .route("/api/supervisors", get(list))
            .route(
                "/api/supervisors/{id}/control",
                axum::routing::post(control),
            )
            .route(
                "/api/supervisors/{id}/operations/{operation}",
                get(operation),
            );

        let routes = routes
            .merge(crate::global_tools::routes())
            .merge(crate::panes::routes());
        routes
            .layer(DefaultBodyLimit::max(16384))
            .with_state(self.clone())
    }
}
fn invalid(message: &'static str) -> Error {
    Error(StatusCode::BAD_REQUEST, message)
}
fn conflict(message: &'static str) -> Error {
    Error(StatusCode::CONFLICT, message)
}
fn missing() -> Error {
    Error(StatusCode::NOT_FOUND, "Supervisor not found")
}
/// Whether a profile's harness can launch the selected provider and effort.
pub fn supports_profile(profile: &Value) -> bool {
    supports_settings(
        profile["provider"].as_str().unwrap_or_default(),
        profile["harness"].as_str().unwrap_or_default(),
        profile["reasoning"].as_str().unwrap_or_default(),
    )
}

/// Whether a supervisor harness can launch the provider with the given effort.
pub fn supports_settings(provider: &str, harness: &str, reasoning: &str) -> bool {
    matches!(
        (provider, harness, reasoning),
        ("openai", "codex", "low" | "medium" | "high")
            | (
                "anthropic",
                "claude",
                "default" | "off" | "low" | "medium" | "high" | "xhigh" | "max"
            )
    )
}

/// Resolve a saved supervisor choice against the current role snapshot.
pub async fn resolve_stored(
    pool: &PgPool,
    profile: &Value,
) -> Result<std::result::Result<String, String>> {
    let resolved = aq_manual_sessions::intelligence::resolve_stored(pool, profile).await?;
    Ok(resolved.and_then(|digest| {
        if supports_profile(profile) {
            Ok(digest)
        } else {
            Err("its candidate is unsupported by the supervisor; choose a level".into())
        }
    }))
}

pub(crate) async fn choices(pool: &PgPool) -> Result<Vec<Value>> {
    Ok(aq_manual_sessions::intelligence::choices(pool)
        .await?
        .into_iter()
        .filter(supports_profile)
        .collect())
}

/// What a control stores of a choice: the level and the candidate, and no
/// snapshot. It is resolved against the active snapshot when read or started.
pub(crate) fn stored(mut choice: Value) -> Value {
    if let Some(fields) = choice.as_object_mut() {
        fields.remove("snapshot_digest");
    }
    choice
}
async fn list(State(s): State<Service>, headers: HeaderMap) -> Result<Json<Value>> {
    (s.owner)(headers).await?;

    let rows: Vec<Value> = {
        let (limits, _) = aq_role_settings::supervisor_limits(&s.pool)
            .await
            .map_err(|_| {
                Error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Supervisor Settings unavailable",
                )
            })?;
        sqlx::query_scalar("SELECT jsonb_build_object('id',c.conversation_id,'actor_id',c.actor_id,'project_id',i.project_id,'label',COALESCE(p.label,'Global supervisor'),'enabled',c.enabled,'revision',c.revision,'profile',c.profile,'phase',CASE WHEN NOT c.enabled AND (r.phase IS NULL OR r.phase='stopped') THEN 'stopped' WHEN r.heartbeat_at_ms IS NULL OR r.heartbeat_at_ms<$1 THEN 'unavailable' WHEN r.last_error IS NOT NULL THEN 'degraded' ELSE r.phase END,'stage',COALESCE(r.last_restart_reason,r.phase,'Supervisor service is unavailable'),'observed_at_ms',r.heartbeat_at_ms,'generation',NULL,'session_id',c.session_id,'last_error',r.last_error,'running_since_ms',CASE WHEN r.phase='running' THEN r.started_at_ms END,'restarts',COALESCE(r.restarts,0),'unread_count',(SELECT count(*) FROM mailbox_messages m LEFT JOIN supervisor_inbox_receipts receipt USING(message_id) WHERE m.thread_id=i.inbox_id AND receipt.disposition IS DISTINCT FROM 'read'),'open_findings',COALESCE((SELECT jsonb_array_length(d.findings) FROM supervisor_digests d WHERE d.conversation_id=c.conversation_id ORDER BY composed_at_ms DESC LIMIT 1),0),'last_command',(SELECT to_jsonb(a) FROM supervisor_actions a WHERE a.conversation_id=c.conversation_id ORDER BY recorded_at_ms DESC,audit_id DESC LIMIT 1)) FROM supervisor_controls c JOIN supervisor_conversation_ids i USING(conversation_id) LEFT JOIN project_supervisor_conversations p USING(conversation_id) LEFT JOIN supervisor_sessions r USING(conversation_id) ORDER BY i.project_id IS NOT NULL,p.label,c.conversation_id")
            .bind(chrono::Utc::now().timestamp_millis().saturating_sub(limits.heartbeat_stale_ms as i64)).fetch_all(&s.pool).await?
    };
    let profiles = choices(&s.pool).await?;
    // A stored choice is resolved against the active snapshot on every read:
    // a supervisor whose level is gone, or no longer lists its candidate,
    // keeps its control and says why it is not running.
    let mut rows = rows;
    for row in &mut rows {
        if row["profile"].is_null() {
            continue;
        }
        let resolved = resolve_stored(&s.pool, &row["profile"]).await?;
        if let Err(reason) = resolved {
            row["unavailable_reason"] = json!(reason);
        }
    }
    Ok(Json(
        json!({"supervisors":rows,"profiles":profiles,"server_time_ms":chrono::Utc::now().timestamp_millis()}),
    ))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Control {
    operation_id: Uuid,
    expected_revision: u64,
    enabled: bool,
    #[serde(default)]
    intelligence_profile: Option<aq_manual_sessions::intelligence::Selection>,
}
impl Control {
    fn validate(&self, id: Uuid) -> Result<()> {
        if [id, self.operation_id].iter().any(Uuid::is_nil)
            || self.expected_revision >= i64::MAX as u64
        {
            return Err(invalid("Invalid supervisor control identity"));
        }
        Ok(())
    }
}
async fn control(
    State(s): State<Service>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(v): Json<Control>,
) -> Result<Json<Value>> {
    let actor = (s.owner)(headers).await?;
    v.validate(id)?;
    let request = json!({"conversation_id":id,"expected_revision":v.expected_revision,"enabled":v.enabled,"intelligence_profile":v.intelligence_profile});
    let mut tx = s.pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(109109)")
        .execute(&mut *tx)
        .await?;
    if let Some(receipt) = replay_control(&mut tx, v.operation_id, actor, &request).await? {
        return Ok(Json(receipt));
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM supervisor_control_operations")
        .fetch_one(&mut *tx)
        .await?;
    if count >= 4096 {
        return Err(conflict("Supervisor control history needs maintenance"));
    }
    let current = sqlx::query(
        "SELECT revision,profile FROM supervisor_controls WHERE conversation_id=$1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(missing)?;
    if current.get::<i64, _>("revision") != v.expected_revision as i64 {
        return Err(conflict(
            "Supervisor settings changed; refresh before retrying",
        ));
    }
    if v.enabled && deleted_project(&mut tx, id).await? {
        return Err(conflict("The supervisor's project is deleted"));
    }
    let profile = resolve_control_profile(&s.pool, &v, &current).await?;
    if v.enabled && profile.is_null() {
        return Err(invalid("Choose a supervisor intelligence profile"));
    }
    let at = chrono::Utc::now().timestamp_millis();
    let receipt = json!({"operation_id":v.operation_id,"conversation_id":id,"revision":v.expected_revision+1,"enabled":v.enabled,"profile":profile});
    if !owner_approves(&mut tx, actor).await? {
        return Err(Error(
            StatusCode::FORBIDDEN,
            "Current owner authorization is required",
        ));
    }
    let change = ControlChange {
        id,
        enabled: v.enabled,
        revision: v.expected_revision as i64 + 1,
        profile: &profile,
        actor,
        operation_id: v.operation_id,
        request: &request,
        receipt: &receipt,
        at_ms: at,
    };
    store_control(&mut tx, change).await?;
    tx.commit().await?;
    Ok(Json(receipt))
}

/// `project.delete` stopped the supervisor of a deleted project for good.
pub(crate) async fn deleted_project(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: Uuid,
) -> sqlx::Result<bool> {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM project_supervisor_conversations p JOIN project_execution_bindings b USING(project_id) WHERE p.conversation_id=$1 AND to_jsonb(b)->>'deleted' IS NOT NULL)")
        .bind(id)
        .fetch_one(&mut **tx)
        .await
}

/// Whether `actor` is an owner now; the share lock holds that until commit.
pub(crate) async fn owner_approves(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    actor: Uuid,
) -> sqlx::Result<bool> {
    let approved: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM users WHERE id=$1 AND role='owner' FOR SHARE")
            .bind(actor)
            .fetch_optional(&mut **tx)
            .await?;
    Ok(approved.is_some())
}

/// One applied control change and its receipt row.
pub(crate) struct ControlChange<'a> {
    pub id: Uuid,
    pub enabled: bool,
    pub revision: i64,
    pub profile: &'a Value,
    /// The approving owner.
    pub actor: Uuid,
    pub operation_id: Uuid,
    pub request: &'a Value,
    pub receipt: &'a Value,
    pub at_ms: i64,
}

pub(crate) async fn store_control(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    change: ControlChange<'_>,
) -> sqlx::Result<()> {
    let profile = (!change.profile.is_null()).then_some(change.profile);
    sqlx::query("UPDATE supervisor_controls SET enabled=$2,revision=$3,profile=$4,approved_by=$5,updated_at_ms=$6 WHERE conversation_id=$1")
        .bind(change.id).bind(change.enabled).bind(change.revision).bind(profile)
        .bind(change.actor).bind(change.at_ms).execute(&mut **tx).await?;
    sqlx::query("INSERT INTO supervisor_control_operations(operation_id,actor_id,request,receipt,created_at_ms) VALUES($1,$2,$3,$4,$5)")
        .bind(change.operation_id).bind(change.actor).bind(change.request).bind(change.receipt)
        .bind(change.at_ms).execute(&mut **tx).await?;
    Ok(())
}
pub(crate) async fn replay_control(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    op: Uuid,
    actor: Uuid,
    request: &Value,
) -> Result<Option<Value>> {
    if let Some(old) = sqlx::query(
        "SELECT actor_id,request,receipt FROM supervisor_control_operations WHERE operation_id=$1",
    )
    .bind(op)
    .fetch_optional(&mut **tx)
    .await?
    {
        if old.get::<Uuid, _>("actor_id") != actor || &old.get::<Value, _>("request") != request {
            return Err(conflict("Supervisor control identity is already used"));
        }
        return Ok(Some(old.get("receipt")));
    }
    Ok(None)
}

async fn resolve_control_profile(
    pool: &PgPool,
    control: &Control,
    current: &sqlx::postgres::PgRow,
) -> Result<Value> {
    Ok(if let Some(selected) = &control.intelligence_profile {
        choices(pool)
            .await?
            .into_iter()
            .find(|p| {
                p["profile_id"] == selected.profile_id && p["candidate_id"] == selected.candidate_id
            })
            .map(stored)
            .ok_or_else(|| {
                conflict("Intelligence profile changed or is unavailable; select it again")
            })?
    } else {
        current
            .get::<Option<Value>, _>("profile")
            .unwrap_or(Value::Null)
    })
}

async fn operation(
    State(s): State<Service>,
    headers: HeaderMap,
    Path((id, operation)): Path<(Uuid, Uuid)>,
) -> Result<Json<Value>> {
    let actor = (s.owner)(headers).await?;
    let receipt:Option<Value>=sqlx::query_scalar("SELECT receipt FROM supervisor_control_operations WHERE operation_id=$1 AND actor_id=$2 AND request->>'conversation_id'=$3").bind(operation).bind(actor).bind(id.to_string()).fetch_optional(&s.pool).await?;
    Ok(Json(receipt.ok_or_else(missing)?))
}
