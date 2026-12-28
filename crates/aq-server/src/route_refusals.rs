//! Typed refusals for worker and agent API requests that no route serves.
//!
//! A worker runtime that calls a path the server does not serve used to get the
//! generic `{"error":"not_found"}` 404, logged as `route=(unmatched)`. That did
//! not tell the node whether anything happened, so it reported `effect:
//! unknown` and its agent retried indefinitely (task 7543bea6). Under the
//! machine API prefixes, the worker router's fallback now answers with a
//! definitive refusal: a stable `code`, `effect: "none"`, a `request_id`, the
//! requested method and path and, for a known path, the replacement and the
//! minimum worker version. It logs the real path, the caller's node and the code.
//!
//! - `route_retired` (410): a known path the server does not serve (see [`RETIRED`]).
//! - `upgrade_required` (426): the same path, from a node whose registered
//!   worker version is below the path's minimum.
//! - `route_not_found` (404): any other unmatched path under [`MACHINE_PREFIXES`].
//!   The status stays 404: aq-worker reads a 404 on an optional route as "this
//!   server has no such route". (`POST /v1/git/seeds` was one until the server
//!   served it; see `repository_seeds`.)

use crate::AppState;
use axum::Json;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use uuid::Uuid;

/// Path prefixes of the worker, node and agent APIs on the worker listener.
pub(crate) const MACHINE_PREFIXES: &[&str] = &[
    "/v1/agent/",
    "/v1/worker/",
    "/v2/worker/",
    "/v1/git/",
    "/v1/execution/",
    "/v1/supervisor/",
];

/// A path older or misbuilt worker runtimes send that aq-server does not serve.
pub(crate) struct Retired {
    pub method: Method,
    pub path: &'static str,
    /// Where the request belongs now.
    pub replacement: Replacement,
    /// The lowest worker package version that serves the replacement.
    pub minimum_worker_version: &'static str,
    pub message: &'static str,
}

pub(crate) struct Replacement {
    pub method: Method,
    pub path: &'static str,
    pub served_by: &'static str,
}

/// The agent channel's workspace routes. aq-server never served either path:
/// the node's per-attempt agent channel answers them itself (aq-agent-channel
/// `COMMIT_PATH`, from aq-worker 0.5.1 revision `0342db018a65`, vendored by
/// aq-server commit f270d67f3 on 2026-12-12; `FETCH_PATH` from commit
/// 6d4d155e9 on 2026-12-20). A channel without them (an older runtime, or one
/// built without the `environment-try` feature) forwards the request here.
/// The server cannot serve them as an alias: recording a commit needs the
/// node's live workspace, which the server does not have.
pub(crate) const RETIRED: &[Retired] = &[
    Retired {
        method: Method::POST,
        path: "/v1/agent/workspace/commits",
        replacement: Replacement {
            method: Method::POST,
            path: "/v1/agent/workspace/commits",
            served_by: "node_agent_channel",
        },
        minimum_worker_version: "0.5.1",
        message: "aq-server does not record workspace commits; the node's agent channel answers this route itself. This worker runtime forwarded it, so it must be upgraded or rebuilt with workspace commits; nothing was recorded",
    },
    Retired {
        method: Method::POST,
        path: "/v1/agent/workspace/fetch",
        replacement: Replacement {
            method: Method::POST,
            path: "/v1/agent/workspace/fetch",
            served_by: "node_agent_channel",
        },
        minimum_worker_version: "0.5.1",
        message: "aq-server does not fetch workspace branches; the node's agent channel answers this route itself. This worker runtime forwarded it, so it must be upgraded or rebuilt with workspace fetch; nothing was fetched",
    },
];

/// The most bytes of a requested path echoed in a refusal or its log line.
const MAX_PATH: usize = 512;

/// The worker router's fallback: a typed refusal under [`MACHINE_PREFIXES`],
/// the generic not-found answer elsewhere.
pub(crate) async fn worker_fallback(State(state): State<AppState>, request: Request) -> Response {
    let path = request.uri().path();
    if !MACHINE_PREFIXES.iter().any(|p| path.starts_with(p)) {
        return crate::not_found(State(state), request).await;
    }
    let caller = caller(&state, request.headers()).await;
    refuse(request.method(), path, caller.as_ref())
}

