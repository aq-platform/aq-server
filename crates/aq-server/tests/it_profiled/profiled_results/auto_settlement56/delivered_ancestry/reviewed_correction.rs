//! PR #467 shape: the retained attempt's fixture violates the machine/slot
//! pair constraint, so its checks fail. A rewritten task-branch commit fixes
//! the fixture and lands on protected main. Git patches and SQL are real.
use super::*;
use aq_delivery::{
    commands::{DeliveryTarget, FrozenCommand, GitTarget},
    retained_publication::{self as publication, Identity},
};
use aq_playbook_domain::delivery_decisions::Settled;
use axum::{extract::State, http::StatusCode, routing::get};

const AMENDED: &str = "467b467b467b467b467b467b467b467b467b467b";
const UNRELATED: &str = "467c467c467c467c467c467c467c467c467c467c";

struct Forge {
    pull: Value,
    main: String,
    fail: Option<String>,
    missing_checks: bool,
}

async fn forge(held: &mut Held, pull: Value) -> Arc<Mutex<Forge>> {
    let peer = Arc::new(Mutex::new(Forge {
        pull,
        main: MAIN.into(),
        fail: None,
        missing_checks: false,
    }));
    let checks = |State(peer): State<Arc<Mutex<Forge>>>,
                  axum::extract::Path(sha): axum::extract::Path<String>| async move {
        let peer = peer.lock().unwrap();
        if peer.missing_checks {
            return Json(json!({"check_runs":[]}));
        }
        let conclusion = if peer.fail.as_deref() == Some(&sha) {
            "failure"
        } else {
            "success"
        };
        Json(
            json!({"check_runs":[{"name":"tests","status":"completed","conclusion":conclusion,"head_sha":sha,"app":{"id":8}}]}),
        )
    };
    let app = Router::new()
        .route("/app/installations/42/access_tokens", post(|| async {
            (StatusCode::CREATED, Json(json!({"token":Uuid::new_v4().to_string(),
                "expires_at":(chrono::Utc::now()+chrono::Duration::hours(1)).to_rfc3339()})))
        }))
        .route("/repos/aq/fixture/rules/branches/main", get(|| async {Json(json!([]))}))
        .route("/repos/aq/fixture/branches/main", get(|State(peer): State<Arc<Mutex<Forge>>>| async move {
            Json(json!({"protected":true,"commit":{"sha":peer.lock().unwrap().main},
                "protection":{"required_status_checks":{"checks":[{"context":"tests","app_id":8}]}}}))
        }))
        .route("/repos/aq/fixture/pulls", get(|State(peer): State<Arc<Mutex<Forge>>>| async move {
            Json(json!([peer.lock().unwrap().pull]))
        }))
        .route("/repos/aq/fixture/pulls/467", get(|State(peer): State<Arc<Mutex<Forge>>>| async move {
            Json(peer.lock().unwrap().pull.clone())
        }))
        .route("/repos/aq/fixture/commits/{sha}/check-runs", get(checks))
        .route("/repos/aq/fixture/commits/{sha}/status", get(|axum::extract::Path(sha): axum::extract::Path<String>| async move {
            Json(json!({"sha":sha,"statuses":[]}))
        }))
        .with_state(peer.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let file = held._dir.path().join("fixture-app.pem");
    let generated = std::process::Command::new("openssl")
        .args([
            "genpkey",
            "-algorithm",
            "RSA",
            "-pkeyopt",
            "rsa_keygen_bits:2048",
            "-out",
        ])
        .arg(&file)
        .output()
        .unwrap();
    assert!(generated.status.success());
    let config = Arc::make_mut(&mut held.env.f.state.config);
    config.delivery = Some(aq_delivery::github::DeliveryConfig {
        github: Some(aq_delivery::github::GitHubAppConfig {
            app_id: 8,
            private_key_file: file,
            installations: vec![aq_delivery::github::Installation {
                owner: "aq".into(),
                installation_id: 42,
            }],
            api_base: format!("http://{addr}"),
            request_timeout_secs: 5,
        }),
        ..Default::default()
    });
    peer
}

struct Case {
    held: Held,
    pool: sqlx::PgPool,
    id: Identity,
    target: DeliveryTarget,
    forge: Arc<Mutex<Forge>>,
    statement: String,
    route: &'static str,
}

impl Case {
    async fn bound(held: &Held) -> (sqlx::PgPool, Identity, DeliveryTarget) {
        let env = &held.env;
        let pool = env.f.db.pool().await;
        let source = admitted(env).await;
        let report = env.report.report_id;
        let revision: String = sqlx::query_scalar(
            "SELECT report_digest FROM profiled_result_reports WHERE report_id=$1",
        )
        .bind(report)
        .fetch_one(&pool)
        .await
        .unwrap();
        let id = publication::identity(
            &mut pool.acquire().await.unwrap(),
            source.project_id,
            report,
            &revision,
            source.repository_id,
        )
        .await
        .unwrap();
        let git = GitTarget {
            repository_id: id.repository_id,
            binding_generation: id.binding_generation,
        };
        let actor = env.f.actor;
        sqlx::query("INSERT INTO repository_onboardings(operation_id,actor_id,request_digest,project_id,repository_id,step,state,created_at_ms,updated_at_ms) VALUES($1,$2,repeat('b',64),$3,$4,'bound',$5,$6,$6)")
            .bind(Uuid::new_v4()).bind(actor).bind(id.project_id).bind(id.repository_id)
            .bind(json!({"binding_generation":id.binding_generation,"default_branch":"main",
                "request":{"github":{"owner":"aq","name":"fixture"}}}))
            .bind(NOW as i64).execute(&pool).await.unwrap();
        let target = aq_delivery::commands::onboarded_target(&pool, id.project_id, git)
            .await
            .unwrap()
            .unwrap();
        (pool, id, target)
    }

    async fn new() -> Self {
        let mut held = Box::pin(granted_with(transport::ProcessOutcome::Failed)).await;
        let (pool, id, target) = Self::bound(&held).await;
        let node = held.env.f.node.node_id;
        let repo = Repo::new();
        let initial = repo.write("fixture.sql", "-- seed node fixture\n").commit();
        let statement = |slot| {
            format!(
                "UPDATE nodes SET machine_key='reviewed-fixture',slot={slot} WHERE id='{node}';\n"
            )
        };
        let before = statement("NULL");
        let after = statement("1");
        let original = repo.write("fixture.sql", &before).commit();
        repo.git(&["checkout", "-q", "--detach", &initial]);
        let amended = repo.write("fixture.sql", &after).commit();
        repo.git(&["checkout", "-q", "main"]);
        repo.git(&["reset", "-q", "--hard", &initial]);
        let unrelated = repo.write("other.sql", "SELECT 1;\n").commit();
        repo.git(&["merge", "-q", "--no-ff", "--no-edit", &amended]);
        let merged = String::from_utf8(repo.git(&["rev-parse", "HEAD"])).unwrap();
        {
            let mut patches = held.git.patches.lock().unwrap();
            for (names, actual) in [
                (
                    (held.base.as_str(), id.head.as_str()),
                    (initial.as_str(), original.as_str()),
                ),
                (
                    (held.base.as_str(), AMENDED),
                    (initial.as_str(), amended.as_str()),
                ),
                (
                    (id.head.as_str(), AMENDED),
                    (original.as_str(), amended.as_str()),
                ),
                ((AMENDED, MAIN), (amended.as_str(), merged.trim())),
                (
                    (held.base.as_str(), UNRELATED),
                    (initial.as_str(), unrelated.as_str()),
                ),
                (
                    (id.head.as_str(), UNRELATED),
                    (original.as_str(), unrelated.as_str()),
                ),
            ] {
                let bytes = repo.git(&["diff", "--binary", "--full-index", actual.0, actual.1]);
                patches.insert((names.0.to_owned(), names.1.to_owned()), bytes);
            }
        }
        // The original, amended and unrelated commits are siblings of the same base.
        // Record both directions so the peer answers the strict ancestry checks.
        {
            let mut ancestry = held.git.ancestry.lock().unwrap();
            for sibling in [AMENDED, UNRELATED] {
                ancestry.insert((id.head.clone(), sibling.into()), false);
                ancestry.insert((sibling.into(), id.head.clone()), false);
            }
        }

        let failure = sqlx::query(&before).execute(&pool).await.unwrap_err();
        assert_eq!(
            failure.as_database_error().unwrap().constraint(),
            Some("nodes_machine_slot_pair")
        );
        let mut tx = pool.begin().await.unwrap();
        assert_eq!(
            sqlx::query(&after)
                .execute(&mut *tx)
                .await
                .unwrap()
                .rows_affected(),
            1
        );
        tx.rollback().await.unwrap();

        let pull = json!({
            "number":467,"html_url":"https://github.com/aq/fixture/pull/467","state":"closed","merged":true,
            "merge_commit_sha":MAIN,"head":{"ref":format!("aq/{}", id.task_id),"sha":AMENDED},
            "base":{"ref":"main","sha":held.base}
        });
        let forge = forge(&mut held, pull).await;
        Self {
            held,
            pool,
            id,
            target,
            forge,
            statement: after,
            route: "correction",
        }
    }

    fn path(&self, suffix: &str, project: Uuid, revision: &str) -> String {
        format!(
            "/api/projects/{project}/results/{}/revisions/{revision}/delivery/{suffix}",
            self.id.report_id
        )
    }

    async fn call(&self, path: &str, input: Option<Value>) -> (StatusCode, Value) {
        let request = axum::http::Request::builder()
            .method(if input.is_some() { "POST" } else { "GET" })
            .uri(path)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(
                input.map(|v| v.to_string()).unwrap_or_default(),
            ))
            .unwrap();
        let response = human_results::routes()
            .with_state(self.held.env.f.state.clone())
            .oneshot(request)
            .await
            .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 262144)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap_or_default())
    }

    async fn inspect(&self) -> Value {
        let path = self.path(self.route, self.id.project_id, &self.id.revision);
        let (status, out) = self
            .call(
                &format!("{path}?repository_id={}", self.id.repository_id),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{out}");
        out
    }

    fn review(&self, shown: &Value) -> Value {
        let criteria: serde_json::Map<_,_> = shown["acceptance_criteria"].as_array().unwrap().iter()
            .map(|c| (c["id"].as_str().unwrap().to_owned(),json!("The corrected fixture sets both machine key and slot. PostgreSQL accepts the exact integrated fixture."))).collect();
        json!({"operation_id":Uuid::new_v4(),"repository_id":self.id.repository_id,
            "review_digest":shown["review_digest"],"acceptance":criteria,
            "commands":[{"command":format!("sqlx: execute {:?}",self.statement),"exit_code":0}]})
    }

    async fn accept(&self, review: Value) -> (StatusCode, Value) {
        self.call(
            &self.path(self.route, self.id.project_id, &self.id.revision),
            Some(review),
        )
        .await
    }

    async fn refuses(&self, review: Value, reason: &str) {
        let (status, out) = self.accept(review).await;
        assert_eq!(status, StatusCode::CONFLICT, "{out}");
        assert!(out.to_string().contains(reason), "{out}");
        self.unsettled().await;
    }

    async fn original(&self) -> (Vec<u8>, Value) {
        sqlx::query_as(
            "SELECT r.report_bytes,to_jsonb(p) FROM profiled_result_reports r
            JOIN delivery_pushed_results p USING(report_id) WHERE r.report_id=$1",
        )
        .bind(self.id.report_id)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    async fn unsettled(&self) {
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM reviewed_revision_deliveries")
            .fetch_one(&self.pool)
            .await
            .unwrap();
        assert_eq!(count, 0);
        assert_eq!(self.held.env.writes.load(Ordering::SeqCst), 0);
        assert!(self.held.env.holds_task().await);
    }
}

const REVIEWER_PATH: &str = "reviewer/actions.sql";
const STANDBY_PATH: &str = "standby-premium.sql";

struct OverlapFixture {
    case: Case,
    repo: Repo,
    base: String,
    original: String,
    main: String,
}

impl OverlapFixture {
    // Small independent fixtures for the two overlap shapes. The production
    // Marketplace source and CI logs are outside this test repository.
    async fn new(path: &str) -> Self {
        let mut held = Box::pin(granted()).await;
        let (pool, id, target) = Case::bound(&held).await;
        let repo = Repo::new();
        std::fs::create_dir(repo.0.path().join("reviewer")).unwrap();
        let (first, later) = if path == REVIEWER_PATH {
            (
                "SELECT true;\n",
                "SELECT 'reviewer' = ANY(ARRAY['owner', 'reviewer']);\n",
            )
        } else {
            ("SELECT 200 = 200;\n", "SELECT (100 + 100) = 200;\n")
        };
        let base = if path == REVIEWER_PATH {
            repo.write(path, "SELECT false;\n").commit()
        } else {
            repo.write("README", "SQL fixtures\n").commit()
        };
        let original = repo.write(path, first).commit();
        let main = repo.write(path, later).commit();
        let statement = std::fs::read_to_string(repo.0.path().join(path)).unwrap();
        assert!(
            sqlx::query_scalar::<_, bool>(&statement)
                .fetch_one(&pool)
                .await
                .unwrap()
        );
        held.history(repo.history(&base, &original, &main));
        let forge = forge(&mut held, Value::Null).await;
        Self {
            case: Case {
                held,
                pool,
                id,
                target,
                forge,
                statement,
                route: "overlap",
            },
            repo,
            base,
            original,
            main,
        }
    }

    fn review(&self, shown: &Value) -> Value {
        let mut review = self.case.review(shown);
        for value in review["acceptance"].as_object_mut().unwrap().values_mut() {
            *value = json!("Executing the reviewed SQL on synced main returned true.");
        }
        let paths: serde_json::Map<_, _> = shown["basis"]["integration"]["overlaps"]
            .as_array().unwrap().iter().map(|overlap| (
                overlap["path"].as_str().unwrap().to_owned(),
                json!("The later edit still enables the retained behavior, verified by the main behavior check."),
            )).collect();
        review["reviewed_paths"] = json!(paths);
        review
    }
}

#[tokio::test]
async fn reviewed_overlap_reviewer_and_standby_fixtures_settle_with_concurrency_and_graph_retry() {
    for (path, retry) in [(REVIEWER_PATH, false), (STANDBY_PATH, true)] {
        let f = Box::pin(OverlapFixture::new(path)).await;
        let c = &f.case;
        let env = &c.held.env;
        let original = c.original().await;
        let shown = c.inspect().await;
        let evidence = &shown["basis"]["integration"];
        assert_eq!(evidence["original_head"], c.id.head);
        assert_eq!(evidence["main_head"], MAIN);
        assert_eq!(evidence["required_checks"], json!(["tests"]));
        let reason = if path == REVIEWER_PATH {
            "the same file changed again later"
        } else {
            "a created file changed later"
        };
        assert_eq!(evidence["overlaps"], json!([{"path":path,"reason":reason}]));
        let (first, later) = f.repo.history(&f.base, &f.original, &f.main);
        use base64::{Engine, engine::general_purpose::STANDARD};
        assert_eq!(shown["patches"]["original"], STANDARD.encode(first));
        assert_eq!(shown["patches"]["later"], STANDARD.encode(later));

        if retry {
            env.recovery.write_status.store(503, Ordering::SeqCst);
        }
        let review = f.review(&shown);
        let (a, b) = tokio::join!(c.accept(review.clone()), c.accept(review.clone()));
        assert_eq!(a.0, StatusCode::OK, "{a:?}");
        assert_eq!(b.0, StatusCode::OK, "{b:?}");
        let receipt = &a.1["receipt"];
        assert_eq!(*receipt, b.1["receipt"]);
        assert_eq!(receipt["basis"], shown["basis"]);
        assert_eq!(receipt["reviewed_paths"], review["reviewed_paths"]);
        assert_eq!(receipt["original_outcome"], "success");
        assert_eq!(c.original().await, original);
        let reads = c.held.git.operations();
        assert_eq!(env.writes.load(Ordering::SeqCst), 1);
        if retry {
            assert_eq!(c.inspect().await["settlement"]["disposition"], "possible");
            assert!(env.holds_task().await);
            let next = sqlx::query_scalar(
                "SELECT next_graph_check_at_ms FROM profiled_auto_settlements WHERE report_id=$1",
            )
            .bind(c.id.report_id)
            .fetch_one(&c.pool)
            .await
            .unwrap();
            env.f.time.store(next, Ordering::SeqCst);
            env.recovery.write_status.store(200, Ordering::SeqCst);
        }
        let (status, replay) = c.accept(review).await;
        assert_eq!(status, StatusCode::OK, "{replay}");
        assert_eq!(replay["receipt"], *receipt);
        assert_eq!(replay["settlement"]["disposition"], "confirmed");
        assert!(replay["settlement"]["graph_receipt"].is_object());
        assert!(!env.holds_task().await);
        assert_eq!(c.held.git.operations(), reads);
        let mut different = f.review(&shown);
        different["reviewed_paths"][path] = json!("different request");
        assert_eq!(c.accept(different).await.0, StatusCode::CONFLICT);
        let writes = env.bodies.lock().unwrap();
        assert_eq!(writes.len(), if retry { 2 } else { 1 });
        if retry {
            assert_eq!(writes[0], writes[1]);
            assert_eq!(env.recovery.lookups.lock().unwrap().len(), 1);
        }
    }
}

#[tokio::test]
async fn reviewed_overlap_refuses_stale_or_incomplete_evidence() {
    let f = Box::pin(OverlapFixture::new(REVIEWER_PATH)).await;
    let c = &f.case;
    let shown = c.inspect().await;
    let review = f.review(&shown);
    for (key, value, reason) in [
        (
            "acceptance",
            json!({"comment":"Approved"}),
            "every pinned acceptance criterion",
        ),
        (
            "reviewed_paths",
            json!({"wrong.ts":"Approved"}),
            "every exact overlapping path",
        ),
        ("commands", json!([]), "passing applicable CI commands"),
        (
            "commands",
            json!([{"command":"behavior check","exit_code":1}]),
            "passing applicable CI commands",
        ),
        (
            "review_digest",
            json!("0".repeat(64)),
            "review evidence is stale",
        ),
    ] {
        let mut wrong = review.clone();
        wrong[key] = value;
        c.refuses(wrong, reason).await;
    }
    let mut generic = review.clone();
    generic.as_object_mut().unwrap().remove("reviewed_paths");
    c.refuses(generic, "explicit path evidence").await;

    c.forge.lock().unwrap().main = "f".repeat(40);
    c.refuses(review.clone(), "branch head changed").await;
    c.forge.lock().unwrap().main = MAIN.into();
    c.forge.lock().unwrap().missing_checks = true;
    c.refuses(review.clone(), "required main CI is missing")
        .await;
    c.forge.lock().unwrap().missing_checks = false;
    c.forge.lock().unwrap().fail = Some(MAIN.into());
    c.refuses(review.clone(), "required main CI failed").await;
    c.forge.lock().unwrap().fail = None;

    let ancestry = (c.id.head.clone(), MAIN.to_owned());
    c.held
        .git
        .ancestry
        .lock()
        .unwrap()
        .insert(ancestry.clone(), false);
    c.refuses(review.clone(), "must descend from the exact original head")
        .await;
    c.held.git.ancestry.lock().unwrap().remove(&ancestry);

    let original_key = (c.held.base.clone(), c.id.head.clone());
    let original_patch = c
        .held
        .git
        .patches
        .lock()
        .unwrap()
        .remove(&original_key)
        .unwrap();
    c.refuses(review.clone(), "exact patch evidence is unavailable")
        .await;
    c.held
        .git
        .patches
        .lock()
        .unwrap()
        .insert(original_key, original_patch);

    f.repo.git(&["rm", REVIEWER_PATH]);
    let removed = f.repo.commit();
    c.held
        .history(f.repo.history(&f.base, &f.original, &removed));
    c.refuses(review.clone(), "an original path was removed")
        .await;
    c.held
        .history(f.repo.history(&f.base, &f.original, &f.base));
    c.refuses(review.clone(), "an original change was reverted")
        .await;
    let broken = "SELECT 'reviewer' = 'owner';\n";
    std::fs::create_dir(f.repo.0.path().join("reviewer")).unwrap();
    let regression = f.repo.write(REVIEWER_PATH, broken).commit();
    c.held
        .history(f.repo.history(&f.base, &f.original, &regression));
    let mut broken_review = f.review(&c.inspect().await);
    let passed: bool = sqlx::query_scalar(broken).fetch_one(&c.pool).await.unwrap();
    assert!(!passed);
    broken_review["commands"] = json!([{"command":broken,"exit_code":i32::from(!passed)}]);
    c.refuses(broken_review, "passing applicable CI commands")
        .await;
    c.held
        .history(f.repo.history(&f.base, &f.original, &f.main));

    sqlx::query("UPDATE project_execution_bindings SET revision=revision+1 WHERE project_id=$1")
        .bind(c.id.project_id)
        .execute(&c.pool)
        .await
        .unwrap();
    c.refuses(review, "review evidence is stale").await;
    let review = f.review(&c.inspect().await);
    let graph = &c.held.env.recovery;
    graph.edit_task(|node| {
        node["acceptance_criteria"] = json!("A newly required behavior");
        node["content_revision"] = json!(node["content_revision"].as_u64().unwrap() + 1);
    });
    c.refuses(review.clone(), "pinned acceptance basis changed")
        .await;
    // The refusal names the route that re-pins the changed basis.
    c.refuses(review.clone(), "result.delivery.independent.show")
        .await;
    sqlx::query("DELETE FROM delivery_pushed_results WHERE report_id=$1")
        .bind(c.id.report_id)
        .execute(&c.pool)
        .await
        .unwrap();
    assert_eq!(c.accept(review).await.0, StatusCode::BAD_REQUEST);
    c.unsettled().await;
}

#[tokio::test]
async fn corrected_467_settles_once_without_changing_the_failed_result() {
    let c = Box::pin(Case::new()).await;
    let state = &c.held.env.f.state;
    let original = c.original().await;
    let first_publication = Uuid::new_v4();
    publication::authorize_redispatch(&c.pool, &c.id, first_publication, c.held.env.f.actor)
        .await
        .unwrap();
    let exact = c.call(&c.path("merged",c.id.project_id,&c.id.revision), Some(json!({
        "operation_id":Uuid::new_v4(),"repository_id":c.id.repository_id,"attempt_id":c.id.attempt_id,
        "assignment_generation":c.held.env.report.binding.assignment_generation,"pull_request":467
    }))).await;
    assert_eq!(exact.0, StatusCode::CONFLICT, "{exact:?}");
    assert!(
        exact.1.to_string().contains("retained_head_not_merged"),
        "{exact:?}"
    );
    // The refusal names the routes for work merged through another change.
    for next in [
        "result.delivery.correction.show",
        "result.delivery.independent.show",
    ] {
        assert!(exact.1.to_string().contains(next), "{next}: {exact:?}");
    }
    assert_eq!(
        settlement::complete_by_playbook(state, c.id.report_id)
            .await
            .unwrap(),
        Settled::NotDeliverable
    );

    let dependent = Uuid::new_v4();
    let prerequisite = || {
        aq_delivery::main_sync::OfferAncestry::of_completed(
            &c.pool,
            c.target.git.clone(),
            dependent,
            vec![c.id.task_id],
        )
    };
    assert!(prerequisite().await.unwrap().pending_delivery().is_some());
    let shown = c.inspect().await;
    assert_eq!(shown["basis"]["integration"]["amended_head"], AMENDED);
    assert_eq!(shown["basis"]["integration"]["merge_sha"], MAIN);
    let review = c.review(&shown);
    let (a, b) = tokio::join!(c.accept(review.clone()), c.accept(review.clone()));
    for (status, answer) in [&a, &b] {
        assert_eq!(*status, StatusCode::OK, "{answer}");
        assert_eq!(answer["receipt"]["fulfills_task"], true);
    }
    assert_eq!(a.1["receipt"], b.1["receipt"]);
    let seen = c.inspect().await;
    assert_eq!(seen["receipt"], a.1["receipt"]);
    assert_eq!(seen["receipt"]["original_outcome"], "failed");
    assert_eq!(seen["settlement"]["disposition"], "confirmed", "{seen}");
    assert!(seen["settlement"]["graph_receipt"].is_object());
    assert_eq!(seen["receipt"]["basis"], shown["basis"]);
    assert_eq!(
        seen["receipt"]["superseded_first_publication"],
        json!(first_publication)
    );
    assert_eq!(
        seen["receipt"]["previous_settlement"]["process_outcome"],
        "failed"
    );
    let publication = publication::inspect(&c.pool, &c.id, None).await.unwrap();
    assert_eq!(
        publication["redispatches"][0]["state"],
        "superseded_by_reviewed_revision"
    );
    assert_eq!(c.original().await, original);
    assert!(!c.held.env.holds_task().await);
    assert_eq!(c.held.env.writes.load(Ordering::SeqCst), 1);
    let reads = c.held.git.operations();
    assert_eq!(c.accept(review.clone()).await.1["receipt"], seen["receipt"]);
    assert_eq!(c.held.git.operations(), reads);
    let mut changed = review;
    changed["review_digest"] = json!("a different review");
    assert_eq!(c.accept(changed).await.0, StatusCode::CONFLICT);

    let follow = aq_delivery::main_sync::MainFollower::new(
        &c.pool,
        &state.source_retention.as_ref().unwrap().config.git_socket,
        || NOW,
    );
    let evidence = prerequisite().await.unwrap();
    c.held
        .git
        .ancestry
        .lock()
        .unwrap()
        .insert((MAIN.into(), c.id.head.clone()), false);
    assert!(
        evidence
            .verify_or_refresh(&follow, &c.id.head, None)
            .await
            .is_err()
    );
    assert!(
        evidence
            .verify_or_refresh(&follow, MAIN, None)
            .await
            .is_ok()
    );

    // Once the dependent's source passes the production ancestry gate, use
    // the normal Started owner for its next (synthetic-host) assignment.
    let old = &c.held.env.f;
    let mut lineage = old.selection.lineage.clone();
    lineage.task_id = dependent;
    let mut next = Box::pin(common::profiled::fixture_on(
        old.db.clone(),
        Some((old.actor, lineage)),
    ))
    .await;
    next.state.config = old.state.config.clone();
    next.profiled.source = old.profiled.source.clone();
    next.profiled.source.base.hex = MAIN.into();
    let (next, start) = Box::pin(native_started::setup_fixture(next, true, true, None)).await;
    let auth = context(&next).await;
    Box::pin(started::record(&next.state, &auth, &start))
        .await
        .unwrap();
}

#[tokio::test]
async fn reviewed_correction_refuses_wrong_scope_revision_and_evidence() {
    let c = Box::pin(Case::new()).await;
    let shown = c.inspect().await;
    let review = c.review(&shown);
    for path in [
        c.path("correction", Uuid::new_v4(), &c.id.revision),
        c.path("correction", c.id.project_id, &"0".repeat(64)),
    ] {
        assert_eq!(
            c.call(&path, Some(review.clone())).await.0,
            StatusCode::NOT_FOUND
        );
    }
    let mut wrong = review.clone();
    wrong["repository_id"] = json!(Uuid::new_v4());
    assert_eq!(c.accept(wrong).await.0, StatusCode::BAD_REQUEST);

    let mut wrong = review.clone();
    wrong["review_digest"] = json!("a stale review");
    c.refuses(wrong, "review evidence is stale").await;
    let mut wrong = review.clone();
    wrong["acceptance"] = json!({});
    c.refuses(wrong, "every pinned acceptance criterion").await;
    let mut wrong = review.clone();
    wrong["commands"][0]["exit_code"] = json!(1);
    c.refuses(wrong, "passing applicable CI commands").await;

    let correct_pr = c.forge.lock().unwrap().pull.clone();
    c.forge.lock().unwrap().pull["head"]["ref"] = json!("aq/some-other-task");
    c.refuses(review.clone(), "no scoped pull request").await;
    c.forge.lock().unwrap().pull = correct_pr.clone();
    c.forge.lock().unwrap().pull["head"]["repo"] = json!({"full_name":"aq/another-repository"});
    c.refuses(review.clone(), "no scoped pull request").await;
    c.forge.lock().unwrap().pull = correct_pr.clone();
    c.forge.lock().unwrap().pull["base"]["ref"] = json!("another-base");
    c.refuses(review.clone(), "no scoped pull request").await;
    c.forge.lock().unwrap().pull = correct_pr.clone();
    c.forge.lock().unwrap().pull["head"]["sha"] = json!(UNRELATED);
    c.refuses(review.clone(), "does not correct the retained change")
        .await;
    c.forge.lock().unwrap().pull = correct_pr;
    c.forge.lock().unwrap().main = "f".repeat(40);
    c.refuses(review.clone(), "branch head changed").await;
    c.forge.lock().unwrap().main = MAIN.into();
    for failing in [AMENDED, MAIN] {
        c.forge.lock().unwrap().fail = Some(failing.into());
        c.refuses(review.clone(), "passing CI is required").await;
    }
    c.forge.lock().unwrap().fail = None;
    c.held
        .git
        .patches
        .lock()
        .unwrap()
        .remove(&(c.id.head.clone(), AMENDED.into()))
        .unwrap();
    c.refuses(review, "exact patch evidence is unavailable")
        .await;
}

#[tokio::test]
async fn reviewed_correction_waits_for_an_explicit_owner_decision() {
    let c = Box::pin(Case::new()).await;
    let review = c.review(&c.inspect().await);
    pending_question(&c).await;
    c.refuses(review, "explicit owner decision is required")
        .await;
}

async fn pending_question(c: &Case) {
    let r = &c.held.env.report.binding;
    let workspace = c.held.env.f.selection.lineage.workspace_id;
    sqlx::query("INSERT INTO question_decisions(decision_id,attempt_id,operation_id,node_id,
        project_id,workspace_id,task_id,session,attempt_generation,question,question_digest,
        subject_revision,decision_revision,state,expires_at_ms,wait_id,created_at_ms)
        VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,'May this change proceed?','fixture',$10,1,'pending',$11,$12,$13)")
        .bind(Uuid::new_v4()).bind(c.id.attempt_id).bind(Uuid::new_v4()).bind(c.held.env.f.node.node_id)
        .bind(c.id.project_id).bind(workspace).bind(c.id.task_id).bind(json!(r.session))
        .bind(r.assignment_generation as i64).bind(&c.id.revision)
        .bind(NOW as i64 + 10_000).bind(Uuid::new_v4()).bind(NOW as i64)
        .execute(&c.pool).await.unwrap();
}

