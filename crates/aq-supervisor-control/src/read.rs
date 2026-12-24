//! Supervisor authentication and delegation shared by the owner bridge: the
//! bearer, the approving owner, and the project scope of evidence reads. The
//! extensions cannot be supplied over HTTP.
use aq_manual_sessions::Error;
use axum::{
    http::{HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
};
use sqlx::{Postgres, Row, Transaction};
use std::{future::Future, pin::Pin, sync::Arc};
use uuid::Uuid;

/// Shared bounded inbox page used by the API and wake notices.
pub mod inbox;

#[derive(Clone)]
pub struct ReadOwner {
    pub id: Uuid,
    pub email: String,
    pub issuer: Option<String>,
    pub subject: Option<String>,
}
pub struct Permit {
    pub owner: ReadOwner,
    pub project: Option<Uuid>,
    /// The authenticated supervisor acting as `owner`.
    pub supervisor: DelegatedSupervisor,
    pub guard: Transaction<'static, Postgres>,
    pub(crate) credential_digest: String,
}
/// The supervisor behind a delegated request: its actor, and its project when
/// it is a project supervisor. Set beside [`ReadOwner`] by the in-process
/// bridges, never from HTTP input, so an owner handler can tell a supervisor
/// acting as the owner from the owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DelegatedSupervisor {
    pub actor_id: Uuid,
    pub project_id: Option<Uuid>,
}
tokio::task_local! {
    /// The supervisor while a bridged owner request runs, for owner code that
    /// sees neither the request nor its extensions (action adapters).
    pub static DELEGATED_SUPERVISOR: DelegatedSupervisor;
}
/// The supervisor a delegated request acts for: the request extension, or a
/// bridged request's [`DELEGATED_SUPERVISOR`].
pub fn delegated_supervisor(extensions: &axum::http::Extensions) -> Option<DelegatedSupervisor> {
    extensions
        .get::<DelegatedSupervisor>()
        .copied()
        .or_else(acting_supervisor)
}
/// The supervisor the running bridged request acts for, if any.
pub fn acting_supervisor() -> Option<DelegatedSupervisor> {
    DELEGATED_SUPERVISOR.try_with(|s| *s).ok()
}
/// Passed only to handlers that have cleared the project ownership gate.
#[derive(Clone)]
pub struct ProjectScope;
pub type Auth = Arc<
    dyn Fn(HeaderMap) -> Pin<Box<dyn Future<Output = Result<Permit, Error>> + Send>> + Send + Sync,
