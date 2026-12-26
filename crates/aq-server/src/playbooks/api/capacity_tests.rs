//! Reads of the deployment (binding) and run pages keep answering while run
//! capacity is exhausted, and a refused run start says why and when to retry
//! (task 30bce1b4).
use super::{READ_PLACES, WORK_PLACES, budgeted};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header},
    response::Response,
    routing::{get, post},
};
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::{Semaphore, mpsc};
use tower::ServiceExt;

/// The driver's read and run-work paths. Work and the reads named `held`
/// wait until `release` lets them finish; each reports when it has entered.
fn router(release: Arc<Semaphore>, entered: mpsc::UnboundedSender<()>) -> Router {
    let hold = move || {
        let (release, entered) = (release.clone(), entered.clone());
        async move {
            let _ = entered.send(());
            let _finish = release.acquire().await.expect("release");
            StatusCode::OK
        }
    };
    budgeted(
        Router::new()
            .route("/api/playbooks/admissions", post(hold.clone()))
            .route("/api/playbooks/drive", post(hold.clone()))
            .route("/api/playbooks/held/{id}", get(hold))
            .route("/api/playbooks/status", get(|| async { StatusCode::OK }))
            .route(
                "/api/playbooks/bindings/{id}",
                get(|| async { StatusCode::OK }),
            )
            .route("/api/playbooks/runs/{id}", get(|| async { StatusCode::OK }))
            .route(
                "/api/playbooks/admissions/{id}",
                get(|| async { StatusCode::OK }),
            ),
    )
}
async fn send(router: &Router, method: Method, path: &str) -> Response {
    let request = Request::builder().method(method).uri(path);
    let request = request.body(Body::empty()).expect("request");
    router.clone().oneshot(request).await.expect("response")
}
/// Starts `count` requests that stay in their handler until released.
async fn occupy(
    router: &Router,
    entered: &mut mpsc::UnboundedReceiver<()>,
    method: Method,
    path: &str,
    count: usize,
) -> Vec<tokio::task::JoinHandle<Response>> {
    let mut held = Vec::new();
    for _ in 0..count {
        let (router, method, path) = (router.clone(), method.clone(), path.to_owned());
        held.push(tokio::spawn(
            async move { send(&router, method, &path).await },
        ));
        entered
            .recv()
            .await
            .expect("a held request entered its handler");
    }
    held
}
async fn refusal(response: Response) -> (Option<String>, Value) {
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let retry = (response.headers().get(header::RETRY_AFTER))
        .map(|value| value.to_str().expect("ascii").to_owned());
    let body = to_bytes(response.into_body(), 4096).await.expect("body");
    (retry, serde_json::from_slice(&body).expect("json"))
}

#[tokio::test]
async fn reads_answer_while_run_capacity_is_exhausted() {
    let release = Arc::new(Semaphore::new(0));
    let (sender, mut entered) = mpsc::unbounded_channel();
    let router = router(release.clone(), sender);
    // Every place for run work is taken by starts that have not finished.
    let starts = occupy(
        &router,
        &mut entered,
        Method::POST,
        "/api/playbooks/admissions",
        WORK_PLACES,
    )
    .await;

    // A further start is refused for run capacity, with a retry hint.
    let (retry, body) =
        refusal(send(&router, Method::POST, "/api/playbooks/admissions").await).await;
    assert_eq!(retry.as_deref(), Some("1"));
    assert_eq!(body["code"], "playbook_capacity_exhausted");
    assert_eq!(body["reason"], "run_capacity");
    assert_eq!(body["disposition"], "refused");
    assert_eq!(body["retryable"], true);
    let (_, drive) = refusal(send(&router, Method::POST, "/api/playbooks/drive").await).await;
    assert_eq!(drive["reason"], "run_capacity");

    // The deployment and run pages' reads still answer.
    for path in [
        "/api/playbooks/status",
        "/api/playbooks/bindings/coding",
        "/api/playbooks/runs/run-0000000000000001",
        &format!("/api/playbooks/admissions/{}", uuid::Uuid::nil()),
    ] {
        let response = send(&router, Method::GET, path).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
    }

    release.add_permits(WORK_PLACES);
    for start in starts {
        assert_eq!(start.await.expect("start").status(), StatusCode::OK);
    }
}

#[tokio::test]
async fn read_refusals_are_told_apart_and_leave_run_work_its_places() {
    let release = Arc::new(Semaphore::new(0));
    let (sender, mut entered) = mpsc::unbounded_channel();
    let router = router(release.clone(), sender);
    let reads = occupy(
        &router,
        &mut entered,
        Method::GET,
        "/api/playbooks/held/1",
        READ_PLACES,
    )
    .await;

    let (retry, body) = refusal(send(&router, Method::GET, "/api/playbooks/status").await).await;
    assert_eq!(retry.as_deref(), Some("1"));
    assert_eq!(body["code"], "playbook_capacity_exhausted");
    assert_eq!(body["reason"], "read_capacity");

    // Run work keeps its own places while reads are full.
    let starts = occupy(
        &router,
        &mut entered,
        Method::POST,
        "/api/playbooks/admissions",
        WORK_PLACES,
    )
    .await;
    release.add_permits(READ_PLACES + WORK_PLACES);
    for held in reads.into_iter().chain(starts) {
        assert_eq!(held.await.expect("held").status(), StatusCode::OK);
    }
}
