//! F5 human read: the owner lists and inspects agent question decisions
//! (`question-inbox-1`). Open lists pending questions oldest asked first;
//! closed lists answered ones most recently answered first. Cursors are the
//! shared opaque dashboard format, bound to the owner's current identity,
//! state, project and page size. Graph titles are best-effort and bounded:
//! an unavailable graph yields a null title, never a failed read. Items carry
//! a choice question's ordered options and chosen option, and the exact result
//! revision a question is linked to; `result_id` with `result_revision` lists
//! only the questions linked to exactly that revision.
use crate::{
    AppState,
    agent_access::human::{self as graph, ReadRuntime},
    authz::RequireOwner,
    dashboard_api::{
        contract::{
            QuestionAsker, QuestionDelivery, QuestionInboxDetail, QuestionInboxPage,
            QuestionInboxVersion, QuestionItem, QuestionKind, QuestionOption, QuestionResultLink,
            QuestionState,
        },
        cursor::{Binding, CursorCodec, CursorError},
        errors::ApiError,
    },
    store::User,
};
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, State, rejection::QueryRejection},
    http::StatusCode,
    response::IntoResponse,
    routing::get,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::Row;
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::sync::Semaphore;
use uuid::Uuid;

type Result<T> = std::result::Result<T, ApiError>;
pub const LIST_ROUTE: &str = "/api/questions/decisions";
pub const DETAIL_ROUTE: &str = "/api/questions/decisions/{id}";
const DEFAULT_LIMIT: u16 = 25;
const MAX_LIMIT: u16 = 50;
const CURSOR_TTL_MS: u64 = 300_000;
const BRIEF_TIMEOUT: Duration = Duration::from_secs(1);
const COLUMNS: &str = "decision_id,decision_revision,state,project_id,workspace_id,task_id,question,created_at_ms,expires_at_ms,answer,answered_at_ms,delivery,options,selected_option_id,result_id,result_revision";
/// Supervisor question columns, read through `to_jsonb` so a store that
/// predates them (a fixture profile below migration 256) reads them as null.
const ASKER: &str = "to_jsonb(question_decisions)->>'asked_by' AS asked_by,to_jsonb(question_decisions)->>'recommended_option_id' AS recommended_option_id,to_jsonb(question_decisions)->>'recommendation_reason' AS recommendation_reason";
fn columns() -> String {
    format!("{COLUMNS},{ASKER},{}", super::CHECKPOINT_JSON)
}

struct Runtime {
    codec: CursorCodec,
    permits: Semaphore,
}

