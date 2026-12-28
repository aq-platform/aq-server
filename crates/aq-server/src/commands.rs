//! The generic command surface (spec 0006 §4.3): `POST /api/v1/commands/{name}`
//! and `GET /api/v1/commands` on both listeners. One `Caller` is resolved per
//! request, the grant and scope are checked and audited, and the command's
//! own route serves it in process (`aq-command-registry` builds the request).
use crate::{
    AppState,
    agent_access::{grant_check as grants, workspace::operation},
    authz::CurrentUser,
    store::Role,
};
use aq_agent_grants::{AuditEntry, Decision, Refusal, RefusalCode};
use aq_command_registry::{self as registry, CommandRequest, Principal, Registry};
use axum::{
    Extension, Json, Router,
    body::Body,
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderValue, Request, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};
use std::sync::OnceLock;
use tower::ServiceExt;
use uuid::Uuid;

/// The registry: the static catalog plus every registered `ActionKind`.
pub fn registry() -> &'static Registry {
    static REGISTRY: OnceLock<Registry> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        let actions = crate::dashboard_api::actions::existing::schemas();
        Registry::new(actions.specs()).expect("command registry")
    })
}
/// `protocol/commands/v1/commands.json`, generated from the registry.
pub fn document() -> Value {
    let actions = crate::dashboard_api::actions::existing::schemas();
    registry::document(registry(), actions.schemas())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Listener {
    Admin,
    Machine,
}
#[derive(Clone)]
struct Surface {
    inner: Router,
    listener: Listener,
}
/// The caller of one command (§6.1).
pub(crate) enum Caller {
    Owner(crate::store::User),
    Viewer(crate::store::User),
    Supervisor(crate::agent_access::supervisor_conversation::reply::SupervisorPrincipal),
    Agent(grants::AgentCaller),
}
impl Caller {
    fn audit_identity(&self) -> aq_agent_grants::AuditCaller {
        let (kind, id, ids) = match self {
            Caller::Owner(u) => ("owner", u.id, None),
            Caller::Viewer(u) => ("viewer", u.id, None),

            Caller::Supervisor(p) => ("supervisor", p.actor_id, None),
            Caller::Agent(a) => ("agent", a.ids.attempt_id, Some(a.ids)),
        };
        aq_agent_grants::AuditCaller {
            kind,
            id,
            attempt: ids,
        }
    }
    fn principal(&self) -> Option<Principal> {
        match self {
            Self::Owner(_) => Some(Principal::Owner),
            Self::Viewer(_) => None,
            Self::Supervisor(_) => Some(Principal::Supervisor),
            Self::Agent(_) => Some(Principal::Agent),
        }
    }
}

/// Mount the command surface in front of a listener's finished router.
pub fn mount(inner: Router, state: AppState, listener: Listener) -> Router {
    Router::new()
        .route("/api/v1/commands", get(discover))
        .route("/api/v1/commands/{name}", post(invoke))
        .layer(Extension(Surface {
            inner: inner.clone(),
            listener,
        }))
        .layer(axum::middleware::from_fn_with_state(
            state.store.admission.clone(),
            crate::admission::gate,
        ))
        .with_state(state)
        .merge(inner)
}

pub(crate) fn refuse(r: Refusal, request_id: Uuid) -> Response {
    let status = StatusCode::from_u16(r.code.status()).unwrap_or(StatusCode::FORBIDDEN);
    let body = r.with_request(request_id).body();
    (status, [("Cache-Control", "no-store")], Json(body)).into_response()
}
fn error(code: RefusalCode, command: &str, message: &str, request_id: Uuid) -> Response {
    refuse(Refusal::error(code, command, message), request_id)
}

async fn caller(
    state: &AppState,
    s: &Surface,
    headers: &HeaderMap,
    supervisor_scope: &str,
) -> Result<Caller, RefusalCode> {
    if s.listener == Listener::Admin {
        let (mut parts, _) = Request::new(()).into_parts();
        parts.headers = headers.clone();
        use axum::extract::FromRequestParts;
        let CurrentUser(user) = CurrentUser::from_request_parts(&mut parts, state)
            .await
            .map_err(|_| RefusalCode::Unauthorized)?;
        return Ok(match user.role {
            Role::Owner => Caller::Owner(user),
            _ => Caller::Viewer(user),
        });
    }
    let bearer = headers
        .get("authorization")
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .ok_or(RefusalCode::Unauthorized)?;
    if bearer.starts_with("aqa_") {
        return grants::agent_caller(state, headers)
            .await
            .map(Caller::Agent);
    }
    let mut tx = state
        .store
        .pool
        .begin()
        .await
        .map_err(|_| RefusalCode::Internal)?;
    let at = crate::execution::api::now(state);
    let p = crate::agent_access::supervisor_conversation::reply::authenticate_in_transaction(
        &state.store.pool,
        &mut tx,
        bearer,
        supervisor_scope,
        at,
    )
    .await
    .map_err(|_| RefusalCode::Unauthorized)?;
    tx.commit().await.map_err(|_| RefusalCode::Internal)?;
    Ok(Caller::Supervisor(p))
}

async fn whoami(state: &AppState, c: &Caller) -> Value {
    match c {
        Caller::Owner(u) | Caller::Viewer(u) => {
            json!({"api_version":1,"principal":if u.role == Role::Owner {"owner"} else {"viewer"},"user_id":u.id,"email":u.email})
        }
        Caller::Supervisor(p) => {
            #[allow(unused_mut)]
            let mut who = json!({"api_version":1,"principal":"supervisor","session_id":p.session_id,"actor_id":p.actor_id,"generation":p.generation.to_string(),"scopes":p.scopes});
            // The conversation names the inbox: `message.inbox` takes it as the recipient.

            if let Ok(conversation) = sqlx::query_scalar::<_, Uuid>(
                "SELECT conversation_id FROM supervisor_controls WHERE actor_id=$1",
            )
            .bind(p.actor_id)
            .fetch_one(&state.store.pool)
            .await
            {
                who["conversation_id"] = json!(conversation);
            }
            who
        }
        Caller::Agent(a) => a.whoami(
            sqlx::query_scalar(
                "SELECT conversation_id FROM global_supervisor_conversation WHERE singleton",
            )
            .fetch_optional(&state.store.pool)
            .await
            .ok()
            .flatten(),
        ),
    }
}

/// `GET /api/v1/commands[?all=true]`: what this caller may run, filtered by
/// the same check `invoke` applies ("published means runnable").
async fn discover(
    State(state): State<AppState>,
    Extension(s): Extension<Surface>,
    Query(q): Query<std::collections::BTreeMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let request_id = Uuid::new_v4();
    let c = match caller(&state, &s, &headers, "enqueue").await {
        Ok(c) => c,
        Err(code) => {
            return error(
                code,
                "commands",
                "Authenticate to list commands.",
                request_id,
            );
        }
    };
    let grants = match &c {
        Caller::Agent(a) => Some(&a.grants),
        _ => None,
    };
    let all = q.get("all").is_some_and(|v| v == "true");
    let mut body = registry().discovery(c.principal(), grants, all);
    if matches!(&c, Caller::Supervisor(p) if p.project_id.is_some()) {
        let commands = body["commands"].as_array_mut().expect("discovery commands");
        if let Some(index) = commands.iter().position(|c| c["name"] == "host.exec") {
            let mut entry = commands.remove(index);
            if let Some(unavailable) = body["unavailable"].as_array_mut() {
                entry
                    .as_object_mut()
                    .expect("discovery entry")
                    .remove("scope");
                entry["reason"] = json!(RefusalCode::ScopeDenied);
                let index = unavailable.partition_point(|c| c["name"].as_str() < Some("host.exec"));
                unavailable.insert(index, entry);
            }
        }
    }
    // `?name=NAME`: only that command, with this caller's published route and
    // params schema, so a client describes it from the server that lists it
    // rather than from a registry compiled into the client (task dde1c08d).
    if let Some(name) = q.get("name") {
        let actions = crate::dashboard_api::actions::existing::schemas();
        for key in ["commands", "unavailable"] {
            if let Some(entries) = body[key].as_array_mut() {
                entries.retain(|entry| entry["name"] == name.as_str());
            }
        }
        if let (Some(spec), Some(principal), Some(entry)) = (
            registry().get(name),
            c.principal(),
            body["commands"].get_mut(0),
        ) && let Some(published) = registry::route_entry(spec, principal, actions.schemas())
        {
            entry["published"] = published;
        }
    }
    (StatusCode::OK, [("Cache-Control", "no-store")], Json(body)).into_response()
}
/// `POST /api/v1/commands/{name}`.
async fn invoke(
    State(state): State<AppState>,
    Extension(s): Extension<Surface>,
    Path(name): Path<String>,
    headers: HeaderMap,
    request: Request<Body>,
) -> Response {
    let request_id = Uuid::new_v4();
    let Some(spec) = registry().get(&name) else {
        return error(
            RefusalCode::UnknownCommand,
            &name,
            "No such command; `aq commands` lists them.",
            request_id,
        );
    };
    let limit = if name == "result.present" {
        match crate::milestones::Limits::load(&state.store.pool).await {
            Ok(limits) => limits.request_bytes(),
            Err(e) => return e.into_response(),
        }
    } else {
        65536
    };
    #[cfg(feature = "provider_records")]
    let limit = if name == "provider.login.import" {
        match crate::provider_records::import_request_limit(&state).await {
            Ok(limit) => limit,
            Err(e) => return e.into_response(),
        }
    } else {
        limit
    };
    let body = match axum::body::to_bytes(request.into_body(), limit).await {
        Ok(body) => body,
        Err(_) => {
            return crate::error::AppError::PayloadTooLarge(
                "command exceeds configured request limit".into(),
            )
            .into_response();
        }
    };
    let request: CommandRequest = match serde_json::from_slice::<CommandRequest>(&body) {
        Ok(r) => r,
        Err(_) if body.is_empty() => CommandRequest::default(),
        Err(cause) => {
            let refusal = error(
                RefusalCode::InvalidRequest,
                spec.name,
                &format!("The body must be a CommandRequest: {cause}"),
                request_id,
            );
            if spec.name == "task.workspace.request"
                && s.listener == Listener::Machine
                && let Ok(payload) = serde_json::from_slice::<Value>(&body)
                && let Ok(agent) = grants::agent_caller(&state, &headers).await
                && let Some(operation) =
                    operation::Operation::malformed(agent.ids.attempt_id, payload)
            {
                return match operation.retain_refusal(&state, refusal).await {
                    Ok(response) => response,
                    Err(e) => e.into_response(),
                };
            }
            return refusal;
        }
    };
    let supervisor_scope = if aq_settings::transport::is_settings(spec.name) {
        "settings"
    } else {
        "enqueue"
    };
    let c = match caller(&state, &s, &headers, supervisor_scope).await {
        Ok(c) => c,
        Err(code) => {
            return error(
                code,
                spec.name,
                "The caller is not authenticated.",
                request_id,
            );
        }
    };
    let operation = match &c {
        Caller::Agent(a) if spec.name == "task.workspace.request" => {
            operation::Operation::new(a.ids.attempt_id, &request)
        }
        _ => None,
    };
    if let Some(operation) = &operation {
        match operation.replay(&state).await {
            Ok(Some(receipt)) => return receipt.into_response(),
            Ok(None) => {}
            Err(e) => return e.into_response(),
        }
    }
    let response = operation::CURRENT
        .scope(
            operation.clone(),
            dispatch(&state, &s, &headers, spec, c, request, request_id),
        )
        .await;
    if let Some(operation) = operation
        && !response.status().is_success()
    {
        return match operation.retain_refusal(&state, response).await {
            Ok(response) => response,
            Err(e) => e.into_response(),
        };
    }
    response
}

async fn dispatch(
    state: &AppState,
    s: &Surface,
    headers: &HeaderMap,
    spec: &registry::CommandSpec,
    c: Caller,
    request: CommandRequest,
    request_id: Uuid,
) -> Response {
    let principal = c.principal();
    let operation_id = request.operation_id;
    let record = async |target: Option<&aq_agent_grants::Target>, decision: &Decision| {
        let checked = aq_agent_grants::AuditDecision {
            command: spec.name,
            grant: spec.grant,
            target,
            decision,
        };
        let entry = AuditEntry::caller(c.audit_identity(), checked, operation_id, request_id);
        grants::audit(state, &entry).await;
    };
    if spec.name == "host.exec" {
        let refusal = match &c {
            Caller::Supervisor(p) if p.project_id.is_none() => {
                if let Some(call) = crate::host_exec::Call::parse(request) {
                    return crate::host_exec::invoke(state, p.actor_id, request_id, call).await;
                }
                Refusal::error(
                    RefusalCode::InvalidRequest,
                    spec.name,
                    "A nonempty command and reason, a non-nil operation_id, and an optional absolute cwd are required.",
                )
            }
            _ => Refusal::error(
                RefusalCode::ScopeDenied,
                spec.name,
                "Only the global supervisor can execute host commands.",
            ),
        };
        record(None, &Decision::Deny(refusal.clone())).await;
        return refuse(refusal, request_id);
    }
    let Some(route) = principal.and_then(|p| spec.route(p)) else {
        let code = if matches!(c, Caller::Agent(_)) && spec.owner_only() {
            RefusalCode::OwnerOnly
        } else {
            RefusalCode::NotAvailable
        };
        let r = Refusal::error(
            code,
            spec.name,
            "This command has no route for this principal.",
        );
        record(None, &Decision::Deny(r.clone())).await;
        return refuse(r, request_id);
    };
    let mut request = request;
    // Per-attempt budgets (the AgentCommand class): held for the whole call.
    let _permit = match &c {
        Caller::Agent(a) => {
            let budgets = aq_agent_grants::budget::shared();
            let now = crate::execution::api::now(state);
            match budgets.acquire(a.ids.attempt_id, spec.kind == registry::Kind::Mutation, now) {
                Ok(p) => Some(p),
                Err(_) => {
                    return error(
                        RefusalCode::Overloaded,
                        spec.name,
                        "This attempt's command budget is spent; retry shortly.",
                        request_id,
                    );
                }
            }
        }
        _ => None,
    };
    let binding = match &c {
        Caller::Agent(a) => {
            let checked = a.authorize(state, spec, &mut request.params).await;
            record(Some(&checked.1), &checked.0).await;
            if let Decision::Deny(r) = checked.0 {
                return refuse(r, request_id);
            }
            Some(a.binding.clone())
        }
        _ => {
            let allow = Decision::Allow(aq_agent_grants::Grant::new(
                "owner",
                aq_agent_grants::Scope::ProjectSelf,
            ));
            if !aq_settings::transport::is_settings(spec.name) {
                record(None, &allow).await;
            }
            None
        }
    };
    if route.body == registry::Body::Local {
        return (
            StatusCode::OK,
            [("Cache-Control", "no-store")],
            Json(whoami(state, &c).await),
        )
            .into_response();
    }
    let agent = binding.as_ref().map(|binding| registry::AgentRequest {
        binding,
        request_id,
    });
    let f = match spec.forward(route, &request, agent) {
        Ok(f) => f,
        Err(e) => {
            if aq_settings::transport::is_settings(spec.name) {
                record(
                    None,
                    &Decision::Deny(Refusal::error(RefusalCode::InvalidRequest, spec.name, e.0)),
                )
                .await;
            }
            return error(RefusalCode::InvalidRequest, spec.name, e.0, request_id);
        }
    };
    let mut forwarded = Request::builder().method(f.method).uri(&f.uri);
    for (k, v) in headers {
        if !matches!(
            k.as_str(),
            "content-length" | "transfer-encoding" | "content-type" | "host"
        ) {
            forwarded = forwarded.header(k, v);
        }
    }
    forwarded = forwarded.header("X-AQ-Refusal-Version", "1");
    let forwarded = match f.body {
        Some(b) => forwarded
            .header("content-type", "application/json")
            .body(Body::from(b.to_string())),
        None => forwarded.body(Body::empty()),
    };
    let Ok(forwarded) = forwarded else {
        return error(
            RefusalCode::InvalidRequest,
            spec.name,
            "The command request is not routable.",
            request_id,
        );
    };
    // The command layer has checked and audited this call; the route's own
    // check still runs but does not audit it again.
    let mut response = match grants::DISPATCHED
        .scope((), s.inner.clone().oneshot(forwarded))
        .await
    {
        Ok(r) => r.into_response(),
        Err(never) => match never {},
    };
    if binding.is_some() && registry::checks_agent_result(spec) && response.status().is_success() {
        response = checked(response, spec, request_id).await;
    }
    // Library REST handlers can return a bare status. The JSON command
    // clients (including supervisor MCP) need a readable result in both cases.
    #[cfg(feature = "scoped_playbooks")]
    if spec.name.starts_with("playbook.library.") {
        if response.status() == StatusCode::NO_CONTENT {
            response = Json(json!({"ok":true})).into_response();
        } else if response.status() == StatusCode::FORBIDDEN
            && axum::body::HttpBody::is_end_stream(response.body())
        {
            response = error(
                RefusalCode::ScopeDenied,
                spec.name,
                "The playbook is outside the caller's scope.",
                request_id,
            );
        }
    }
    if let Ok(v) = HeaderValue::from_str(spec.name) {
        response.headers_mut().insert("X-AQ-Command", v);
    }
    response
}

/// An agent's `task.*` graph read must have read a task (§6.4): any other
/// node is the graph route's own `not_found`, as for a record out of scope.
async fn checked(r: Response, spec: &registry::CommandSpec, request_id: Uuid) -> Response {
    let (parts, body) = r.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 2 << 20).await else {
        return error(
            RefusalCode::Internal,
            spec.name,
            "Unreadable response.",
            request_id,
        );
    };
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(v) if !registry::agent_result_ok(spec, &v) => {
            crate::agent_access::Error("not_found").respond(request_id)
        }
        _ => Response::from_parts(parts, Body::from(bytes)),
    }
}
/// The commands an agent holding `grants` may run (`aq commands`).
pub(crate) fn agent_commands(grants: &aq_agent_grants::GrantSet) -> Vec<String> {
    registry().agent_commands(grants)
}