/// The node a request came from, as far as its bearer tells; best effort, for
/// the refusal code and log only. The node's id is never sent back.
pub(crate) struct Caller {
    pub node_id: Uuid,
    pub worker_version: String,
}

async fn caller(state: &AppState, headers: &HeaderMap) -> Option<Caller> {
    let token = headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")?;
    if token.starts_with("aqn_") {
        let node = crate::worker_api::authenticate(state, headers).await.ok()?;
        return Some(Caller {
            node_id: node.id,
            worker_version: node.worker_version,
        });
    }
    if token.starts_with("aqa_") && token.len() == 47 {
        let row: Option<(Uuid, String)> = sqlx::query_as(
            "SELECT n.id,n.worker_version FROM agent_launch_bindings b JOIN nodes n ON n.id=b.node_id WHERE b.credential_verifier=$1 AND NOT b.revoked",
        )
        .bind(crate::tokens::verifier(token))
        .fetch_optional(&state.store.pool)
        .await
        .ok()?;
        let (node_id, worker_version) = row?;
        return Some(Caller {
            node_id,
            worker_version,
        });
    }
    None
}

/// Whether a reported worker version (`0.5.1+<revision>`) is below `minimum`.
/// A version that does not parse is not judged.
fn below(reported: &str, minimum: &str) -> bool {
    let core = |v: &str| {
        let v = v.split(['+', '-']).next().unwrap_or_default();
        semver::Version::parse(v.trim()).ok()
    };
    matches!((core(reported), core(minimum)), (Some(r), Some(m)) if r < m)
}

/// The refusal for an unmatched machine API request, logged with its real path.
pub(crate) fn refuse(method: &Method, path: &str, caller: Option<&Caller>) -> Response {
    let path = bounded(path);
    let request_id = Uuid::new_v4();
    let retired = RETIRED
        .iter()
        .find(|r| r.method == method && r.path == path);
    let (status, code, message, replacement, minimum) = match retired {
        Some(r) => {
            let old = caller.is_some_and(|c| below(&c.worker_version, r.minimum_worker_version));
            let (status, code) = if old {
                (StatusCode::UPGRADE_REQUIRED, "upgrade_required")
            } else {
                (StatusCode::GONE, "route_retired")
            };
            let replacement = json!({
                "method": r.replacement.method.as_str(),
                "path": r.replacement.path,
                "served_by": r.replacement.served_by,
            });
            (
                status,
                code,
                r.message,
                replacement,
                json!(r.minimum_worker_version),
            )
        }
        None => (
            StatusCode::NOT_FOUND,
            "route_not_found",
            "aq-server serves no such worker or agent API route; nothing was applied",
            Value::Null,
            Value::Null,
        ),
    };
    let node_id = caller.map(|c| c.node_id.to_string());
    let worker_version = caller.map(|c| c.worker_version.as_str());
    tracing::warn!(
        method = %method,
        path = %path,
        node_id = %node_id.as_deref().unwrap_or("(unauthenticated)"),
        worker_version = %worker_version.unwrap_or("(unknown)"),
        status = status.as_u16(),
        code = %code,
        %request_id,
        "API request refused"
    );
    let body = json!({
        "api_version": 1,
        "code": code,
        "error": code,
        "message": message,
        "effect": "none",
        "retryable": false,
        "request_id": request_id,
        "method": method.as_str(),
        "path": path,
        "replacement": replacement,
        "minimum_worker_version": minimum,
    });
    (status, [(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}

fn bounded(path: &str) -> &str {
    if path.len() <= MAX_PATH {
        return path;
    }
    let mut end = MAX_PATH;
    while !path.is_char_boundary(end) {
        end -= 1;
    }
    &path[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_version_below_the_minimum_is_judged_by_its_package_version() {
        assert!(below("0.3.1+3fb2bcb2f63f", "0.5.1"));
        assert!(below("0.5.0", "0.5.1"));
        assert!(!below("0.5.1+377bdb59a1b9", "0.5.1"));
        assert!(!below("0.5.1+dev-dirty", "0.5.1"));
        assert!(!below("0.6.0", "0.5.1"));
        assert!(!below("custom-build", "0.5.1"));
    }

    #[test]
    fn a_long_path_is_bounded_on_a_character_boundary() {
        let long = format!("/v1/agent/{}", "é".repeat(400));
        let cut = bounded(&long);
        assert!(cut.len() <= MAX_PATH && long.starts_with(cut));
    }
}