>;
/// The owner a trusted in-process caller vouches for: the request extension,
/// or a bridged request's [`crate::owner::DELEGATED_OWNER`].
pub fn delegated(extensions: &axum::http::Extensions) -> Option<ReadOwner> {
    extensions
        .get::<ReadOwner>()
        .cloned()
        .or_else(|| crate::owner::DELEGATED_OWNER.try_with(Clone::clone).ok())
}
pub async fn owner(tx: &mut Transaction<'_, Postgres>, actor: Uuid) -> Result<ReadOwner, Error> {
    let row = sqlx::query("SELECT u.id,u.email,u.issuer,u.subject FROM supervisor_controls c JOIN users u ON u.id=c.approved_by WHERE c.actor_id=$1 AND c.enabled AND u.role='owner' FOR SHARE OF c,u")
        .bind(actor).fetch_optional(&mut **tx).await?.ok_or(Error(StatusCode::FORBIDDEN,"Supervisor owner authorization is unavailable"))?;
    Ok(ReadOwner {
        id: row.get("id"),
        email: row.get("email"),
        issuer: row.get("issuer"),
        subject: row.get("subject"),
    })
}
/// A refusal of the supervisor API. Its own error code, so a supervisor
/// can tell it from a manual-session refusal.
pub struct Refused(pub StatusCode, pub &'static str);
impl IntoResponse for Refused {
    fn into_response(self) -> Response {
        (
            self.0,
            axum::Json(serde_json::json!({"error":"supervisor_refused","message":self.1})),
        )
            .into_response()
    }
}
impl From<Error> for Refused {
    fn from(e: Error) -> Self {
        Self(e.0, e.1)
    }
}
const OTHER_PROJECT: Refused = Refused(
    StatusCode::FORBIDDEN,
    "Project supervisor cannot read another project",
);
/// Whether project `$1` has a non-nil Graph workspace no other project shares.
pub(crate) const OWN_WORKSPACE: &str = "SELECT EXISTS(SELECT 1 FROM project_execution_bindings b WHERE b.project_id=$1 AND b.binding->>'graph_workspace_id'<>'00000000-0000-0000-0000-000000000000' AND NOT EXISTS(SELECT 1 FROM project_execution_bindings o WHERE o.project_id<>b.project_id AND o.binding->>'graph_workspace_id'=b.binding->>'graph_workspace_id'))";
/// An evidence read through the owner bridge. These paths name no project:
/// the project a supervisor may read is the one recorded in storage.
#[derive(Debug, PartialEq)]
pub(crate) enum Evidence {
    /// A metadata list or Dashboard feed narrowed to the project.
    Results { metadata: bool },
    /// One result revision, by the result's or report's ID.
    Result { id: Uuid, metadata: bool },
    /// One profiled attempt, by its immutable launch's ID.
    Attempt(Uuid),
}
/// The evidence a `GET` or `HEAD` of owner `path` reads, if any.
pub(crate) fn evidence(method: &Method, path: &str) -> Option<Evidence> {
    if method != Method::GET && method != Method::HEAD {
        return None;
    }
    let parts = path.trim_start_matches('/').split('/').collect::<Vec<_>>();
    match parts.as_slice() {
        ["api", family @ ("human" | "v1"), "results"] => Some(Evidence::Results {
            metadata: *family == "human",
        }),
        [
            "api",
            family @ ("human" | "v1"),
            "results",
            id,
            "revisions",
            _,
        ] => id.parse().ok().map(|id| Evidence::Result {
            id,
            metadata: *family == "human",
        }),
        ["api", "execution", "attempts", id] => id.parse().ok().map(Evidence::Attempt),
        _ => None,
    }
}
/// Apply the project scope and the metadata profile default. Refuse escaped
/// keys and any explicit project outside the caller's scope.
pub(crate) fn narrowed(query: Option<&str>, project: Uuid, default_native: bool) -> Option<String> {
    let mut pairs = Vec::new();
    let mut named = false;
    let mut profile = false;
    for pair in query.unwrap_or("").split('&').filter(|p| !p.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if key.contains(['%', '+']) {
            return None;
        }
        if key == "project_id" && value.parse::<Uuid>().ok() != Some(project) {
            return None;
        }
        named |= key == "project_id";
        profile |= key == "profile";
        pairs.push(pair.to_string());
    }
    if !named {
        pairs.push(format!("project_id={project}"));
    }
    if default_native && !profile {
        pairs.push("profile=recorded_native_v2".into());
    }
    Some(pairs.join("&"))
}
/// A supervisor's result metadata query in the form the owner read accepts:
/// `after=0` (or empty), the first-page cursor of the supervisor feeds, starts
/// at the beginning; a `limit` above the page maximum of 25 is read as 25 (the
/// page's `next_after` continues it); and with `default_native` and no
/// `profile` the native v2 profile is read, which covers every origin.
pub(crate) fn paged(query: Option<&str>, default_native: bool) -> String {
    let mut pairs = Vec::new();
    let mut profile = false;
    for pair in query.unwrap_or("").split('&').filter(|p| !p.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        profile |= key == "profile";
        match key {
            "after" if value.is_empty() || value == "0" => {}
            "limit" if value.parse::<u64>().is_ok_and(|v| v > MAX_PAGE) => {
                pairs.push(format!("limit={MAX_PAGE}"));
            }
            _ => pairs.push(pair.to_string()),
        }
    }
    if default_native && !profile {
        pairs.push("profile=recorded_native_v2".into());
    }
    pairs.join("&")
}
/// The most reports one result metadata page holds.
const MAX_PAGE: u64 = 25;
fn paged_uri(uri: &axum::http::Uri, default_native: bool) -> Option<axum::http::Uri> {
    let query = paged(uri.query(), default_native);
    let mut parts = uri.clone().into_parts();
    parts.path_and_query = if query.is_empty() {
        uri.path().parse().ok()
    } else {
        format!("{}?{query}", uri.path()).parse().ok()
    };
    axum::http::Uri::from_parts(parts).ok()
}
/// Whether a report's origin needs the native v2 profile (not legacy).
async fn native_report(tx: &mut Transaction<'static, Postgres>, id: Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM profiled_result_reports WHERE report_id=$1 AND result_origin_kind<>'legacy_prepare_v1')")
        .bind(id).fetch_one(&mut **tx).await
}
/// A global supervisor's result metadata read: every list, and a native
/// report's revision, reads the native v2 profile unless one is named, as a
/// project supervisor's does; the paging forms are normalized ([`paged`]).
async fn global_metadata(
    target: &Evidence,
    uri: &mut axum::http::Uri,
    tx: &mut Transaction<'static, Postgres>,
) -> Result<(), Refused> {
    let native = match target {
        Evidence::Results { metadata: true } => true,
        Evidence::Result { id, metadata: true } => {
            native_report(tx, *id).await.map_err(Error::from)?
        }
        _ => return Ok(()),
    };
    *uri = paged_uri(uri, native).ok_or(unreadable())?;
    Ok(())
}
fn unreadable() -> Refused {
    Refused(
        StatusCode::BAD_REQUEST,
        "Result query is not a valid URI query",
    )
}
/// The result's project ownership and whether its report needs native v2.
async fn result_scope(
    tx: &mut Transaction<'static, Postgres>,
    id: Uuid,
    project: Uuid,
) -> Result<(bool, bool), sqlx::Error> {
    sqlx::query_as("SELECT EXISTS(SELECT 1 FROM profiled_result_reports r JOIN profiled_launches l USING(attempt_id) WHERE r.report_id=$1 AND (l.execution_spec#>>'{lifecycle,project_id}')=$2::text) OR EXISTS(SELECT 1 FROM result_revision_pins WHERE (report_id=$1 OR result_id=$1) AND project_id=$2), EXISTS(SELECT 1 FROM profiled_result_reports WHERE report_id=$1 AND result_origin_kind<>'legacy_prepare_v1')")
        .bind(id).bind(project).fetch_one(&mut **tx).await
}
pub(crate) fn narrow_uri(
    uri: &axum::http::Uri,
    project: Uuid,
    default_native: bool,
) -> Option<axum::http::Uri> {
    let query = narrowed(uri.query(), project, default_native)?;
    let mut parts = uri.clone().into_parts();
    parts.path_and_query = format!("{}?{query}", uri.path()).parse().ok();
    axum::http::Uri::from_parts(parts).ok()
}

async fn scoped_read(
    target: Evidence,
    uri: &mut axum::http::Uri,
    tx: &mut Transaction<'static, Postgres>,
    project: Uuid,
) -> Result<(), Refused> {
    match target {
        Evidence::Result { id, metadata } => {
            let (owned, native) = result_scope(tx, id, project).await.map_err(Error::from)?;
            if !owned {
                return Err(OTHER_PROJECT);
            }
            if metadata {
                let narrowed = narrow_uri(uri, project, native).ok_or(OTHER_PROJECT)?;
                *uri = paged_uri(&narrowed, false).ok_or(unreadable())?;
            }
            Ok(())
        }
        Evidence::Attempt(id) => {
            // The execution spec is immutable after the server seals the launch.
            let own: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM profiled_launches WHERE attempt_id=$1 AND execution_spec#>>'{lifecycle,project_id}'=$2::text)",
            )
            .bind(id)
            .bind(project)
            .fetch_one(&mut **tx)
            .await
            .map_err(|err| Refused::from(Error::from(err)))?;
            own.then_some(()).ok_or(OTHER_PROJECT)
        }
        Evidence::Results { metadata } => {
            let narrowed = narrow_uri(uri, project, metadata).ok_or(OTHER_PROJECT)?;
            *uri = if metadata {
                paged_uri(&narrowed, false).ok_or(unreadable())?
            } else {
                narrowed
            };
            Ok(())
        }
    }
}

