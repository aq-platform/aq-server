//! S7: the retired settings nest rejects requests before authentication.
use aq_supervisor_control::{admin::gate, read::Auth};
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
    middleware::from_fn_with_state,
};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tower::ServiceExt;

#[tokio::test]
async fn settings_are_404_while_sources_and_runs_reach_authentication() {
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = calls.clone();
    let auth: Auth = Arc::new(move |_| {
        counted.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {
            Err(aq_manual_sessions::Error(
                StatusCode::UNAUTHORIZED,
                "test authentication",
            ))
        })
    });
    let app = Router::new().nest(
        "/v1/supervisor/admin",
        Router::new()
            .fallback(|| async { StatusCode::OK })
            .layer(from_fn_with_state(auth, gate)),
    );
    for path in [
        "routing",
        "routing-document",
        "intelligence-profiles",
        "intelligence-profiles/standard-high",
        "internal-work",
        "internal-work/operations/00000000-0000-0000-0000-000000000001",
        "source-retention-limits",
        "node-limits",
        "unknown",
    ] {
        for method in ["GET", "HEAD", "POST", "PUT", "DELETE", "PATCH", "OPTIONS"] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(format!("/v1/supervisor/admin/api/settings/{path}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{method} {path}");
        }
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    for (method, path) in [
        ("GET", "/api/internal-work/runs"),
        ("GET", "/api/internal-work/runs/id"),
        ("POST", "/api/internal-work/runs/id/retry"),
        ("POST", "/api/internal-work/runs/id/escalate"),
        ("POST", "/api/internal-work/runs/id/resolve"),
        ("GET", "/api/playbooks/sources"),
        ("POST", "/api/playbooks/sources"),
        ("PUT", "/api/playbooks/sources/id"),
        ("DELETE", "/api/playbooks/sources/id"),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(format!("/v1/supervisor/admin{path}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "{method} {path}"
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 9);
}
