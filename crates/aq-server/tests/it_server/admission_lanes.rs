//! Each admission lane is sized from the server's launch limits (observation lanes included).
use aq_machine_control::limits::LaunchLimits;
use aq_server::admission::{Admission, gate};
use axum::http::StatusCode;
use axum::{Router, body::Body, http::Request as HttpRequest, middleware, routing::post};
use std::{sync::Arc, time::Duration};
use tower::ServiceExt;

async fn refused_after(limits: LaunchLimits, path: &'static str, allowed: usize) {
    let admission = Arc::new(Admission::new(&limits));
    let release = Arc::new(tokio::sync::Notify::new());
    let held = release.clone();
    let app = Router::new()
        .route(
            path,
            post(move || {
                let held = held.clone();
                async move { held.notified().await }
            }),
        )
        .layer(middleware::from_fn_with_state(admission, gate));
    let call = || {
        let app = app.clone();
        tokio::spawn(async move {
            let request = HttpRequest::post(path).body(Body::empty()).unwrap();
            app.oneshot(request).await.unwrap().status()
        })
    };
    let held: Vec<_> = (0..allowed).map(|_| call()).collect();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(call().await.unwrap(), StatusCode::SERVICE_UNAVAILABLE);
    release.notify_waiters();
    for task in held {
        assert_eq!(task.await.unwrap(), StatusCode::OK);
    }
}
#[tokio::test]
async fn observation_lanes_are_sized_from_the_limits() {
    let limits = LaunchLimits {
        observation_requests: 3,
        observation_read_requests: 1,
        ..LaunchLimits::DEFAULT
    };
    refused_after(limits, "/v1/worker/observations/batch", 3).await;
    refused_after(limits, "/api/observations/x", 1).await;
    assert_eq!(LaunchLimits::DEFAULT.observation_requests, 2);
    assert_eq!(LaunchLimits::DEFAULT.observation_read_requests, 2);
}

#[test]
fn profiled_routes_keep_their_specialized_lanes_and_exact_matches() {
    use aq_server::admission::{Class, classify};
    for (path, expected) in [
        ("material-presence", Class::MaterialPresence),
        ("inventory-v2", Class::MaterialInventory),
        ("renew", Class::Renewal),
        ("source/content", Class::Bulk),
        ("material", Class::Bulk),
        ("material/refresh", Class::Bulk),
        ("artifact", Class::Bulk),
        ("register", Class::Control),
        ("accept", Class::Control),
        ("prepare", Class::Control),
        ("launch-closure", Class::Control),
        ("poll", Class::Control),
        ("started", Class::Control),
        ("stopped", Class::Control),
        ("reconcile", Class::Control),
        ("source", Class::General),
        ("material-presence/extra", Class::General),
        ("renew/", Class::General),
    ] {
        let path = format!("/v1/worker/profiled/{path}");
        assert_eq!(classify(&path), expected, "{path}");
    }
}

#[tokio::test]
async fn worker_reports_progress_while_polling_general_bulk_and_terminal_output_are_full() {
    use aq_server::admission::{Class, classify};
    use axum::routing::get;
    let limits = LaunchLimits {
        general_requests: 1,
        control_requests: 1,
        bulk_transfers: 1,
        ..LaunchLimits::DEFAULT
    };
    let entered = Arc::new(tokio::sync::Semaphore::new(0));
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let held = {
        let entered = entered.clone();
        let release = release.clone();
        move || {
            let entered = entered.clone();
            let release = release.clone();
            async move {
                entered.add_permits(1);
                release.acquire().await.unwrap().forget();
            }
        }
    };
    let app = Router::new()
        .route("/general", post(held.clone()))
        .route("/api/execution/test-control", post(held.clone()))
        .route("/api/execution/test-bulk", post(held.clone()))
        .route("/v1/terminal-relay/upload", post(held))
        .route("/v1/worker/control", post(|| async {}))
        .route("/v1/worker/environments", get(|| async {}))
        .route("/v1/worker/environments/ready", post(|| async {}))
        .layer(middleware::from_fn_with_state(
            Arc::new(Admission::new(&limits)),
            gate,
        ));
    let mut pending = Vec::new();
    for path in [
        "/general",
        "/api/execution/test-control",
        "/api/execution/test-bulk",
        "/v1/terminal-relay/upload",
        "/v1/terminal-relay/upload",
        "/v1/terminal-relay/upload",
        "/v1/terminal-relay/upload",
    ] {
        let router = app.clone();
        pending.push(tokio::spawn(async move {
            router
                .oneshot(HttpRequest::post(path).body(Body::empty()).unwrap())
                .await
                .unwrap()
                .status()
        }));
    }
    entered.acquire_many(7).await.unwrap().forget();
    for path in [
        "/general",
        "/api/execution/test-control",
        "/api/execution/test-bulk",
        "/v1/terminal-relay/upload",
    ] {
        assert_eq!(
            app.clone()
                .oneshot(HttpRequest::post(path).body(Body::empty()).unwrap())
                .await
                .unwrap()
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
    for (method, path) in [
        ("POST", "/v1/worker/control"),
        ("GET", "/v1/worker/environments"),
        ("POST", "/v1/worker/environments/ready"),
    ] {
        assert_eq!(classify(path), Class::WorkerReport);
        assert_eq!(
            app.clone()
                .oneshot(
                    HttpRequest::builder()
                        .method(method)
                        .uri(path)
                        .body(Body::empty())
                        .unwrap()
                )
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
    }
    for path in [
        "/v1/worker/environments/claim",
        "/v1/worker/environments/complete",
    ] {
        assert_eq!(classify(path), Class::WorkerReport);
    }
    assert_eq!(classify("/v1/worker/environments/extra"), Class::General);
    assert_eq!(
        classify("/v1/worker/host-terminals"),
        Class::TerminalInteractive
    );
    assert_eq!(
        classify("/v1/worker/host-terminals/id/terminal-stream"),
        Class::TerminalInteractive
    );
    release.add_permits(7);
    for task in pending {
        assert_eq!(task.await.unwrap(), StatusCode::OK);
    }
}