/// Scope an evidence read for the supervisor behind the owner bridge: a
/// project supervisor reads only evidence its project recorded, narrowed to
/// that project; a global supervisor's metadata reads take the supervisor
/// paging forms and the native v2 profile default ([`paged`]).
pub(crate) async fn scope_evidence(
    pool: &sqlx::PgPool,
    target: Evidence,
    uri: &mut axum::http::Uri,
    project: Option<Uuid>,
) -> Result<(), Refused> {
    let mut tx = pool.begin().await.map_err(Error::from)?;
    match project {
        Some(project) => scoped_read(target, uri, &mut tx, project).await?,
        None => global_metadata(&target, uri, &mut tx).await?,
    }
    tx.commit().await.map_err(Error::from)?;
    Ok(())
}

pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;
/// Authenticates the supervisor bearer for `scope` and resolves its approving
/// owner, holding the actor/credential fence in the returned permit.
pub(crate) fn bearer(pool: sqlx::PgPool, clock: Clock, scope: &'static str) -> Auth {
    Arc::new(move |headers| {
        let pool = pool.clone();
        let clock = clock.clone();
        Box::pin(async move {
            let token = headers
                .get("authorization")
                .and_then(|h| h.to_str().ok())
                .and_then(|h| h.strip_prefix("Bearer "))
                .ok_or(Error(
                    StatusCode::UNAUTHORIZED,
                    "Supervisor credential required",
                ))?;
            let mut tx = pool.begin().await?;
            let principal = crate::authority::authenticate_in_transaction(
                &pool,
                &mut tx,
                token,
                scope,
                clock(),
            )
            .await?;
            let owner = owner(&mut tx, principal.actor_id).await?;
            Ok(Permit {
                owner,
                project: principal.project_id,
                supervisor: DelegatedSupervisor {
                    actor_id: principal.actor_id,
                    project_id: principal.project_id,
                },
                guard: tx,
                credential_digest: crate::session::digest(token),
            })
        })
    })
}