pub fn admin_routes() -> Router<AppState> {
    Router::new()
        .route(LIST_ROUTE, get(list_http))
        .route(DETAIL_ROUTE, get(detail_http))
        .layer(Extension(Arc::new(Runtime {
            codec: CursorCodec::default(),
            permits: Semaphore::new(4),
        })))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum InboxState {
    #[default]
    Open,
    Closed,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    #[serde(default)]
    state: InboxState,
    /// Only this owner's explicitly hidden, still pending supervisor questions.
    #[serde(default)]
    dismissed_only: bool,
    limit: Option<u16>,
    project_id: Option<Uuid>,
    cursor: Option<String>,
    /// With `result_revision`: only questions linked to exactly this revision.
    result_id: Option<Uuid>,
    result_revision: Option<String>,
}
impl ListQuery {
    /// Both result filter parameters, or neither.
    fn result(&self) -> Result<Option<(Uuid, &str)>> {
        match (self.result_id, self.result_revision.as_deref()) {
            (None, None) => Ok(None),
            (Some(id), Some(revision))
                if !id.is_nil() && aq_wait_engine::question::valid_result_revision(revision) =>
            {
                Ok(Some((id, revision)))
            }
            _ => Err(ApiError::invalid()),
        }
    }
}

fn now(state: &AppState) -> Result<u64> {
    u64::try_from((state.clock)().timestamp_millis()).map_err(|_| ApiError::unavailable())
}
fn restart() -> ApiError {
    ApiError::new(
        StatusCode::GONE,
        "cursor_restart_required",
        "Restart this list; preserve your reading anchor",
    )
}
fn cursor_error(error: CursorError) -> ApiError {
    match error {
        CursorError::RestartRequired => restart(),
        CursorError::AuthorizationChanged => ApiError::new(
            StatusCode::FORBIDDEN,
            "authorization_changed",
            "Your access changed; reconnect to AQ",
        ),
        CursorError::Unavailable => ApiError::unavailable(),
    }
}
/// The owner's full current identity partitions cursors, not only the user ID.
fn binding(user: &User, query: &ListQuery, limit: u16) -> Result<Binding> {
    use sha2::Digest;
    let partition = hex::encode(sha2::Sha256::digest(
        serde_json::to_vec(&json!([user.role, user.email, user.issuer, user.subject]))
            .map_err(|_| ApiError::unavailable())?,
    ));
    let (state, sort) = match query.state {
        InboxState::Open => ("open", "asked_asc_id_asc"),
        InboxState::Closed => ("closed", "answered_desc_id_desc"),
    };
    let mut filters = json!({"state": state});
    if query.dismissed_only {
        filters["dismissed_only"] = json!(true);
    }
    if let Some((id, revision)) = query.result()? {
        filters["result"] = json!([id, revision]);
    }
    Ok(Binding {
        principal: user.id,
        authorization_partition: partition,
        scope: json!({"project_id": query.project_id}),
        filters,
        sort: sort.into(),
        page_size: limit,
        resource: "questions".into(),
    })
}
fn position(value: &str) -> Result<(i64, Uuid)> {
    let (at, id) = value.split_once(':').ok_or_else(restart)?;
    Ok((
        at.parse().map_err(|_| restart())?,
        id.parse().map_err(|_| restart())?,
    ))
}

/// Per-request graph title cache: one bounded read per distinct task; the
/// first timeout stops further reads for this request.
struct Titles {
    state: AppState,
    actor: User,
    runtime: Option<ReadRuntime>,
    cache: HashMap<Uuid, Option<String>>,
    down: bool,
}
impl Titles {
    fn new(state: &AppState, actor: &User) -> Self {
        Self {
            state: state.clone(),
            actor: actor.clone(),
            runtime: state
                .agent_access
                .is_some()
                .then(|| ReadRuntime::with_pool(state.store.pool.clone())),
            cache: HashMap::new(),
            down: false,
        }
    }
    async fn get(&mut self, project: Uuid, task: Option<Uuid>) -> Option<String> {
        let task = task?;
        let runtime = self.runtime.as_ref()?;
        if let Some(hit) = self.cache.get(&task) {
            return hit.clone();
        }
        if self.down {
            return None;
        }
        let title = match tokio::time::timeout(
            BRIEF_TIMEOUT,
            graph::task_brief(&self.state, runtime, &self.actor, project, task),
        )
        .await
        {
            Ok(Ok(brief)) => brief.title.filter(|t| t.len() <= 4096),
            Ok(Err(_)) => None,
            Err(_) => {
                self.down = true;
                None
            }
        };
        self.cache.insert(task, title.clone());
        title
    }
}

fn item(row: &sqlx::postgres::PgRow, task_title: Option<String>) -> Result<QuestionItem> {
    let ms = |v: i64| u64::try_from(v).map_err(|_| ApiError::unavailable());
    let state = match row.get::<String, _>("state").as_str() {
        "pending" => QuestionState::Pending,
        "answered" => QuestionState::Answered,
        _ => return Err(ApiError::unavailable()),
    };
    let delivery = row
        .get::<Option<Value>, _>("delivery")
        .map(serde_json::from_value::<QuestionDelivery>)
        .transpose()
        .map_err(|_| ApiError::unavailable())?;
    let answered_at_ms = row
        .get::<Option<i64>, _>("answered_at_ms")
        .map(ms)
        .transpose()?;
    let shape = super::shape(row);
    let options = shape.options.map(|options| {
        options
            .into_iter()
            .map(|o| QuestionOption {
                option_id: o.option_id,
                label: o.label,
                workspace_approval: o.workspace_approval.map(|scope| {
                    crate::dashboard_api::contract::QuestionWorkspaceApproval {
                        home_project_id: scope.home_project_id,
                        task_id: scope.task_id,
                        workspace_id: scope.workspace_id,
                        target_project_id: scope.target_project_id,
                        target_project_revision: scope.target_project_revision,
                        access: scope.access,
                    }
                }),
            })
            .collect()
    });
    let result = shape.result.map(|r| QuestionResultLink {
        result_id: r.result_id,
        revision: r.revision,
    });
    let checkpoint = row
        .get::<Option<Value>, _>("checkpoint")
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_| ApiError::unavailable())?;
    let asked_by = match row.get::<Option<String>, _>("asked_by").as_deref() {
        None => None,
        Some("global_supervisor") => Some(QuestionAsker::GlobalSupervisor),
        Some("project_supervisor") => Some(QuestionAsker::ProjectSupervisor),
        Some(_) => return Err(ApiError::unavailable()),
    };
    Ok(QuestionItem {
        kind: QuestionKind::Question,
        decision_id: row.get("decision_id"),
        decision_revision: row.get::<i64, _>("decision_revision").to_string(),
        state,
        project_id: row.get("project_id"),
        workspace_id: row.get("workspace_id"),
        task_id: row.get("task_id"),
        task_title,
        question: row.get("question"),
        asked_at_ms: ms(row.get("created_at_ms"))?,
        expires_at_ms: ms(row.get("expires_at_ms"))?,
        answer: row.get("answer"),
        answered_at_ms,
        delivery,
        options,
        selected_option_id: row.get("selected_option_id"),
        result,
        checkpoint,
        asked_by,
        recommended_option_id: row.get("recommended_option_id"),
        recommendation_reason: row.get("recommendation_reason"),
    })
}

