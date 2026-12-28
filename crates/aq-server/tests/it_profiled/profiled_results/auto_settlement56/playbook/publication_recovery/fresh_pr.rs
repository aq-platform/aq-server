use super::*;
use aq_delivery::commands::open_retained_pull_request;

async fn stranded() -> Case {
    let case = Box::pin(Case::new()).await;
    let original = case
        .original_with(case.request(), json!({"head":case.id.head}))
        .await;
    sqlx::query("UPDATE playbook_host_operations SET status='published' WHERE operation_id=$1")
        .bind(original)
        .execute(&case.pool)
        .await
        .unwrap();
    *case.forge.branch.lock().unwrap() = Some(Some(case.id.head.clone()));
    *case.forge.fresh_main.lock().unwrap() = Some("c".repeat(40));
    let mut old = Forge::pull_request(421, &"5".repeat(40));
    old.state = aq_delivery::PullRequestState::Merged;
    *case.forge.fresh_old.lock().unwrap() = Some(old);
    sqlx::query("INSERT INTO delivery_pull_requests(task_id,number,url,state,mergeable,checks_state,checks_failed,updated_at_ms) VALUES($1,421,'https://example.invalid/pull/421','merged','unknown','none','[]',$2)")
        .bind(case.id.task_id).bind(NOW as i64).execute(&case.pool).await.unwrap();
    sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms) VALUES($1,$2,'held','pull_request_closed',$3)")
        .bind(case.id.report_id).bind(case.id.task_id).bind(NOW as i64).execute(&case.pool).await.unwrap();
    case
}
async fn open(case: &Case, op: Uuid) -> Value {
    open_retained_pull_request(
        &case.pool,
        &case.delivery,
        &case.target,
        &case.id,
        op,
        case.env.f.actor,
        NOW as i64,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn merged_at_another_head_opens_records_and_resumes_delivery_with_stable_replay() {
    let case = Box::pin(stranded()).await;
    let op = Uuid::new_v4();
    let receipt = open(&case, op).await;
    assert_eq!(receipt["state"], "opened");
    assert_eq!(receipt["number"], 422);
    assert_eq!(receipt["hold_cleared"], true);
    assert_eq!(open(&case, op).await, receipt);
    assert_eq!(
        open(&case, Uuid::new_v4()).await["reason"],
        "open_pull_request_exists"
    );
    assert_eq!(case.forge.opened.lock().unwrap().len(), 1);
    let row: (i64, String) =
        sqlx::query_as("SELECT number,state FROM delivery_pull_requests WHERE task_id=$1")
            .bind(case.id.task_id)
            .fetch_one(&case.pool)
            .await
            .unwrap();
    assert_eq!(row, (422, "open".into()));
    let held: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM delivery_decisions WHERE result_id=$1)")
            .bind(case.id.report_id)
            .fetch_one(&case.pool)
            .await
            .unwrap();
    assert!(!held);
    use aq_playbook_domain::delivery_store::{DeliveryPort, PgDelivery};
    let pending = PgDelivery(case.pool.clone())
        .pending(Some(&[case.id.project_id]), 10)
        .await
        .unwrap();
    assert!(
        pending.iter().any(|p| p.result_id == case.id.report_id),
        "normal delivery can announce this result again"
    );
    assert_eq!(
        case.duplicate().await.outcome,
        "published",
        "ordinary delivery reuses the exact publication"
    );
    let opened = case
        .delivery
        .pull_request_open(
            &case.target,
            case.id.task_id,
            aq_delivery::commands::OpenPullRequest {
                title: "Task",
                body: "Result",
                known_pr: Some(422),
                retired: &[],
                draft: false,
            },
        )
        .await;
    assert!(matches!(opened, aq_delivery::commands::Step::Done(c) if c.output["number"] == 422));
    let revision = aq_delivery::admission_holds::Task {
        project: case.id.project_id,
        task: case.id.task_id,
    }
    .revision(&mut case.pool.acquire().await.unwrap())
    .await
    .unwrap();
    assert_eq!(revision.pull_request, Some(422));
    assert_eq!(
        revision.published_head.as_deref(),
        Some(case.id.head.as_str())
    );
    assert!(case.journal.pushes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn head_on_target_refuses_and_replays_the_same_receipt() {
    let case = Box::pin(stranded()).await;
    *case.forge.ancestry.lock().unwrap() = Some((case.id.head.clone(), "c".repeat(40)));
    let op = Uuid::new_v4();
    let receipt = open(&case, op).await;
    assert_eq!(receipt["reason"], "result_head_already_on_target");
    *case.forge.ancestry.lock().unwrap() = None;
    assert_eq!(open(&case, op).await, receipt);
    assert!(case.forge.opened.lock().unwrap().is_empty());
}

#[tokio::test]
async fn existing_open_pull_request_refuses_without_clearing_the_hold() {
    let case = Box::pin(stranded()).await;
    *case.forge.fresh_existing.lock().unwrap() = Some(Forge::pull_request(420, &case.id.head));
    let op = Uuid::new_v4();
    let receipt = open(&case, op).await;
    assert_eq!(receipt["reason"], "open_pull_request_exists");
    *case.forge.fresh_existing.lock().unwrap() = None;
    assert_eq!(open(&case, op).await, receipt);
    assert!(case.forge.opened.lock().unwrap().is_empty());
    let held: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM delivery_decisions WHERE result_id=$1 AND reason='pull_request_closed')")
        .bind(case.id.report_id).fetch_one(&case.pool).await.unwrap();
    assert!(held);
}

#[tokio::test]
async fn interrupted_create_recovers_the_pr_and_rejects_changed_operation_identity() {
    let case = Box::pin(stranded()).await;
    let op = Uuid::new_v4();
    // An authorized operation whose forge create landed before its DB receipt.
    let request = json!({"identity":case.id,"actor_id":case.env.f.actor,"target":case.target});
    sqlx::query("INSERT INTO retained_pull_request_openings(operation_id,task_id,report_id,request,prepared) VALUES($1,$2,$3,$4,$5)")
        .bind(op).bind(case.id.task_id).bind(case.id.report_id).bind(request)
        .bind(json!({"previous_pull_request":421,"title":"Task","body":"Result"}))
        .execute(&case.pool).await.unwrap();
    *case.forge.fresh_existing.lock().unwrap() = Some(Forge::pull_request(422, &case.id.head));
    assert_eq!(open(&case, op).await["number"], 422);
    assert!(case.forge.opened.lock().unwrap().is_empty());
    assert!(matches!(
        open_retained_pull_request(
            &case.pool,
            &case.delivery,
            &case.target,
            &case.id,
            op,
            Uuid::new_v4(),
            NOW as i64
        )
        .await,
        Err(aq_delivery::DeliveryError::IdempotencyConflict)
    ));
}

/// `result.pull_request.open` as a supervisor sends it: the machine command
/// surface, the owner bridge's project scope, the mounted handler, and the
/// server's own GitHub client against a fake forge (task dde1c08d).
mod supervisor_command {
    use super::*;
    use crate::common::supervisor::{supervised, supervisor_token};
    use aq_delivery::github::{DeliveryConfig, GitHubAppConfig, Installation};
    use axum::{
        extract::{Path, Query},
        http::StatusCode,
        response::IntoResponse,
        routing::get,
    };
    use rsa::{pkcs1::EncodeRsaPrivateKey, pkcs8::LineEnding};

    /// The forge's pull requests: the recorded #421 and any opened since.
    #[derive(Default)]
    struct Pulls {
        old_open: AtomicBool,
        /// The recorded #421 closed without merging (task 706e4c5a).
        old_unmerged: AtomicBool,
        created: Mutex<Vec<Value>>,
    }
    fn pull(number: u64, state: &str, head: &str, body: &str, task: Uuid) -> Value {
        json!({"number":number,"html_url":format!("https://example.invalid/pull/{number}"),
            "state":state,"merged":state == "closed","body":body,
            "head":{"ref":format!("aq/{task}"),"sha":head,"repo":{"full_name":"example/retained"}},
            "base":{"ref":"main","sha":"b".repeat(40),"repo":{"full_name":"example/retained"}}})
    }
    impl Pulls {
        fn all(&self, task: Uuid) -> Vec<Value> {
            let old = if self.old_open.load(Ordering::SeqCst) {
                "open"
            } else {
                "closed"
            };
            let mut first = pull(421, old, &"5".repeat(40), "Earlier result", task);
            if self.old_unmerged.load(Ordering::SeqCst) {
                first["merged"] = json!(false);
            }
            let mut all = vec![first];
            all.extend(self.created.lock().unwrap().iter().cloned());
            all
        }
    }

    /// The case's server state with an onboarded `example/retained` target,
    /// a GitHub App pointed at a fake forge, and source retention configured.
    async fn forge(case: &mut Case) -> Arc<Pulls> {
        let onboarding = json!({"binding_generation":case.id.binding_generation,
            "request":{"github":{"owner":"example","name":"retained"}},"default_branch":"main"});
        sqlx::query("INSERT INTO repository_onboardings(operation_id,actor_id,request_digest,project_id,repository_id,step,state,created_at_ms,updated_at_ms) VALUES($1,$2,repeat('b',64),$3,$4,'bound',$5,$6,$6)")
            .bind(Uuid::new_v4()).bind(case.env.f.actor).bind(case.id.project_id).bind(case.id.repository_id)
            .bind(onboarding).bind(NOW as i64).execute(&case.pool).await.unwrap();
        let pulls = Arc::new(Pulls::default());
        let (task, head) = (case.id.task_id, case.id.head.clone());
        let (list, detail, create) = (pulls.clone(), pulls.clone(), pulls.clone());
        let task_head = head.clone();
        let app = axum::Router::new()
            .route(
                "/app/installations/42/access_tokens",
                axum::routing::post(|| async {
                    (StatusCode::CREATED, axum::Json(json!({"token":Uuid::new_v4().to_string(),
                        "expires_at":(chrono::Utc::now()+chrono::Duration::hours(1)).to_rfc3339()})))
                }),
            )
            .route(
                "/repos/example/retained/pulls",
                get(move |Query(q): Query<HashMap<String, String>>| {
                    let all = list.all(task);
                    async move {
                        let open = q.get("state").map(String::as_str) == Some("open");
                        let page = q.get("page").map_or("1", String::as_str);
                        let found: Vec<Value> = all
                            .into_iter()
                            .filter(|p| !open || p["state"] == "open")
                            .filter(|_| page == "1")
                            .collect();
                        axum::Json(json!(found))
                    }
                })
                .post(move |axum::Json(body): axum::Json<Value>| {
                    let pr = pull(
                        422,
                        "open",
                        &head,
                        body["body"].as_str().unwrap_or_default(),
                        task,
                    );
                    create.created.lock().unwrap().push(pr.clone());
                    async move { (StatusCode::CREATED, axum::Json(pr)) }
                }),
            )
            .route(
                "/repos/example/retained/pulls/{number}",
                get(move |Path(number): Path<u64>| {
                    let found = detail
                        .all(task)
                        .into_iter()
                        .find(|p| p["number"] == number);
                    async move {
                        match found {
                            Some(pr) => axum::Json(pr).into_response(),
                            None => StatusCode::NOT_FOUND.into_response(),
                        }
                    }
                }),
            )
            .route(
                "/repos/example/retained/git/matching-refs/heads/{*branch}",
                get(move |Path(branch): Path<String>| {
                    let sha = if branch == "main" {
                        "c".repeat(40)
                    } else {
                        task_head.clone()
                    };
                    async move {
                        axum::Json(json!([{"ref":format!("refs/heads/{branch}"),
                            "object":{"type":"commit","sha":sha}}]))
                    }
                }),
            )
            .route(
                "/repos/example/retained/compare/{range}",
                get(|| async {
                    axum::Json(json!({"ahead_by":1,"behind_by":1,
                        "merge_base_commit":{"sha":"b".repeat(40)},"commits":[]}))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let key = case.env._directory.path().join("fresh-pr-app.pem");
        let private = rsa::RsaPrivateKey::new(&mut rand::thread_rng(), 2048).unwrap();
        std::fs::write(
            &key,
            private.to_pkcs1_pem(LineEnding::LF).unwrap().as_bytes(),
        )
        .unwrap();
        let state = &mut case.env.f.state;
        Arc::make_mut(&mut state.config).delivery = Some(DeliveryConfig {
            github: Some(GitHubAppConfig {
                app_id: 7,
                private_key_file: key,
                installations: vec![Installation {
                    owner: "example".into(),
                    installation_id: 42,
                }],
                api_base: format!("http://{addr}"),
                request_timeout_secs: 3,
            }),
            ..Default::default()
        });
        let git = case.env._directory.path().join("fresh-pr-git");
        std::fs::create_dir_all(&git).unwrap();
        let socket = git.join("git.sock");
        super::super::super::git_peer::silent_git(&socket);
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
        pulls
    }

    struct Supervisor {
        machine: axum::Router,
        token: String,
    }
    impl Supervisor {
        async fn of(case: &Case) -> Self {
            let state = &case.env.f.state;
            let token = supervisor_token(state, &case.pool, Some(case.id.project_id)).await;
            let machine = aq_server::build_worker_router_with_owner_app(
                state.clone(),
                aq_server::build_admin_router(state.clone()),
            );
            Self { machine, token }
        }
        async fn open(&self, case: &Case, op: Uuid) -> (StatusCode, Value) {
            let params = json!({"project_id":case.id.project_id,"report_id":case.id.report_id,
                "revision":case.id.revision,"repository_id":case.id.repository_id,"operation_id":op});
            supervised(
                &self.machine,
                &self.token,
                "result.pull_request.open",
                params,
            )
            .await
        }
    }

    impl Supervisor {
        /// `GET /api/v1/commands?name=NAME`, as `aq_describe` reads it.
        async fn discover(&self, name: &str) -> Value {
            use tower::ServiceExt;
            let response = self
                .machine
                .clone()
                .oneshot(
                    axum::http::Request::get(format!("/api/v1/commands?name={name}"))
                        .header("authorization", format!("Bearer {}", self.token))
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(response.into_body(), 262144)
                .await
                .unwrap();
            serde_json::from_slice(&bytes).unwrap()
        }
    }

    /// The supervisor's named discovery lists the command with the params
    /// schema the server serves, which the host's describe uses.
    #[tokio::test]
    async fn named_discovery_publishes_the_params_schema_it_serves() {
        let case = Box::pin(stranded()).await;
        let supervisor = Supervisor::of(&case).await;
        let listed = supervisor.discover("result.pull_request.open").await;
        let commands = listed["commands"].as_array().unwrap();
        assert_eq!(commands.len(), 1, "{listed}");
        let published = &commands[0]["published"];
        assert_eq!(published["body"], "params", "{listed}");
        assert!(
            published["route"]["path"]
                .as_str()
                .unwrap()
                .ends_with("/publication/open-pull-request")
        );
        let schema = &published["params_schema"];
        let mut required: Vec<&str> = schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        required.sort_unstable();
        assert_eq!(
            required,
            [
                "operation_id",
                "project_id",
                "report_id",
                "repository_id",
                "revision"
            ]
        );
        assert_eq!(schema["additionalProperties"], false);
        let other = supervisor.discover("result.no_such_command").await;
        assert_eq!(other["commands"], json!([]), "{other}");
    }

    async fn held(case: &Case) -> Vec<String> {
        sqlx::query_scalar("SELECT reason FROM delivery_decisions WHERE result_id=$1")
            .bind(case.id.report_id)
            .fetch_all(&case.pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_project_supervisor_opens_a_fresh_pull_request_and_clears_only_its_hold() {
        let mut case = Box::pin(stranded()).await;
        let pulls = forge(&mut case).await;
        let supervisor = Supervisor::of(&case).await;
        let op = Uuid::new_v4();
        let (status, receipt) = supervisor.open(&case, op).await;
        assert_eq!(status, StatusCode::OK, "{receipt}");
        assert_eq!(receipt["state"], "opened", "{receipt}");
        assert_eq!(receipt["number"], 422);
        assert_eq!(receipt["previous_pull_request"], 421);
        assert_eq!(receipt["hold_cleared"], true);
        assert_eq!(receipt["head"], json!(case.id.head));
        assert_eq!(pulls.created.lock().unwrap().len(), 1);
        assert!(
            held(&case).await.is_empty(),
            "pull_request_closed is cleared"
        );
        let row: (i64, String) =
            sqlx::query_as("SELECT number,state FROM delivery_pull_requests WHERE task_id=$1")
                .bind(case.id.task_id)
                .fetch_one(&case.pool)
                .await
                .unwrap();
        assert_eq!(row, (422, "open".into()));
        // Replaying the same operation answers its receipt and opens nothing.
        assert_eq!(supervisor.open(&case, op).await, (status, receipt));
        assert_eq!(pulls.created.lock().unwrap().len(), 1);
        assert!(
            case.journal.pushes.lock().unwrap().is_empty(),
            "nothing is pushed"
        );
    }

    #[tokio::test]
    async fn a_result_held_for_another_reason_is_refused_and_keeps_its_hold() {
        let mut case = Box::pin(stranded()).await;
        sqlx::query("UPDATE delivery_decisions SET reason='not_mergeable' WHERE result_id=$1")
            .bind(case.id.report_id)
            .execute(&case.pool)
            .await
            .unwrap();
        let pulls = forge(&mut case).await;
        let supervisor = Supervisor::of(&case).await;
        let (status, body) = supervisor.open(&case, Uuid::new_v4()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(pulls.created.lock().unwrap().is_empty());
        assert_eq!(held(&case).await, ["not_mergeable"]);
    }

    #[tokio::test]
    async fn a_still_open_recorded_pull_request_is_refused_and_the_hold_stays() {
        let mut case = Box::pin(stranded()).await;
        let pulls = forge(&mut case).await;
        pulls.old_open.store(true, Ordering::SeqCst);
        let supervisor = Supervisor::of(&case).await;
        let (status, receipt) = supervisor.open(&case, Uuid::new_v4()).await;
        assert_eq!(status, StatusCode::OK, "{receipt}");
        assert_eq!(receipt["state"], "refused", "{receipt}");
        assert_eq!(receipt["reason"], "open_pull_request_exists");
        assert!(pulls.created.lock().unwrap().is_empty());
        assert_eq!(held(&case).await, ["pull_request_closed"]);
    }

    #[tokio::test]
    async fn an_unpublished_result_is_refused_and_the_hold_stays() {
        let mut case = Box::pin(stranded()).await;
        sqlx::query("UPDATE playbook_host_operations SET status='refused' WHERE command_name='branch.publish' AND subject_id=$1")
            .bind(case.id.task_id.to_string())
            .execute(&case.pool)
            .await
            .unwrap();
        let pulls = forge(&mut case).await;
        let supervisor = Supervisor::of(&case).await;
        let (status, receipt) = supervisor.open(&case, Uuid::new_v4()).await;
        assert_eq!(status, StatusCode::OK, "{receipt}");
        assert_eq!(receipt["state"], "refused", "{receipt}");
        assert_eq!(receipt["reason"], "result_not_published");
        assert!(pulls.created.lock().unwrap().is_empty());
        assert_eq!(held(&case).await, ["pull_request_closed"]);
    }

    /// A project supervisor reaches only its own project's results.
    #[tokio::test]
    async fn another_projects_supervisor_is_refused() {
        let mut case = Box::pin(stranded()).await;
        let pulls = forge(&mut case).await;
        let supervisor = Supervisor::of(&case).await;
        let other = Uuid::new_v4();
        let params = json!({"project_id":other,"report_id":case.id.report_id,
            "revision":case.id.revision,"repository_id":case.id.repository_id,"operation_id":Uuid::new_v4()});
        let (status, body) = supervised(
            &supervisor.machine,
            &supervisor.token,
            "result.pull_request.open",
            params,
        )
        .await;
        assert!(status.is_client_error(), "{status} {body}");
        assert!(pulls.created.lock().unwrap().is_empty());
        assert_eq!(held(&case).await, ["pull_request_closed"]);
    }

    /// Task 706e4c5a: delivery's own pass, with the server's GitHub client,
    /// opens a fresh pull request for a republished branch whose only pull
    /// request closed unmerged, clears the hold, and opens nothing on later passes.
    #[tokio::test]
    async fn delivery_reopens_a_closed_unmerged_pull_request_once() {
        use aq_server::playbooks::host_adapters::{DeliverySettlement, ServerSettlement};
        let mut case = Box::pin(stranded()).await;
        sqlx::query("UPDATE delivery_pull_requests SET state='closed' WHERE task_id=$1")
            .bind(case.id.task_id)
            .execute(&case.pool)
            .await
            .unwrap();
        let pulls = forge(&mut case).await;
        pulls.old_unmerged.store(true, Ordering::SeqCst);
        let port = ServerSettlement(case.env.f.state.clone());
        let cleared = port.reopen_closed_pull_requests(NOW as i64).await.unwrap();
        assert_eq!(cleared, [case.id.report_id]);
        assert_eq!(pulls.created.lock().unwrap().len(), 1);
        assert!(
            held(&case).await.is_empty(),
            "pull_request_closed is cleared"
        );
        let row: (i64, String) =
            sqlx::query_as("SELECT number,state FROM delivery_pull_requests WHERE task_id=$1")
                .bind(case.id.task_id)
                .fetch_one(&case.pool)
                .await
                .unwrap();
        assert_eq!(row, (422, "open".into()));
        // Another pass finds nothing to do and opens nothing.
        assert!(
            port.reopen_closed_pull_requests(NOW as i64)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(pulls.created.lock().unwrap().len(), 1);
        assert!(case.journal.pushes.lock().unwrap().is_empty());
    }

    /// A merged recorded pull request keeps its hold: delivery opens nothing.
    #[tokio::test]
    async fn delivery_keeps_the_hold_of_a_merged_pull_request() {
        use aq_server::playbooks::host_adapters::{DeliverySettlement, ServerSettlement};
        let mut case = Box::pin(stranded()).await;
        let pulls = forge(&mut case).await;
        let port = ServerSettlement(case.env.f.state.clone());
        assert!(
            port.reopen_closed_pull_requests(NOW as i64)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(pulls.created.lock().unwrap().is_empty());
        assert_eq!(held(&case).await, ["pull_request_closed"]);
    }
}

/// Task 706e4c5a: delivery opens a fresh pull request by itself when the task
/// branch was republished at the result head after its only pull request
/// closed without merging.
mod automatic {
    use super::*;
    use aq_delivery::commands::{
        automatic_opening_actor, automatic_opening_operation, closed_pull_request_holds,
        open_after_closed_pull_request,
    };

    /// [`stranded`], with the recorded #421 closed unmerged at an earlier head.
    async fn closed() -> Case {
        let case = Box::pin(stranded()).await;
        let mut old = Forge::pull_request(421, &"5".repeat(40));
        old.state = aq_delivery::PullRequestState::Closed;
        *case.forge.fresh_old.lock().unwrap() = Some(old);
        sqlx::query("UPDATE delivery_pull_requests SET state='closed' WHERE task_id=$1")
            .bind(case.id.task_id)
            .execute(&case.pool)
            .await
            .unwrap();
        case
    }
    async fn reopen(case: &Case) -> Value {
        let holds = closed_pull_request_holds(&case.pool, 10).await.unwrap();
        let hold = holds
            .iter()
            .find(|h| h.report_id == case.id.report_id)
            .expect("the held result is a candidate");
        assert_eq!(hold.previous_pull_request, 421);
        assert_eq!(hold.revision, case.id.revision);
        assert_eq!(hold.repository_id, case.id.repository_id);
        assert_eq!(hold.project_id, case.id.project_id);
        open_after_closed_pull_request(
            &case.pool,
            &case.delivery,
            &case.target,
            &case.id,
            421,
            NOW as i64,
        )
        .await
        .unwrap()
    }
    async fn candidate(case: &Case) -> bool {
        closed_pull_request_holds(&case.pool, 10)
            .await
            .unwrap()
            .iter()
            .any(|h| h.report_id == case.id.report_id)
    }
    async fn held(case: &Case) -> Vec<String> {
        sqlx::query_scalar("SELECT reason FROM delivery_decisions WHERE result_id=$1")
            .bind(case.id.report_id)
            .fetch_all(&case.pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_republished_branch_gets_a_fresh_pull_request_and_delivery_continues() {
        let case = Box::pin(closed()).await;
        let receipt = reopen(&case).await;
        assert_eq!(receipt["state"], "opened", "{receipt}");
        assert_eq!(receipt["number"], 422);
        assert_eq!(receipt["previous_pull_request"], 421);
        assert_eq!(receipt["hold_cleared"], true);
        assert_eq!(case.forge.opened.lock().unwrap().len(), 1);
        assert!(
            held(&case).await.is_empty(),
            "no pull_request_closed hold remains"
        );
        let row: (i64, String) =
            sqlx::query_as("SELECT number,state FROM delivery_pull_requests WHERE task_id=$1")
                .bind(case.id.task_id)
                .fetch_one(&case.pool)
                .await
                .unwrap();
        assert_eq!(row, (422, "open".into()));
        assert!(!candidate(&case).await);
        use aq_playbook_domain::delivery_store::{DeliveryPort, PgDelivery};
        let pending = PgDelivery(case.pool.clone())
            .pending(Some(&[case.id.project_id]), 10)
            .await
            .unwrap();
        assert!(
            pending.iter().any(|p| p.result_id == case.id.report_id),
            "normal delivery announces the result again and goes on to checks"
        );
        let opened = case
            .delivery
            .pull_request_open(
                &case.target,
                case.id.task_id,
                aq_delivery::commands::OpenPullRequest {
                    title: "Task",
                    body: "Result",
                    known_pr: Some(422),
                    retired: &[],
                    draft: false,
                },
            )
            .await;
        assert!(
            matches!(opened, aq_delivery::commands::Step::Done(c) if c.output["number"] == 422)
        );
        assert!(case.journal.pushes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn replaying_the_decision_opens_no_second_pull_request() {
        let case = Box::pin(closed()).await;
        let receipt = reopen(&case).await;
        assert_eq!(receipt["state"], "opened", "{receipt}");
        // The same decision replayed: the hold is recorded again for #421.
        sqlx::query("UPDATE delivery_pull_requests SET number=421 WHERE task_id=$1")
            .bind(case.id.task_id)
            .execute(&case.pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms) VALUES($1,$2,'held','pull_request_closed',$3)")
            .bind(case.id.report_id).bind(case.id.task_id).bind(NOW as i64).execute(&case.pool).await.unwrap();
        assert!(!candidate(&case).await, "the receipt is already recorded");
        let replay = open_after_closed_pull_request(
            &case.pool,
            &case.delivery,
            &case.target,
            &case.id,
            421,
            NOW as i64,
        )
        .await
        .unwrap();
        assert_eq!(replay, receipt);
        assert_eq!(case.forge.opened.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_crash_after_the_forge_create_recovers_the_same_pull_request() {
        let case = Box::pin(closed()).await;
        let op = automatic_opening_operation(case.id.report_id, 421);
        // The intent committed and the forge created #422; the receipt did not.
        let request = json!({"identity":case.id,"actor_id":automatic_opening_actor(),
            "target":case.target,"automatic":true});
        sqlx::query("INSERT INTO retained_pull_request_openings(operation_id,task_id,report_id,request,prepared) VALUES($1,$2,$3,$4,$5)")
            .bind(op).bind(case.id.task_id).bind(case.id.report_id).bind(request)
            .bind(json!({"previous_pull_request":421,"title":"Task","body":"Result"}))
            .execute(&case.pool).await.unwrap();
        *case.forge.fresh_existing.lock().unwrap() = Some(Forge::pull_request(422, &case.id.head));
        assert!(candidate(&case).await, "an interrupted opening is resumed");
        let receipt = reopen(&case).await;
        assert_eq!(receipt["state"], "opened", "{receipt}");
        assert_eq!(receipt["number"], 422);
        assert!(
            case.forge.opened.lock().unwrap().is_empty(),
            "no second create"
        );
        assert!(held(&case).await.is_empty());
        assert!(!candidate(&case).await);
    }

    /// Each refusal records its receipt once, opens nothing and keeps the hold.
    async fn refused(case: &Case, reason: &str) {
        let receipt = reopen(case).await;
        assert_eq!(receipt["state"], "refused", "{receipt}");
        assert_eq!(receipt["reason"], reason, "{receipt}");
        assert!(case.forge.opened.lock().unwrap().is_empty());
        assert_eq!(held(case).await, ["pull_request_closed"]);
        assert!(
            !candidate(case).await,
            "a refusal is not retried every pass"
        );
        let replay = open_after_closed_pull_request(
            &case.pool,
            &case.delivery,
            &case.target,
            &case.id,
            421,
            NOW as i64,
        )
        .await
        .unwrap();
        assert_eq!(replay, receipt);
        assert!(case.forge.opened.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_head_already_on_the_target_opens_nothing() {
        let case = Box::pin(closed()).await;
        *case.forge.ancestry.lock().unwrap() = Some((case.id.head.clone(), "c".repeat(40)));
        refused(&case, "result_head_already_on_target").await;
    }

    #[tokio::test]
    async fn an_open_pull_request_of_the_branch_opens_nothing() {
        let case = Box::pin(closed()).await;
        *case.forge.fresh_existing.lock().unwrap() = Some(Forge::pull_request(420, &case.id.head));
        refused(&case, "open_pull_request_exists").await;
    }

    #[tokio::test]
    async fn a_branch_at_another_head_opens_nothing() {
        let case = Box::pin(closed()).await;
        *case.forge.branch.lock().unwrap() = Some(Some("d".repeat(40)));
        refused(&case, "task_branch_head_differs_from_retained_result").await;
    }

    #[tokio::test]
    async fn an_unpublished_result_opens_nothing() {
        let case = Box::pin(closed()).await;
        sqlx::query("UPDATE playbook_host_operations SET status='refused' WHERE command_name='branch.publish' AND subject_id=$1")
            .bind(case.id.task_id.to_string())
            .execute(&case.pool)
            .await
            .unwrap();
        refused(&case, "result_not_published").await;
    }

    #[tokio::test]
    async fn a_merged_recorded_pull_request_opens_nothing() {
        // `stranded` records #421 merged at another head.
        let case = Box::pin(stranded()).await;
        refused(&case, "recorded_pull_request_merged").await;
    }

    #[tokio::test]
    async fn a_result_without_the_hold_is_not_a_candidate() {
        let case = Box::pin(closed()).await;
        sqlx::query("DELETE FROM delivery_decisions WHERE result_id=$1")
            .bind(case.id.report_id)
            .execute(&case.pool)
            .await
            .unwrap();
        assert!(!candidate(&case).await);
        let refused = open_after_closed_pull_request(
            &case.pool,
            &case.delivery,
            &case.target,
            &case.id,
            421,
            NOW as i64,
        )
        .await;
        assert!(matches!(
            refused,
            Err(aq_delivery::DeliveryError::InvalidInput(_))
        ));
        assert!(case.forge.opened.lock().unwrap().is_empty());
    }
}