/// `/v1/supervisor/projects`: the projects the bearer's scope covers.
pub fn projects<S: Clone + Send + Sync + 'static>(
    pool: sqlx::PgPool,
    clock: Clock,
) -> axum::Router<S> {
    let auth = bearer(pool.clone(), clock, "graph.read");
    let projects = axum::routing::get(move |headers: HeaderMap| {
        let auth = auth.clone();
        let pool = pool.clone();
        async move {
            let permit = auth(headers).await?;
            let project = permit.project;
            let rows:Vec<serde_json::Value>=sqlx::query_scalar("SELECT jsonb_build_object('id',project_id,'revision',revision::text,'name',binding->>'name','enabled',binding->'enabled') FROM project_execution_bindings b WHERE ($1::uuid IS NULL OR project_id=$1) AND to_jsonb(b)->>'deleted' IS NULL ORDER BY project_id LIMIT 256").bind(project).fetch_all(&pool).await?;
            Ok::<_, Error>(axum::Json(serde_json::json!({"projects":rows})))
        }
    });
    axum::Router::new().route("/v1/supervisor/projects", projects)
}

/// Mail metadata for the live controller. Bodies stay in the authenticated
/// message API; owner mail precedes the separate internal inbox stream.
pub struct SessionMail {
    pub id: Uuid,
    pub cursor: i64,
    pub owner: bool,
    pub sender: serde_json::Value,
    pub acknowledged: bool,
}