/// Applied both when writing the dismissal and when reading it. A new
/// review on the same task makes the question visible again. Older stores
/// without supervisor questions have no rows with a null attempt.
pub(crate) const DISMISSIBLE: &str = "
    question_decisions.attempt_id IS NULL
    AND to_jsonb(question_decisions)->>'asked_by' IN ('global_supervisor','project_supervisor')
    AND question_decisions.result_id IS NULL
    AND NOT EXISTS (SELECT 1 FROM question_checkpoints c
        WHERE c.decision_id=question_decisions.decision_id)
    AND NOT EXISTS (SELECT 1 FROM human_decision_requests h JOIN review_subjects s USING(subject_digest)
        WHERE h.state='pending' AND (h.decision_id=question_decisions.decision_id
          OR s.report_id=question_decisions.decision_id OR s.task_id=question_decisions.decision_id
          OR s.task_id=question_decisions.task_id))";

/// Shared with the Overview question count. A plain question: reminder
/// dismissal deliberately has no effect on the owner's inbox.
pub(crate) fn dismissed(principal: &'static str) -> String {
    format!("EXISTS (SELECT 1 FROM dashboard_attention_dismissals d
        WHERE d.principal_id={principal}
        AND d.attention_id='supervisor_question:'||question_decisions.decision_id::text||':'||question_decisions.project_id::text
        AND d.expected_revision=question_decisions.decision_revision::text
        AND {DISMISSIBLE})")
}

impl ListQuery {
    async fn rows(
        &self,
        pool: &sqlx::PgPool,
        principal: Uuid,
        after: Option<(i64, Uuid)>,
        limit: u16,
    ) -> Result<(Vec<sqlx::postgres::PgRow>, &'static str)> {
        let (filter, order, key) = match self.state {
            InboxState::Open => (
                "state='pending' AND ($2::bigint IS NULL OR (created_at_ms,decision_id)>($2,$3))",
                "created_at_ms,decision_id",
                "created_at_ms",
            ),
            InboxState::Closed => (
                "state='answered' AND ($2::bigint IS NULL OR (answered_at_ms,decision_id)<($2,$3))",
                "answered_at_ms DESC,decision_id DESC",
                "answered_at_ms",
            ),
        };
        let result = self.result()?;
        let owner_inbox = self.state == InboxState::Open
            && result.is_none()
            && aq_supervisor_control::read::acting_supervisor().is_none();
        if self.dismissed_only && !owner_inbox {
            return Err(ApiError::invalid());
        }
        let sql = format!(
            "SELECT {} FROM question_decisions WHERE ($1::uuid IS NULL OR project_id=$1)
             AND ($5::uuid IS NULL OR (result_id=$5 AND result_revision=$6)) AND {filter}
             AND ($7::uuid IS NULL OR ({})=$8) ORDER BY {order} LIMIT $4",
            columns(),
            dismissed("$7")
        );
        let rows = sqlx::query(&sql)
            .bind(self.project_id)
            .bind(after.map(|(at, _)| at))
            .bind(after.map(|(_, id)| id))
            .bind(i64::from(limit) + 1)
            .bind(result.map(|(id, _)| id))
            .bind(result.map(|(_, revision)| revision))
            .bind(owner_inbox.then_some(principal))
            .bind(self.dismissed_only)
            .fetch_all(pool)
            .await
            .map_err(|_| ApiError::unavailable())?;
        Ok((rows, key))
    }
}