#[tokio::test]
async fn reviewed_overlap_keeps_pending_workspace_checkpoint_and_publication() {
    let f = Box::pin(OverlapFixture::new(STANDBY_PATH)).await;
    let c = &f.case;
    let review = f.review(&c.inspect().await);
    publication::authorize_redispatch(&c.pool, &c.id, Uuid::new_v4(), c.held.env.f.actor)
        .await
        .unwrap();
    c.refuses(review.clone(), "publication_in_flight").await;
    sqlx::query(
        "INSERT INTO task_workspace_services
         (home_project_id,task_id,service,requested_attempt_id) VALUES ($1,$2,'postgres',$3)",
    )
    .bind(c.id.project_id)
    .bind(c.id.task_id)
    .bind(c.id.attempt_id)
    .execute(&c.pool)
    .await
    .unwrap();
    c.refuses(review, "explicit owner decision is required")
        .await;
}

#[cfg(feature = "supervisor_full_access")]
#[tokio::test]
async fn reviewed_overlap_requires_supervisor_project_scope() {
    use crate::common::supervisor::{supervised, supervisor_token};
    let f = Box::pin(OverlapFixture::new(REVIEWER_PATH)).await;
    let c = &f.case;
    let state = &c.held.env.f.state;
    // The bridge can use the exact result's project pin with a shared Graph
    // workspace, where arbitrary owner actions would be refused.
    sqlx::query(
        "INSERT INTO project_execution_bindings
        (project_id,revision,binding,validated_at_ms,binding_observation)
        SELECT $2,revision,binding,validated_at_ms,binding_observation
        FROM project_execution_bindings WHERE project_id=$1",
    )
    .bind(c.id.project_id)
    .bind(Uuid::new_v4())
    .execute(&c.pool)
    .await
    .unwrap();
    let token = supervisor_token(state, &c.pool, Some(c.id.project_id)).await;
    let worker = aq_server::build_worker_router_with_owner_app(
        state.clone(),
        aq_server::build_admin_router(state.clone()),
    );
    let binding = json!({"project_id":c.id.project_id,"repository_id":c.id.repository_id,
        "report_id":c.id.report_id,"revision":c.id.revision});
    let mut other = binding.clone();
    other["project_id"] = json!(Uuid::new_v4());
    assert_eq!(
        supervised(
            &worker,
            &token,
            "result.delivery.overlap.show",
            other.clone()
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let (status, shown) = supervised(
        &worker,
        &token,
        "result.delivery.overlap.show",
        binding.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    let mut wrong = f.review(&shown);
    wrong
        .as_object_mut()
        .unwrap()
        .extend(other.as_object().unwrap().clone());
    assert_eq!(
        supervised(&worker, &token, "result.delivery.overlap.accept", wrong)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    c.unsettled().await;
    let mut review = f.review(&shown);
    review
        .as_object_mut()
        .unwrap()
        .extend(binding.as_object().unwrap().clone());
    let (status, answer) =
        supervised(&worker, &token, "result.delivery.overlap.accept", review).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["receipt"]["reviewer"]["kind"], "supervisor");
    assert_eq!(answer["settlement"]["disposition"], "confirmed");
}

#[cfg(feature = "supervisor_full_access")]
#[tokio::test]
async fn scoped_supervisor_review_defers_to_concurrent_publication() {
    use crate::common::supervisor::{supervised, supervisor_token};
    let c = Box::pin(Case::new()).await;
    let state = &c.held.env.f.state;
    let token = supervisor_token(state, &c.pool, Some(c.id.project_id)).await;
    let worker = aq_server::build_worker_router_with_owner_app(
        state.clone(),
        aq_server::build_admin_router(state.clone()),
    );
    let binding = json!({"project_id":c.id.project_id,"repository_id":c.id.repository_id,
        "report_id":c.id.report_id,"revision":c.id.revision});
    let mut other = binding.clone();
    other["project_id"] = json!(Uuid::new_v4());
    assert_eq!(
        supervised(&worker, &token, "result.delivery.correction.show", other)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let (status, shown) = supervised(
        &worker,
        &token,
        "result.delivery.correction.show",
        binding.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    let mut review = c.review(&shown);
    review
        .as_object_mut()
        .unwrap()
        .extend(binding.as_object().unwrap().clone());

    let operation = Uuid::new_v4();
    let args = json!({"project":c.id.project_id,"task":c.id.task_id,"result_head":c.id.head,
        "result_ready":{"project_id":c.id.project_id,"task_id":c.id.task_id,
            "attempt_id":c.id.attempt_id,"result_id":c.id.report_id}});
    let ns = Uuid::new_v4();
    sqlx::query("INSERT INTO playbook_namespaces(namespace_id,generation,name,workspace_id,project_id,owner_user_id,catalog_digest,source_digest)
        VALUES($1,1,'reviewed-correction-test',$2,$3,$4,repeat('a',64),repeat('b',64))")
        .bind(ns).bind(c.held.env.f.selection.lineage.workspace_id).bind(c.id.project_id).bind(c.held.env.f.actor)
        .execute(&c.pool).await.unwrap();
    sqlx::query("INSERT INTO playbook_host_operations(operation_id,namespace_id,generation,intent_id,command_name,subject_id,subject_revision,request,status,created_at_ms)
        VALUES($1,$2,1,'test','branch.publish',$3,0,$4,'running',$5)")
        .bind(operation).bind(ns).bind(c.id.task_id.to_string()).bind(&args).bind(NOW as i64)
        .execute(&c.pool).await.unwrap();
    let publish = FrozenCommand::new(operation, "branch.publish", &args);
    let run = || {
        supervised(
            &worker,
            &token,
            "result.delivery.correction.accept",
            review.clone(),
        )
    };
    let (dispatch, (status, body)) =
        tokio::join!(publication::reserve(&c.pool, publish, &c.target), run());
    assert!(dispatch.unwrap());
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.to_string().contains("publication_in_flight"), "{body}");
    c.unsettled().await;
    sqlx::query("UPDATE playbook_host_operations SET status='published',output=$2,completed_at_ms=$3 WHERE operation_id=$1")
        .bind(operation).bind(json!({"head":c.id.head})).bind(NOW as i64)
        .execute(&c.pool).await.unwrap();
    let (status, settled) = run().await;
    assert_eq!(status, StatusCode::OK, "{settled}");
    assert_eq!(settled["receipt"]["reviewer"]["kind"], "supervisor");
    assert_eq!(
        settled["receipt"]["reviewer"]["authorized_by"],
        json!(c.held.env.f.actor)
    );
    assert_eq!(settled["settled"], "completed");
    let late = FrozenCommand::new(Uuid::new_v4(), "branch.publish", &args);
    assert!(
        !publication::reserve(&c.pool, late, &c.target)
            .await
            .unwrap()
    );
    assert_eq!(c.held.env.writes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn settings_changed_after_review_acceptance_do_not_hold_automatic_delivery() {
    let c = Box::pin(Case::new()).await;
    let shown = c.inspect().await;
    // Change settings after the explicit review mutation records its receipt,
    // before the separate automatic completion owner checks first dispatch.
    sqlx::raw_sql(
        "CREATE FUNCTION change_settings_after_review() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN UPDATE project_execution_bindings SET revision=revision+1
        WHERE project_id=(NEW.receipt#>>'{basis,identity,project_id}')::uuid;
        RETURN NEW; END $$;
        CREATE TRIGGER change_settings_after_review AFTER INSERT ON reviewed_revision_deliveries
        FOR EACH ROW EXECUTE FUNCTION change_settings_after_review();",
    )
    .execute(&c.pool)
    .await
    .unwrap();
    let (status, answer) = c.accept(c.review(&shown)).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["settlement"]["disposition"], "confirmed", "{answer}");
    let current: i64 =
        sqlx::query_scalar("SELECT revision FROM project_execution_bindings WHERE project_id=$1")
            .bind(c.id.project_id)
            .fetch_one(&c.pool)
            .await
            .unwrap();
    assert_eq!(
        current as u64,
        shown["basis"]["project_revision"].as_u64().unwrap() + 1
    );
    assert!(!c.held.env.holds_task().await);
    assert_eq!(c.held.env.writes.load(Ordering::SeqCst), 1);
}
