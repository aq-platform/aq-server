//! Task 20618c9d (live: task 312c8c59, PR #1149, result a3d703f5): the task was paused until
//! its own pull request merged. The merge queue merged it, but delivery recorded no merge, so
//! the pause never ended; `task.resume` then offered a duplicate attempt for the merged work.
//! The minute sweep (`hold_ends::sweep`) and `task.resume` now read the merge on the forge: the
//! merge of the exact retained head is recorded for the result, the pause ends, and the task
//! completes from the merge through delivery's recorded-merge settlement, with no new attempt.
//! The forge is the server's own GitHub client against a fake GitHub.
use super::*;
use aq_delivery::github::{DeliveryConfig, GitHubAppConfig, Installation};
use axum::{
    extract::Path,
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
};
use http_body_util::BodyExt;
use rsa::{pkcs1::EncodeRsaPrivateKey, pkcs8::LineEnding};
use std::sync::atomic::AtomicBool;
use tower::ServiceExt;

/// The task branch's own pull request.
const OWN: u64 = 32;
/// Another task's pull request.
const OTHER: u64 = 77;

/// What the fake forge shows: whether each pull request has merged yet.
#[derive(Default)]
struct Merges {
    own: AtomicBool,
    other: AtomicBool,
}

fn wire(number: u64, branch: &str, head: &str, merged: bool) -> Value {
    json!({"number":number,"html_url":format!("https://github.com/aq/aq-git/pull/{number}"),
        "state":if merged {"closed"} else {"open"},"merged":merged,
        "merge_commit_sha":merged.then(|| "42c80caf".repeat(5)),
        "head":{"ref":branch,"sha":head,"repo":{"full_name":"aq/aq-git"}},
        "base":{"ref":"main","sha":"c".repeat(40),"repo":{"full_name":"aq/aq-git"}}})
}

