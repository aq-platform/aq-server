//! Each admission lane is sized from the server's launch limits (observation lanes included).
use aq_machine_control::limits::LaunchLimits;
use aq_server::admission::{Admission, gate};
use axum::http::StatusCode;
use axum::{Router, body::Body, http::Request as HttpRequest, middleware, routing::post};
use std::{sync::Arc, time::Duration};
use tower::ServiceExt;

async fn refused_after(limits: LaunchLimits, path: &'static str, allowed: usize) {
    let admission = Arc::new(Admission::new(&limits));
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let (entered, mut inside) = tokio::sync::mpsc::unbounded_channel();
    let held = release.clone();
    let app = Router::new()
        .route(
            path,
            post(move || {
                let (held, entered) = (held.clone(), entered.clone());
                async move {
                    entered.send(()).unwrap();
                    held.acquire().await.unwrap().forget();
                }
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
    // Every held call is inside the handler, so each holds its lane permit.
    for _ in 0..allowed {
        inside.recv().await.unwrap();
    }
    assert_eq!(call().await.unwrap(), StatusCode::SERVICE_UNAVAILABLE);
    release.add_permits(allowed);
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

#[tokio::test(start_paused = true)]
async fn worker_reports_progress_while_polling_general_bulk_and_terminal_output_are_full() {
    use aq_server::admission::{Class, classify};
    use axum::routing::get;
    let limits = LaunchLimits {
        general_requests: 1,
        control_requests: 1,
        bulk_transfers: 1,
        ..LaunchLimits::DEFAULT
    };
    let admission = Arc::new(Admission::new(&limits));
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
        .route("/v1/worker/observations/batch", post(|| async {}))
        .route("/v1/worker/observations/vm-time", post(|| async {}))
        .layer(middleware::from_fn_with_state(admission.clone(), gate));
    let spawn = |path: &'static str| {
        let router = app.clone();
        tokio::spawn(async move {
            router
                .oneshot(HttpRequest::post(path).body(Body::empty()).unwrap())
                .await
                .unwrap()
                .status()
        })
    };
    let refused = |path: &'static str| {
        let router = app.clone();
        async move {
            router
                .oneshot(HttpRequest::post(path).body(Body::empty()).unwrap())
                .await
                .unwrap()
                .status()
        }
    };
    // Full lanes refuse after their bounded queue wait; worker reports still progress.
    let lanes = [
        "/general",
        "/api/execution/test-control",
        "/api/execution/test-bulk",
    ];
    let pending: Vec<_> = lanes.iter().map(|path| spawn(path)).collect();
    entered.acquire_many(3).await.unwrap().forget();
    for path in lanes {
        assert_eq!(refused(path).await, StatusCode::SERVICE_UNAVAILABLE);
    }
    for (method, path, class) in [
        ("POST", "/v1/worker/control", Class::WorkerReport),
        ("GET", "/v1/worker/environments", Class::WorkerReport),
        ("POST", "/v1/worker/environments/ready", Class::WorkerReport),
        ("POST", "/v1/worker/observations/batch", Class::Observation),
        (
            "POST",
            "/v1/worker/observations/vm-time",
            Class::Observation,
        ),
    ] {
        assert_eq!(classify(path), class);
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
    release.add_permits(3);
    for task in pending {
        assert_eq!(task.await.unwrap(), StatusCode::OK);
    }
    // Terminal uploads: four run, sixteen wait, the rest are refused with Retry-After.
    let pending: Vec<_> = (0..4).map(|_| spawn("/v1/terminal-relay/upload")).collect();
    entered.acquire_many(4).await.unwrap().forget();
    assert_eq!(
        refused("/v1/terminal-relay/upload").await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(admission.terminal_upload_refusals()["queue_timeout"], 1);
    let upload = || {
        app.clone().oneshot(
            HttpRequest::post("/v1/terminal-relay/upload")
                .body(Body::empty())
                .unwrap(),
        )
    };
    let mut queued: Vec<_> = (0..16).map(|_| Box::pin(upload())).collect();
    for request in &mut queued {
        assert!(futures_util::poll!(request).is_pending());
    }
    let refused = upload().await.unwrap();
    assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(refused.headers()["retry-after"], "5");
    assert_eq!(admission.terminal_upload_refusals()["queue_full"], 1);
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
    release.add_permits(4 + queued.len());
    for task in pending {
        assert_eq!(task.await.unwrap(), StatusCode::OK);
    }
    for request in queued {
        assert_eq!(request.await.unwrap().status(), StatusCode::OK);
    }
}

/// A worker booting with a backlog (task baa7f2ad): relay uploads, observation
/// flushes, reports and relay registrations arrive at once, above the lane
/// sizes, with handlers slowed as at boot. None may be refused.
#[tokio::test(start_paused = true)]
async fn worker_boot_burst_is_admitted_without_overloaded_refusals() {
    let admission = Arc::new(Admission::new(&LaunchLimits::DEFAULT));
    let slow =
        |ms: u64| post(move || async move { tokio::time::sleep(Duration::from_millis(ms)).await });
    let app = Router::new()
        .route("/v1/terminal-relay/upload", slow(400))
        .route("/v1/worker/observations/batch", slow(150))
        .route("/v1/worker/control", slow(100))
        .route("/v1/terminal-relay/register", slow(100))
        .layer(middleware::from_fn_with_state(admission.clone(), gate));
    let burst = [
        ("/v1/terminal-relay/upload", 16),
        ("/v1/worker/observations/batch", 8),
        ("/v1/worker/control", 8),
        ("/v1/terminal-relay/register", 12),
    ];
    let mut pending = Vec::new();
    for (path, count) in burst {
        for _ in 0..count {
            let app = app.clone();
            pending.push(tokio::spawn(async move {
                let request = HttpRequest::post(path).body(Body::empty()).unwrap();
                (path, app.oneshot(request).await.unwrap().status())
            }));
        }
    }
    for task in pending {
        let (path, status) = task.await.unwrap();
        assert_eq!(status, StatusCode::OK, "{path} refused during a boot burst");
    }
    assert!(admission.terminal_upload_refusals().is_empty());
}

/// Beyond the documented bounds a refusal carries Retry-After, and a client
/// that honours it delivers every upload: refused telemetry is late, not lost.
#[tokio::test(start_paused = true)]
async fn uploads_refused_beyond_the_bounds_are_delivered_by_retry_after() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let admission = Arc::new(Admission::new(&LaunchLimits::DEFAULT));
    let delivered = Arc::new(AtomicUsize::new(0));
    let counted = delivered.clone();
    let app = Router::new()
        .route(
            "/v1/terminal-relay/upload",
            post(move || {
                let counted = counted.clone();
                async move {
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    counted.fetch_add(1, Ordering::SeqCst);
                }
            }),
        )
        .layer(middleware::from_fn_with_state(admission.clone(), gate));
    let uploads: Vec<_> = (0..40)
        .map(|_| {
            let app = app.clone();
            tokio::spawn(async move {
                let mut refusals = 0;
                loop {
                    let request = HttpRequest::post("/v1/terminal-relay/upload")
                        .body(Body::empty())
                        .unwrap();
                    let response = app.clone().oneshot(request).await.unwrap();
                    if response.status() == StatusCode::OK {
                        return refusals;
                    }
                    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
                    let after: u64 = response.headers()["retry-after"]
                        .to_str()
                        .unwrap()
                        .parse()
                        .unwrap();
                    refusals += 1;
                    tokio::time::sleep(Duration::from_secs(after)).await;
                }
            })
        })
        .collect();
    let mut refused = 0;
    for upload in uploads {
        refused += upload.await.unwrap();
    }
    assert!(refused > 0, "the burst must exceed the bounds");
    assert_eq!(delivered.load(Ordering::SeqCst), 40);
}