async fn list(
    state: &AppState,
    runtime: &Runtime,
    user: &User,
    query: &ListQuery,
) -> Result<QuestionInboxPage> {
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT);
    if !(1..=MAX_LIMIT).contains(&limit) || query.project_id.is_some_and(|p| p.is_nil()) {
        return Err(ApiError::invalid());
    }
    query.result()?;
    let bind = binding(user, query, limit)?;
    let at = now(state)?;
    let (after, expires) = match &query.cursor {
        Some(token) => {
            let pos = runtime
                .codec
                .decode(token, &bind, at)
                .map_err(cursor_error)?;
            (Some(position(&pos.position)?), pos.expires)
        }
        None => (None, at + CURSOR_TTL_MS),
    };
    let (rows, key) = query.rows(&state.store.pool, user.id, after, limit).await?;
    let more = rows.len() > usize::from(limit);
    let page = &rows[..rows.len().min(usize::from(limit))];
    let mut titles = Titles::new(state, user);
    let mut items = Vec::with_capacity(page.len());
    for row in page {
        let title = titles.get(row.get("project_id"), row.get("task_id")).await;
        items.push(item(row, title)?);
    }
    let next_cursor = match page.last() {
        Some(last) if more => Some(
            runtime
                .codec
                .encode(bind.position(
                    "keyset",
                    &format!(
                        "{}:{}",
                        last.get::<i64, _>(key),
                        last.get::<Uuid, _>("decision_id")
                    ),
                    at..expires,
                ))
                .map_err(cursor_error)?,
        ),
        _ => None,
    };
    Ok(QuestionInboxPage {
        api_version: QuestionInboxVersion::V1,
        server_time_ms: now(state)?,
        items,
        next_cursor,
    })
}

async fn detail(state: &AppState, user: &User, id: Uuid) -> Result<QuestionInboxDetail> {
    let row = sqlx::query(&format!(
        "SELECT {} FROM question_decisions WHERE decision_id=$1 AND state<>'closed'",
        columns()
    ))
    .bind(id)
    .fetch_optional(&state.store.pool)
    .await
    .map_err(|_| ApiError::unavailable())?
    .ok_or_else(|| ApiError::for_status(StatusCode::NOT_FOUND))?;
    let title = Titles::new(state, user)
        .get(row.get("project_id"), row.get("task_id"))
        .await;
    Ok(QuestionInboxDetail {
        api_version: QuestionInboxVersion::V1,
        server_time_ms: now(state)?,
        item: item(&row, title)?,
    })
}

type JsonResponse<T> = ([(&'static str, &'static str); 1], Json<T>);
fn bounded<T: serde::Serialize>(value: T) -> Result<JsonResponse<T>> {
    let bytes = serde_json::to_vec(&value).map_err(|_| ApiError::unavailable())?;
    if bytes.len() > 1_048_576 {
        return Err(ApiError::unavailable());
    }
    Ok(([("cache-control", "no-store")], Json(value)))
}
impl Runtime {
    async fn read<T: serde::Serialize>(
        &self,
        timeout: Duration,
        read: impl std::future::Future<Output = Result<T>>,
    ) -> Result<JsonResponse<T>> {
        let _permit = self
            .permits
            .try_acquire()
            .map_err(|_| ApiError::for_status(StatusCode::TOO_MANY_REQUESTS))?;
        let value = tokio::time::timeout(timeout, read)
            .await
            .map_err(|_| ApiError::unavailable())??;
        bounded(value)
    }
}
async fn list_http(
    State(state): State<AppState>,
    RequireOwner(user): RequireOwner,
    Extension(runtime): Extension<Arc<Runtime>>,
    query: std::result::Result<Query<ListQuery>, QueryRejection>,
) -> Result<impl IntoResponse> {
    let Query(query) = query.map_err(|_| ApiError::invalid())?;
    runtime
        .read(
            Duration::from_secs(5),
            list(&state, &runtime, &user, &query),
        )
        .await
}
async fn detail_http(
    State(state): State<AppState>,
    RequireOwner(user): RequireOwner,
    Extension(runtime): Extension<Arc<Runtime>>,
    id: std::result::Result<Path<Uuid>, axum::extract::rejection::PathRejection>,
) -> Result<impl IntoResponse> {
    let Path(id) = id.map_err(|_| ApiError::invalid())?;
    runtime
        .read(Duration::from_secs(3), detail(&state, &user, id))
        .await
}