/// Onboards `aq/aq-git` for the case's project and points the server's GitHub App at a fake
/// forge with protected main, the task branch's PR #32 at the retained head and PR #77.
async fn forge(c: &mut Case) -> Arc<Merges> {
    let onboarding = json!({"binding_generation":c.id.binding_generation,
        "request":{"github":{"owner":"aq","name":"aq-git"}},"default_branch":"main"});
    sqlx::query("INSERT INTO repository_onboardings(operation_id,actor_id,request_digest,project_id,repository_id,step,state,created_at_ms,updated_at_ms) VALUES($1,$2,repeat('b',64),$3,$4,'bound',$5,$6,$6)")
        .bind(Uuid::new_v4()).bind(c.env.f.actor).bind(c.id.project_id).bind(c.id.repository_id)
        .bind(onboarding).bind(NOW as i64).execute(&c.pool).await.unwrap();
    let merges = Arc::new(Merges::default());
    let branch = format!("aq/{}", c.id.task_id);
    let own = {
        let (merges, branch, head) = (merges.clone(), branch.clone(), c.id.head.clone());
        move || wire(OWN, &branch, &head, merges.own.load(Ordering::SeqCst))
    };
    let other = {
        let merges = merges.clone();
        move || {
            wire(
                OTHER,
                "other",
                &"e".repeat(40),
                merges.other.load(Ordering::SeqCst),
            )
        }
    };
    let (listed, detail) = (own.clone(), own);
    let app = axum::Router::new()
        .route(
            "/app/installations/42/access_tokens",
            post(|| async {
                (
                    StatusCode::CREATED,
                    axum::Json(json!({"token":Uuid::new_v4().to_string(),
                    "expires_at":(chrono::Utc::now()+chrono::Duration::hours(1)).to_rfc3339()})),
                )
            }),
        )
        // The task branch's closed pull requests into main.
        .route(
            "/repos/aq/aq-git/pulls",
            get(move || {
                let pr = listed();
                async move {
                    let closed = pr["state"] == "closed";
                    axum::Json(json!(if closed { vec![pr] } else { vec![] }))
                }
            }),
        )
        .route(
            "/repos/aq/aq-git/pulls/{number}",
            get(move |Path(number): Path<u64>| {
                let pr = match number {
                    OWN => Some(detail()),
                    OTHER => Some(other()),
                    _ => None,
                };
                async move {
                    match pr {
                        Some(pr) => axum::Json(pr).into_response(),
                        None => StatusCode::NOT_FOUND.into_response(),
                    }
                }
            }),
        )
        .route(
            "/repos/aq/aq-git/rules/branches/main",
            get(|| async { axum::Json(json!([])) }),
        )
        .route(
            "/repos/aq/aq-git/branches/main",
            get(|| async {
                axum::Json(json!({"name":"main","protected":true,
                    "commit":{"sha":"42c80caf".repeat(5)}}))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let key = c.env._directory.path().join("paused-merge-app.pem");
    let private = rsa::RsaPrivateKey::new(&mut rand::thread_rng(), 2048).unwrap();
    std::fs::write(
        &key,
        private.to_pkcs1_pem(LineEnding::LF).unwrap().as_bytes(),
    )
    .unwrap();
    let state = &mut c.env.f.state;
    Arc::make_mut(&mut state.config).delivery = Some(DeliveryConfig {
        github: Some(GitHubAppConfig {
            app_id: 7,
            private_key_file: key,
            installations: vec![Installation {
                owner: "aq".into(),
                installation_id: 42,
            }],
            api_base: format!("http://{addr}"),
            request_timeout_secs: 3,
        }),
        ..Default::default()
    });
    // An exact merge needs no central Git read: the socket only has to be configured.
    if state.source_retention.is_none() {
        let git = c.env._directory.path().join("paused-merge-git");
        std::fs::create_dir_all(&git).unwrap();
        let socket = git.join("git.sock");
        super::super::git_peer::silent_git(&socket);
        state.source_retention = Some(Arc::new(
            aq_server::source_retention::Runtime::new(
                aq_server::source_retention::SourceRetentionConfig {
                    keep_per_task: 2,
                    max_age: 30 * 86400,
                    staging_root: git.join("staging"),
                    git_root: git.join("git"),
                    git_socket: socket,
                    bulk_concurrency: 2,
                    incomplete_ttl_secs: 60,
                    git_deadline_ms: 30_000,
                },
            )
            .unwrap(),
        ));
    }
    merges
}

impl Case {
    /// `task.pause` or `task.resume` as the owner sends it.
    async fn act(&self, kind: &str, until: Option<Value>) -> Value {
        let (task, project) = (self.id.task_id, self.id.project_id);
        let (operation, version) = (Uuid::new_v4(), self.env.expected_version.to_string());
        let mut payload =
            json!({"operation_id":operation,"project_id":project,"expected_version":version});
        if let Some(until) = until {
            payload["until"] = until;
        }
        let action = json!({"operation_id":operation,"kind":kind,"reason":"waits for its merge",
            "subject":{"type":"task","id":task,"revision":version},
            "expected_versions":{"task":version},"payload":payload});
        let response = aq_server::build_admin_router(self.env.f.state.clone())
            .oneshot(
                axum::http::Request::post("/api/v1/actions")
                    .header("x-aq-dev-email", "owner@localhost")
                    .header("x-aq-request", "1")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(action.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }
    /// The owner's `result.delivery.merged` for the stopped attempt's retained result.
    async fn report_merged(&self) -> (StatusCode, Value) {
        let params = json!({"project_id":self.id.project_id,"report_id":self.id.report_id,
            "revision":self.id.revision,"repository_id":self.id.repository_id,
            "operation_id":Uuid::new_v4(),"attempt_id":self.id.attempt_id,
            "assignment_generation":self.env.report.binding.assignment_generation,
            "pull_request":OWN});
        let response = aq_server::build_admin_router(self.env.f.state.clone())
            .oneshot(
                axum::http::Request::post("/api/v1/commands/result.delivery.merged")
                    .header("x-aq-dev-email", "owner@localhost")
                    .header("x-aq-request", "1")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(json!({"params":params}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap())
    }
    async fn sweep(&self) -> (u64, u64, u64) {
        aq_server::hold_ends::sweep(&self.env.f.state).await
    }
    async fn paused(&self) -> bool {
        aq_machine_control::holds::paused(&self.pool, self.id.task_id).await
    }
    async fn delivery_decision(&self) -> Option<String> {
        sqlx::query_scalar("SELECT decision FROM delivery_decisions WHERE result_id=$1")
            .bind(self.id.report_id)
            .fetch_optional(&self.pool)
            .await
            .unwrap()
    }
    async fn attempts(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM execution_attempts WHERE task_id=$1")
            .bind(self.id.task_id)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
    async fn recorded_pull_request(&self) -> Option<i64> {
        sqlx::query_scalar(
            "SELECT pull_request FROM delivery_merge_evidence WHERE result_id=$1 AND expected_head_sha=$2",
        )
        .bind(self.id.report_id)
        .bind(&self.id.head)
        .fetch_optional(&self.pool)
        .await
        .unwrap()
    }
    async fn comments(&self) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT body FROM task_comments WHERE task_id=$1 AND body IS NOT NULL ORDER BY seq",
        )
        .bind(self.id.task_id)
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }
}

#[tokio::test]
async fn a_pause_until_its_own_pull_request_merges_ends_and_completes_the_task_from_the_merge() {
    let mut c = Box::pin(Case::new()).await;
    let merges = forge(&mut c).await;
    let until = json!({"on":"merge","pull_request":OWN});
    let paused = c.act("task.pause", Some(until)).await;
    assert_eq!(paused["data"]["disposition"], "confirmed", "{paused}");
    let attempts = c.attempts().await;

    // Not merged yet: the pause stays and nothing is recorded.
    assert_eq!(c.sweep().await, (0, 0, 0));
    assert!(c.paused().await);
    assert_eq!(c.evidence().await, 0);
    assert!(c.env.holds_task().await);

    // The merge queue merges PR #32 at the retained head; no delivery operation sees it.
    merges.own.store(true, Ordering::SeqCst);
    assert_eq!(c.sweep().await, (1, 0, 0), "the next sweep ends the pause");
    assert!(!c.paused().await);
    assert_eq!(c.recorded_pull_request().await, Some(OWN as i64));
    assert_eq!(c.evidence().await, 1);
    // The merge settled the result through delivery: Graph completed the task once and the
    // stopped attempt released its claim. No new attempt was offered.
    assert_eq!(c.delivery_decision().await.as_deref(), Some("completed"));
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 1);
    assert!(!c.env.holds_task().await);
    assert_eq!(c.attempts().await, attempts);
    let comments = c.comments().await;
    assert!(
        comments
            .iter()
            .any(|b| b == "AQ: this task's pause ended by itself: pull request #32 is merged."),
        "{comments:?}"
    );
    assert_eq!(c.sweep().await, (0, 0, 0), "an ended pause is ended once");
    assert_eq!(c.evidence().await, 1);
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 1);

    // A person who still reports the merge for the stopped attempt is answered from the merge
    // AQ recorded, with no attempt_not_held refusal, and nothing is recorded or completed again.
    let (status, answer) = c.report_merged().await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["verdict"], "recorded", "{answer}");
    assert_eq!(
        answer["receipt"]["operation_id"],
        json!(Uuid::new_v5(
            &c.id.task_id,
            format!("aq.merge-observed/{}", c.id.report_id).as_bytes()
        )),
        "{answer}"
    );
    assert_eq!(answer["receipt"]["merged"]["pull_request"], OWN, "{answer}");
    assert_eq!(c.evidence().await, 1);
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 1);
    assert_eq!(c.attempts().await, attempts);
}

#[tokio::test]
async fn a_pause_until_another_pull_request_merges_ends_and_records_nothing_for_the_result() {
    let mut c = Box::pin(Case::new()).await;
    let merges = forge(&mut c).await;
    let until = json!({"on":"merge","pull_request":OTHER});
    let paused = c.act("task.pause", Some(until)).await;
    assert_eq!(paused["data"]["disposition"], "confirmed", "{paused}");
    assert_eq!(c.sweep().await, (0, 0, 0));
    // The task's own PR merging is not what this pause waits for.
    merges.own.store(true, Ordering::SeqCst);
    assert_eq!(c.sweep().await, (0, 0, 0));
    assert!(c.paused().await);
    merges.own.store(false, Ordering::SeqCst);
    merges.other.store(true, Ordering::SeqCst);
    assert_eq!(c.sweep().await, (1, 0, 0));
    assert!(!c.paused().await);
    // Another task's merge is no delivery of this result: it waits on delivery as before.
    assert_eq!(c.evidence().await, 0);
    assert_eq!(c.delivery_decision().await, None);
    assert!(c.env.holds_task().await);
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_resume_after_the_merge_completes_the_task_from_the_merge_and_offers_no_attempt() {
    let mut c = Box::pin(Case::new()).await;
    let merges = forge(&mut c).await;
    // A pause with no end of its own: only task.resume ends it.
    let paused = c.act("task.pause", None).await;
    assert_eq!(paused["data"]["disposition"], "confirmed", "{paused}");
    let attempts = c.attempts().await;
    merges.own.store(true, Ordering::SeqCst);
    assert_eq!(c.sweep().await, (0, 0, 0), "this pause names no merge");
    assert_eq!(c.evidence().await, 0);

    let resumed = c.act("task.resume", None).await;
    assert_eq!(resumed["data"]["disposition"], "confirmed", "{resumed}");
    assert!(!c.paused().await);
    assert_eq!(c.recorded_pull_request().await, Some(OWN as i64));
    assert_eq!(c.delivery_decision().await.as_deref(), Some("completed"));
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 1);
    assert!(!c.env.holds_task().await);
    assert_eq!(c.attempts().await, attempts, "no new offer or attempt");
    let comments = c.comments().await;
    assert!(
        comments.iter().any(|b| b.starts_with("AQ: owner ")
            && b.ends_with(": waits for its merge. Its retained result was already merged by pull request #32: AQ recorded the merge and completed the task from it, with no new attempt")),
        "{comments:?}"
    );
}

#[tokio::test]
async fn a_resume_before_the_merge_leaves_the_result_waiting_on_delivery() {
    let mut c = Box::pin(Case::new()).await;
    let _merges = forge(&mut c).await;
    let paused = c.act("task.pause", None).await;
    assert_eq!(paused["data"]["disposition"], "confirmed", "{paused}");
    let resumed = c.act("task.resume", None).await;
    assert_eq!(resumed["data"]["disposition"], "confirmed", "{resumed}");
    assert!(!c.paused().await);
    assert_eq!(c.evidence().await, 0);
    assert_eq!(c.delivery_decision().await, None);
    assert!(c.env.holds_task().await);
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 0);
}