pub async fn session_mail(
    pool: &sqlx::PgPool,
    conversation: Uuid,
    delivered_cursor: i64,
    inbox_cursor: i64,
    outstanding: &[Uuid],
) -> sqlx::Result<Vec<SessionMail>> {
    let rows = sqlx::query("SELECT m.message_id,m.cursor,m.sender,m.thread_id=$1 AS owner,r.message_id IS NOT NULL AS acknowledged FROM supervisor_conversation_ids i JOIN mailbox_messages m ON (m.thread_id=i.conversation_id AND m.recipient->>'kind'='global_supervisor' AND m.sender->>'kind'='owner') OR (m.thread_id=i.inbox_id AND m.recipient->>'kind'='supervisor_inbox') LEFT JOIN supervisor_inbox_receipts r USING(message_id) WHERE i.conversation_id=$1 AND (m.cursor>CASE WHEN m.thread_id=$1 THEN $2 ELSE $3 END OR m.message_id=ANY($4)) ORDER BY owner DESC,m.cursor")
        .bind(conversation).bind(delivered_cursor).bind(inbox_cursor).bind(outstanding)
        .fetch_all(pool).await?;
    Ok(rows
        .into_iter()
        .map(|row| SessionMail {
            id: row.get("message_id"),
            cursor: row.get("cursor"),
            owner: row.get("owner"),
            sender: row.get("sender"),
            acknowledged: row.get("acknowledged"),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    #[test]
    fn paths_say_which_evidence_a_supervisor_reads() {
        let (a, rev) = (id(1), "0".repeat(64));
        let get = |path: &str| evidence(&Method::GET, path);
        for (family, metadata) in [("human", true), ("v1", false)] {
            assert_eq!(
                get(&format!("/api/{family}/results")),
                Some(Evidence::Results { metadata })
            );
            let path = format!("/api/{family}/results/{a}/revisions/{rev}");
            assert_eq!(
                get(&path),
                Some(Evidence::Result { id: a, metadata }),
                "{path}"
            );
        }
        let attempt = format!("/api/execution/attempts/{a}");
        assert_eq!(get(&attempt), Some(Evidence::Attempt(a)));
        assert_eq!(
            evidence(&Method::HEAD, &attempt),
            Some(Evidence::Attempt(a))
        );
        assert_eq!(evidence(&Method::POST, &attempt), None);
        // Anything else is left to the owner bridge's other gates.
        for path in [
            format!("/api/human/projects/{a}/tasks/{}/work", id(2)),
            "/api/human/conversations/global".into(),
            "/api/human/results/not-a-uuid/revisions/r".into(),
            "/api/execution/attempts/id/cancel".into(),
            format!("/api/v1/results/{a}/revisions/{rev}/comments"),
            "/nope".into(),
            "/".into(),
        ] {
            assert_eq!(get(&path), None, "{path}");
        }
    }

    #[test]
    fn a_supervisor_result_query_takes_the_feed_paging_forms() {
        // `after=0` is the feeds' first-page cursor and a limit above 25 is
        // read as a full page, so neither fails the owner read's validation.
        assert_eq!(
            paged(Some("project_id=p&after=0&limit=50"), false),
            "project_id=p&limit=25"
        );
        assert_eq!(paged(Some("after=&limit=20"), false), "limit=20");
        let after = id(3);
        assert_eq!(
            paged(Some(&format!("after={after}&limit=25")), true),
            format!("after={after}&limit=25&profile=recorded_native_v2")
        );
        // Malformed values still reach the read, which names the accepted form.
        assert_eq!(paged(Some("after=1&limit=x"), false), "after=1&limit=x");
        assert_eq!(paged(None, false), "");
        assert_eq!(
            paged(Some("profile=recorded_legacy_native_only"), true),
            "profile=recorded_legacy_native_only"
        );
    }

    #[test]
    fn a_result_page_is_narrowed_to_the_project() {
        let (p, other) = (id(1), id(2));
        assert_eq!(narrowed(None, p, false), Some(format!("project_id={p}")));
        assert_eq!(
            narrowed(Some("limit=5"), p, true),
            Some(format!("limit=5&project_id={p}&profile=recorded_native_v2"))
        );
        assert_eq!(
            narrowed(
                Some(&format!(
                    "project_id={p}&profile=recorded_legacy_native_only"
                )),
                p,
                true
            ),
            Some(format!(
                "project_id={p}&profile=recorded_legacy_native_only"
            ))
        );
        for query in [
            format!("project_id={other}"),
            "project_id".to_string(),
            "project_id=".to_string(),
            format!("project%5Fid={other}"),
            format!("project+id={other}"),
        ] {
            assert_eq!(narrowed(Some(&query), p, true), None, "{query}");
        }
    }
}
