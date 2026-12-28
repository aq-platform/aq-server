//! Task 27bbf312: the exact retained commit reached protected main through
//! another pull request's branch. aq-server PR 438 carried task c7a1e3f0's
//! head 449148a1 on a verification branch; PR 441 carried task 81dec455's
//! head 3442c910 on another task's branch. Later edits of files the result
//! changed made main's ancestry delivery refuse, and the correction route
//! found no merged task-branch pull request. The reviewed correction now
//! finds the integration from the retained commit and settles it through
//! its existing review and completion owner. Git patches and SQL are real.
use super::*;
use aq_delivery::{
    commands::{DeliveryTarget, FrozenCommand, GitTarget},
    retained_publication::{self as publication, Identity},
};
use axum::{extract::State, http::StatusCode, routing::get};

/// PR 438's head: a verification branch on the exact retained commit.
const VERIFY: &str = "4384384384384384384384384384384384384384";
/// PR 441's head: another task's branch carrying the retained commit.
const OTHER: &str = "4414414414414414414414414414414414414414";
/// A commit with the same patch as the retained one, made again.
const SIMILAR: &str = "5005005005005005005005005005005005005005";

const FILE: &str = "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\n";
const CHANGED: &str = "one\nTWO\nthree\nfour\nfive\nsix\nseven\neight\n";
const EDITED: &str = "one\nTwo, edited later\nthree\nfour\nfive\nsix\nseven\neight\n";
const RESULTS: &str = "alpha\nbeta\ngamma\ndelta\nepsilon\nzeta\neta\ntheta\n";
const RESULTS_CHANGED: &str = "alpha\nBETA\ngamma\ndelta\nepsilon\nzeta\neta\ntheta\n";
const RESULTS_EDITED: &str = "alpha\nBeta, edited later\ngamma\ndelta\nepsilon\nzeta\neta\ntheta\n";

struct Forge {
    pulls: Vec<Value>,
    /// Pull requests listed from the task branch itself (none by default).
    task_pulls: Vec<Value>,
    main: String,
    fail: Option<String>,
}

async fn forge(held: &mut Held, pulls: Vec<Value>) -> Arc<Mutex<Forge>> {
    let peer = Arc::new(Mutex::new(Forge {
        pulls,
        task_pulls: Vec::new(),
        main: MAIN.into(),
        fail: None,
    }));
    let checks = |State(peer): State<Arc<Mutex<Forge>>>,
                  axum::extract::Path(sha): axum::extract::Path<String>| async move {
        let peer = peer.lock().unwrap();
        let conclusion = if peer.fail.as_deref() == Some(&sha) {
            "failure"
        } else {
            "success"
        };
        Json(
            json!({"check_runs":[{"name":"tests","status":"completed","conclusion":conclusion,"app":{"id":8}}]}),
        )
    };
    let detail = |State(peer): State<Arc<Mutex<Forge>>>,
                  axum::extract::Path(number): axum::extract::Path<u64>| async move {
        let peer = peer.lock().unwrap();
        let found = (peer.pulls.iter().chain(&peer.task_pulls))
            .find(|p| p["number"] == number)
            .cloned();
        match found {
            Some(pull) => (StatusCode::OK, Json(pull)),
            None => (StatusCode::NOT_FOUND, Json(json!({"message":"Not Found"}))),
        }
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
        // The task branch itself was never merged, unless a test says so.
        .route("/repos/aq/fixture/pulls", get(|State(peer): State<Arc<Mutex<Forge>>>| async move {
            Json(json!(peer.lock().unwrap().task_pulls))
        }))
        .route("/repos/aq/fixture/pulls/{number}", get(detail))
        .route("/repos/aq/fixture/commits/{sha}/pulls", get(|State(peer): State<Arc<Mutex<Forge>>>| async move {
            Json(json!(peer.lock().unwrap().pulls))
        }))
        .route("/repos/aq/fixture/commits/{sha}/check-runs", get(checks))
        .route("/repos/aq/fixture/commits/{sha}/status", get(|| async {Json(json!({"statuses":[]}))}))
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

fn pull(number: u64, branch: &str, head: &str, base: &str) -> Value {
    json!({
        "number":number,"html_url":format!("https://github.com/aq/fixture/pull/{number}"),
        "state":"closed","merged":true,"merge_commit_sha":MAIN,
        "head":{"ref":branch,"sha":head,"repo":{"full_name":"aq/fixture"}},
        "base":{"ref":"main","sha":base,"repo":{"full_name":"aq/fixture"}}
    })
}

/// What synced main holds after the integration.
#[derive(Clone, Copy)]
enum Later {
    /// Only an unrelated file changed.
    Intact,
    /// Both changed files edited again: the production case.
    Edited,
    /// One changed file put back to its pre-change content.
    Reverted,
}

struct Case {
    held: Held,
    pool: sqlx::PgPool,
    id: Identity,
    target: DeliveryTarget,
    forge: Arc<Mutex<Forge>>,
    repo: Repo,
    original: String,
    mains: HashMap<&'static str, String>,
}

impl Case {
    /// `pulls(base)`: the merged pull requests the forge associates with the
    /// retained commit.
    async fn new(pulls: impl FnOnce(&str) -> Vec<Value>) -> Self {
        let held = Box::pin(granted()).await;
        Box::pin(Self::on(held, pulls)).await
    }

    async fn on(mut held: Held, pulls: impl FnOnce(&str) -> Vec<Value>) -> Self {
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
        sqlx::query("INSERT INTO repository_onboardings(operation_id,actor_id,request_digest,project_id,repository_id,step,state,created_at_ms,updated_at_ms) VALUES($1,$2,repeat('b',64),$3,$4,'bound',$5,$6,$6)")
            .bind(Uuid::new_v4()).bind(env.f.actor).bind(id.project_id).bind(id.repository_id)
            .bind(json!({"binding_generation":id.binding_generation,"default_branch":"main",
                "request":{"github":{"owner":"aq","name":"fixture"}}}))
            .bind(NOW as i64).execute(&pool).await.unwrap();
        let target = aq_delivery::commands::onboarded_target(&pool, id.project_id, git)
            .await
            .unwrap()
            .unwrap();

        // Real history: the retained change edits both files; the
        // verification branch and another task's branch carry it.
        let repo = Repo::new();
        let initial = repo
            .write("host_rejection.rs", FILE)
            .write("results.rs", RESULTS)
            .commit();
        let original = repo
            .write("host_rejection.rs", CHANGED)
            .write("results.rs", RESULTS_CHANGED)
            .commit();
        let verify = repo.write("verify.txt", "verified\n").commit();
        repo.git(&["checkout", "-q", "-B", "other", &original]);
        let other = repo.write("other_task.rs", "another task\n").commit();
        repo.git(&["checkout", "-q", "-B", "similar", &initial]);
        let similar = repo
            .write("host_rejection.rs", CHANGED)
            .write("results.rs", RESULTS_CHANGED)
            .write("similar.txt", "the same patch, committed again\n")
            .commit();
        repo.git(&["checkout", "-q", "-B", "synced", &verify]);
        repo.git(&["merge", "-q", "--no-edit", &other]);
        let mut mains = HashMap::new();
        mains.insert("intact", repo.write("unrelated.rs", "u\n").commit());
        mains.insert(
            "edited",
            repo.write("host_rejection.rs", EDITED)
                .write("results.rs", RESULTS_EDITED)
                .commit(),
        );
        repo.git(&["checkout", "-q", "-B", "reverted", &mains["intact"]]);
        mains.insert("reverted", repo.write("host_rejection.rs", FILE).commit());
        {
            let mut patches = held.git.patches.lock().unwrap();
            for (names, actual) in [
                (
                    (held.base.as_str(), id.head.as_str()),
                    (&initial, &original),
                ),
                ((id.head.as_str(), VERIFY), (&original, &verify)),
                ((id.head.as_str(), OTHER), (&original, &other)),
                ((id.head.as_str(), SIMILAR), (&original, &similar)),
            ] {
                let bytes = repo.git(&["diff", "--binary", "--full-index", actual.0, actual.1]);
                patches.insert((names.0.to_owned(), names.1.to_owned()), bytes);
            }
        }
        // A coincidentally similar patch is not the retained commit.
        held.git
            .ancestry
            .lock()
            .unwrap()
            .insert((id.head.clone(), SIMILAR.into()), false);
        let pulls = pulls(&held.base);
        let forge = forge(&mut held, pulls).await;
        let c = Self {
            held,
            pool,
            id,
            target,
            forge,
            repo,
            original,
            mains,
        };
        c.later(Later::Edited);
        c
    }

    /// Serve `retained head..current main` as `later`'s history.
    fn later(&self, later: Later) {
        let main = &self.mains[match later {
            Later::Intact => "intact",
            Later::Edited => "edited",
            Later::Reverted => "reverted",
        }];
        let bytes = self
            .repo
            .git(&["diff", "--binary", "--full-index", &self.original, main]);
        self.held.git.patches.lock().unwrap().insert(
            (
                self.id.head.clone(),
                self.forge.lock().unwrap().main.clone(),
            ),
            bytes,
        );
    }

    fn path(&self) -> String {
        format!(
            "/api/projects/{}/results/{}/revisions/{}/delivery/correction",
            self.id.project_id, self.id.report_id, self.id.revision
        )
    }

    async fn call(&self, input: Option<Value>) -> (StatusCode, Value) {
        let uri = match input {
            Some(_) => self.path(),
            None => format!("{}?repository_id={}", self.path(), self.id.repository_id),
        };
        let request = axum::http::Request::builder()
            .method(if input.is_some() { "POST" } else { "GET" })
            .uri(uri)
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
        let (status, out) = self.call(None).await;
        assert_eq!(status, StatusCode::OK, "{out}");
        out
    }

    /// Evidence for every pinned criterion and for each listed later edit.
    fn review(&self, shown: &Value) -> Value {
        let criteria: serde_json::Map<_, _> = shown["acceptance_criteria"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                (
                    c["id"].as_str().unwrap().to_owned(),
                    json!("The retained admission artifacts are individually releasable on the integrated main."),
                )
            })
            .collect();
        let mut review = json!({"operation_id":Uuid::new_v4(),"repository_id":self.id.repository_id,
            "review_digest":shown["review_digest"],"acceptance":criteria,
            "commands":[{"command":"cargo nextest run -p aq-server --test it_profiled","exit_code":0}]});
        let edits: serde_json::Map<_, _> = shown["basis"]["integration"]["later_edits"]["paths"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|p| {
                (
                    p["path"].as_str().unwrap().to_owned(),
                    json!("The later edit rewords the line and keeps the pinned behavior."),
                )
            })
            .collect();
        if !edits.is_empty() {
            review["later_edits"] = Value::Object(edits);
        }
        review
    }

    async fn refuses(&self, review: Value, reason: &str) {
        let (status, out) = self.call(Some(review)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{reason}: {out}");
        assert!(out.to_string().contains(reason), "{reason}: {out}");
        self.unsettled().await;
    }

    async fn inspect_refuses(&self, reason: &str) {
        let (status, out) = self.call(None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{reason}: {out}");
        assert!(out.to_string().contains(reason), "{reason}: {out}");
        self.unsettled().await;
    }

    async fn original_report(&self) -> (Vec<u8>, Value) {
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

#[path = "alternate_integration/over_limit.rs"]
mod over_limit;
#[path = "alternate_integration/reviewed_merge.rs"]
mod reviewed_merge;
#[path = "alternate_integration/workspace_target.rs"]
mod workspace_target;

#[test]
fn supervisor_reviews_the_alternate_integration_and_restores_worker_admission() {
    common::on_large_stack(supervisor_recovery);
}

async fn supervisor_recovery() {
    use super::followthrough::{
        fill_admission_capacity, ledger, setup_supervisor_worker, start_new_offer, sweep,
    };
    use aq_admission::control::{ControlReply, decode_reply};
    use aq_stall_ladder::followthrough::Outcome;
    use common::supervisor::{supervised, supervisor_token};

    let (mut worker, held) = Box::pin(setup_supervisor_worker()).await;
    let c = Box::pin(Case::on(held, |base| {
        vec![pull(438, "verify/449148a", VERIFY, base)]
    }))
    .await;
    let env = &c.held.env;
    let project = c.id.project_id;
    let worker_project = worker.env.lineage.project_id;
    *worker.metadata.lock().unwrap() = json!({"aq:project_id":worker_project});
    env.recovery.active.lock().unwrap()["metadata"] = json!({"aq:project_id":project});
    common::set_source_limits(&c.pool, 4 * 1024 * 1024, 1024 * 1024).await;

    let mut tx = common::sealed::replica(&c.pool).await;
    for _ in 0..10 {
        let id = common::sealed::artifact(&mut tx, project, NOW as i64 - 700_000).await;
        common::sealed::link_artifact(&mut tx, c.id.attempt_id, id).await;
    }
    tx.commit().await.unwrap();
    let now = (worker.env.env.state.clock)()
        .timestamp_millis()
        .max(NOW as i64);
    fill_admission_capacity(&c.pool, project, now, 4042).await;
    let (status, before) = common::native_offer::poll(&worker).await;
    assert_eq!(status, StatusCode::OK, "{before}");
    assert_eq!(before["body"]["offers"], json!([]));
    common::native_offer::assembled(&worker).await;
    let capacity =
        aq_swarm::admission::read(&mut c.pool.acquire().await.unwrap(), &[project], now, true)
            .await
            .unwrap()
            .pop()
            .unwrap();
    assert_eq!(capacity.server.artifacts_needed, 10);
    assert!(
        capacity
            .candidates
            .iter()
            .any(|candidate| candidate.attempt_id == c.id.attempt_id
                && candidate.releasable_artifacts >= 10)
    );

    let original = c.original_report().await;
    env.f.time.store(NOW as i64 + 3_600_000, Ordering::SeqCst);
    let state = &env.f.state;
    let token = supervisor_token(state, &c.pool, None).await;
    sweep(&c.held).await;
    c.unsettled().await;
    let saved = ledger(&c.pool).await;
    let finding = saved
        .findings
        .values()
        .find(|f| f.cause.subject == c.id.report_id)
        .unwrap();
    assert!(
        finding
            .evidence
            .iter()
            .any(|evidence| evidence.contains(observed::UNVERIFIABLE)),
        "{finding:?}"
    );
    let [action] = finding.actions.as_slice() else {
        panic!("{finding:?}")
    };
    assert_eq!(action.command, "result.delivery.correction.accept");
    assert_eq!(action.outcome, Outcome::Done);
    assert_eq!(c.held.receipts().await, 0);

    let machine = aq_server::build_worker_router_with_owner_app(
        state.clone(),
        aq_server::build_admin_router(state.clone()),
    );
    let key = json!({"project_id":project,"report_id":c.id.report_id,
        "revision":c.id.revision,"repository_id":c.id.repository_id});
    let (status, shown) = supervised(
        &machine,
        &token,
        "result.delivery.correction.show",
        key.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(shown["basis"]["integration"]["pull_request"], 438);
    let notice: String = sqlx::query_scalar(
        "SELECT body FROM mailbox_messages WHERE body LIKE 'review requested:%'",
    )
    .fetch_one(&c.pool)
    .await
    .unwrap();
    assert!(notice.contains(shown["review_digest"].as_str().unwrap()));
    assert!(notice.contains("host_rejection.rs") && notice.contains("results.rs"));
    let mut review = c.review(&shown);
    review
        .as_object_mut()
        .unwrap()
        .extend(key.as_object().unwrap().clone());
    let accept = "result.delivery.correction.accept";
    let (status, first) = supervised(&machine, &token, accept, review.clone()).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["settled"], "completed");
    assert_eq!(first["receipt"]["reviewer"]["kind"], "supervisor");
    assert_eq!(first["receipt"]["acceptance"], review["acceptance"]);
    assert_eq!(first["receipt"]["later_edits"], review["later_edits"]);
    let (status, repeated) = supervised(&machine, &token, accept, review).await;
    assert_eq!(status, StatusCode::OK, "{repeated}");
    assert_eq!(first["receipt"], repeated["receipt"]);
    assert_eq!(c.original_report().await, original);
    assert_eq!(env.writes.load(Ordering::SeqCst), 1);
    assert!(!env.holds_task().await);
    let cleared =
        aq_swarm::admission::read(&mut c.pool.acquire().await.unwrap(), &[project], now, true)
            .await
            .unwrap()
            .pop()
            .unwrap();
    assert_eq!(cleared.project.artifacts_needed, 0);
    assert_eq!(cleared.server.artifacts_needed, 0);
    assert!(cleared.candidates.is_empty());

    let (status, offered) = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        common::native_offer::poll_offered(&worker),
    )
    .await
    .expect("the worker should receive an offer after the cap clears");
    assert_eq!(status, StatusCode::OK, "{offered}");
    let ControlReply::Poll(page) = decode_reply(&serde_json::to_vec(&offered).unwrap()).unwrap()
    else {
        panic!("{offered}")
    };
    let [offer] = page.offers.as_slice() else {
        panic!("{offered}")
    };
    assert_eq!(
        offer.offered.lifecycle_binding.task_id,
        worker.env.lineage.task_id
    );
    let attempt = start_new_offer(&mut worker, offer).await;
    let started: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM profiled_started_receipts WHERE attempt_id=$1)",
    )
    .bind(attempt)
    .fetch_one(&c.pool)
    .await
    .unwrap();
    assert!(started);
}

/// The production case of task c7a1e3f0 (PR 438): later edits of both files
/// the result changed go to a specific review; the accepted review settles
/// once, keeps the original report and lets a dependent start for real.
#[tokio::test]
async fn verification_branch_integration_settles_once_after_a_specific_review() {
    let c = Box::pin(Case::new(|base| {
        vec![pull(438, "verify/449148a", VERIFY, base)]
    }))
    .await;
    let original = c.original_report().await;
    let shown = c.inspect().await;
    let integration = &shown["basis"]["integration"];
    assert_eq!(integration["route"], "alternate_branch", "{shown}");
    assert_eq!(integration["pull_request"], 438);
    assert_eq!(integration["head_branch"], "verify/449148a");
    assert_eq!(integration["retained_head"], c.id.head.as_str());
    assert_eq!(integration["pull_request_head"], VERIFY);
    assert_eq!(integration["merge_sha"], MAIN);
    assert_eq!(integration["main_head"], MAIN);
    assert_eq!(integration["later_edits"]["state"], "review_required");
    let listed: Vec<&str> = integration["later_edits"]["paths"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["path"].as_str().unwrap())
        .collect();
    assert_eq!(listed, ["host_rejection.rs", "results.rs"]);

    let review = c.review(&shown);
    let mut missing_criterion = review.clone();
    missing_criterion["acceptance"] = json!({});
    c.refuses(missing_criterion, "every pinned acceptance criterion")
        .await;

    // The later edits are reviewed by path, or the review is refused.
    let mut partial = review.clone();
    partial["later_edits"]
        .as_object_mut()
        .unwrap()
        .remove("results.rs");
    c.refuses(partial, "each later edit listed for review")
        .await;
    let mut none = review.clone();
    none.as_object_mut().unwrap().remove("later_edits");
    c.refuses(none, "each later edit listed for review").await;

    let (a, b) = tokio::join!(c.call(Some(review.clone())), c.call(Some(review.clone())));
    for (status, answer) in [&a, &b] {
        assert_eq!(*status, StatusCode::OK, "{answer}");
        assert_eq!(answer["receipt"]["fulfills_task"], true);
    }
    assert_eq!(a.1["receipt"], b.1["receipt"]);
    assert_eq!(a.1["receipt"]["later_edits"], review["later_edits"]);
    let seen = c.inspect().await;
    assert_eq!(seen["receipt"], a.1["receipt"]);
    assert_eq!(seen["receipt"]["basis"], shown["basis"]);
    assert_eq!(seen["settlement"]["disposition"], "confirmed", "{seen}");
    // Idempotent: the same review returns the same receipt without reads.
    let reads = c.held.git.operations();
    assert_eq!(
        c.call(Some(review.clone())).await.1["receipt"],
        seen["receipt"]
    );
    assert_eq!(c.held.git.operations(), reads);
    assert_eq!(c.original_report().await, original);
    assert!(!c.held.env.holds_task().await);
    assert_eq!(c.held.env.writes.load(Ordering::SeqCst), 1);

    // The released task admits its dependent's real start.
    let dependent = Uuid::new_v4();
    aq_delivery::main_sync::OfferAncestry::of_completed(
        &c.pool,
        c.target.git.clone(),
        dependent,
        vec![c.id.task_id],
    )
    .await
    .unwrap();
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

/// Task 81dec455 (PR 441): another task's branch carried the retained head.
/// This task is proven alone; with no ambiguous later edit no path review is
/// accepted.
#[tokio::test]
async fn another_tasks_branch_integration_is_proven_for_this_task_alone() {
    let c = Box::pin(Case::new(|base| {
        vec![pull(441, "aq/another-task", OTHER, base)]
    }))
    .await;
    c.later(Later::Intact);
    let shown = c.inspect().await;
    let integration = &shown["basis"]["integration"];
    assert_eq!(integration["pull_request"], 441);
    assert_eq!(integration["pull_request_head"], OTHER);
    assert_eq!(integration["later_edits"]["state"], "intact");
    assert!(integration["carried_patch_sha256"].is_string());
    let review = c.review(&shown);
    let mut extra = review.clone();
    extra["later_edits"] = json!({"other_task.rs":"not the retained change"});
    c.refuses(extra, "each later edit listed for review").await;
    let (status, answer) = c.call(Some(review)).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["settled"], "completed");
}

#[tokio::test]
async fn reverts_similar_patches_other_repositories_and_ambiguity_are_refused() {
    let c = Box::pin(Case::new(|base| {
        vec![pull(438, "verify/449148a", VERIFY, base)]
    }))
    .await;
    let review = c.review(&c.inspect().await);
    let correct = c.forge.lock().unwrap().pulls.clone();

    c.later(Later::Reverted);
    c.inspect_refuses("a later edit reverts the retained change")
        .await;
    c.later(Later::Edited);

    let base = c.held.base.clone();
    c.forge.lock().unwrap().pulls = vec![pull(500, "similar", SIMILAR, &base)];
    c.inspect_refuses("does not contain the exact retained commit")
        .await;
    let mut fork = correct[0].clone();
    fork["head"]["repo"] = json!({"full_name":"someone/fixture"});
    c.forge.lock().unwrap().pulls = vec![fork];
    c.inspect_refuses("comes from another repository").await;
    c.forge.lock().unwrap().pulls = vec![
        correct[0].clone(),
        pull(441, "aq/another-task", OTHER, &base),
    ];
    c.inspect_refuses("ambiguous integration").await;
    c.forge.lock().unwrap().pulls = Vec::new();
    c.inspect_refuses("no scoped pull request").await;
    c.forge.lock().unwrap().pulls = correct;

    for failing in [VERIFY, MAIN] {
        c.forge.lock().unwrap().fail = Some(failing.into());
        c.refuses(review.clone(), "passing CI is required").await;
    }
    c.forge.lock().unwrap().fail = None;
    c.forge.lock().unwrap().main = "f".repeat(40);
    c.refuses(review.clone(), "branch head changed").await;
    c.forge.lock().unwrap().main = MAIN.into();

    // A review recorded against another repository binding is refused.
    let mut wrong = review.clone();
    wrong["repository_id"] = json!(Uuid::new_v4());
    assert_eq!(c.call(Some(wrong)).await.0, StatusCode::BAD_REQUEST);
    c.unsettled().await;

    // A newly bound generation cannot use the original generation's review.
    sqlx::query(
        "UPDATE project_execution_bindings
         SET revision=revision+1, binding=jsonb_set(binding,'{repository_binding_generation}',to_jsonb($2::bigint))
         WHERE project_id=$1",
    )
    .bind(c.id.project_id)
    .bind(i64::try_from(c.id.binding_generation + 1).unwrap())
    .execute(&c.pool)
    .await
    .unwrap();
    c.refuses(
        review,
        "delivery target differs from the retained repository",
    )
    .await;
}

#[tokio::test]
async fn an_alternate_integration_waits_for_owner_gates_and_publication() {
    let c = Box::pin(Case::new(|base| {
        vec![pull(438, "verify/449148a", VERIFY, base)]
    }))
    .await;
    let review = c.review(&c.inspect().await);

    // A pending owner question on the original attempt.
    let r = &c.held.env.report.binding;
    let workspace = c.held.env.f.selection.lineage.workspace_id;
    let question = Uuid::new_v4();
    sqlx::query("INSERT INTO question_decisions(decision_id,attempt_id,operation_id,node_id,
        project_id,workspace_id,task_id,session,attempt_generation,question,question_digest,
        subject_revision,decision_revision,state,expires_at_ms,wait_id,created_at_ms)
        VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,'May this change proceed?','fixture',$10,1,'pending',$11,$12,$13)")
        .bind(question).bind(c.id.attempt_id).bind(Uuid::new_v4()).bind(c.held.env.f.node.node_id)
        .bind(c.id.project_id).bind(workspace).bind(c.id.task_id).bind(json!(r.session))
        .bind(r.assignment_generation as i64).bind(&c.id.revision)
        .bind(NOW as i64 + 10_000).bind(Uuid::new_v4()).bind(NOW as i64)
        .execute(&c.pool).await.unwrap();
    c.refuses(review.clone(), "explicit owner decision is required")
        .await;
    sqlx::query("DELETE FROM question_decisions WHERE decision_id=$1")
        .bind(question)
        .execute(&c.pool)
        .await
        .unwrap();

    // A pending review decision for this result also retains its authority.
    let subject = "d".repeat(64);
    let decision = Uuid::new_v4();
    sqlx::query("INSERT INTO review_subjects(subject_digest,report_id,project_id,workspace_id,task_id,sealed_version,key_id,nonce,ciphertext)
                 VALUES($1,$2,$3,$4,$5,1,'fixture',decode(repeat('00',12),'hex'),decode(repeat('00',16),'hex'))")
        .bind(&subject).bind(c.id.report_id).bind(c.id.project_id).bind(workspace).bind(c.id.task_id)
        .execute(&c.pool).await.unwrap();
    sqlx::query("INSERT INTO human_decision_requests(decision_id,requester_id,operation_id,request_digest,subject_digest,decision_revision,state,expires_at_ms,sealed_version,key_id,nonce,ciphertext)
                 VALUES($1,$2,$3,repeat('a',64),$4,1,'pending',$5,1,'fixture',decode(repeat('00',12),'hex'),decode(repeat('00',16),'hex'))")
        .bind(decision).bind(c.held.env.f.actor).bind(Uuid::new_v4()).bind(subject)
        .bind(NOW as i64 + 10_000).execute(&c.pool).await.unwrap();
    c.refuses(review.clone(), "explicit owner decision is required")
        .await;
    sqlx::query("DELETE FROM human_decision_requests WHERE decision_id=$1")
        .bind(decision)
        .execute(&c.pool)
        .await
        .unwrap();

    // A publication of the result in flight.
    let operation = Uuid::new_v4();
    let args = json!({"project":c.id.project_id,"task":c.id.task_id,"result_head":c.id.head,
        "result_ready":{"project_id":c.id.project_id,"task_id":c.id.task_id,
            "attempt_id":c.id.attempt_id,"result_id":c.id.report_id}});
    let ns = Uuid::new_v4();
    sqlx::query("INSERT INTO playbook_namespaces(namespace_id,generation,name,workspace_id,project_id,owner_user_id,catalog_digest,source_digest)
        VALUES($1,1,'alternate-integration-test',$2,$3,$4,repeat('a',64),repeat('b',64))")
        .bind(ns).bind(workspace).bind(c.id.project_id).bind(c.held.env.f.actor)
        .execute(&c.pool).await.unwrap();
    sqlx::query("INSERT INTO playbook_host_operations(operation_id,namespace_id,generation,intent_id,command_name,subject_id,subject_revision,request,status,created_at_ms)
        VALUES($1,$2,1,'test','branch.publish',$3,0,$4,'running',$5)")
        .bind(operation).bind(ns).bind(c.id.task_id.to_string()).bind(&args).bind(NOW as i64)
        .execute(&c.pool).await.unwrap();
    let publish = FrozenCommand::new(operation, "branch.publish", &args);
    assert!(
        publication::reserve(&c.pool, publish, &c.target)
            .await
            .unwrap()
    );
    c.refuses(review.clone(), "publication_in_flight").await;
    sqlx::query("UPDATE playbook_host_operations SET status='published',output=$2,completed_at_ms=$3 WHERE operation_id=$1")
        .bind(operation).bind(json!({"head":c.id.head})).bind(NOW as i64)
        .execute(&c.pool).await.unwrap();
    let (status, settled) = c.call(Some(review)).await;
    assert_eq!(status, StatusCode::OK, "{settled}");
    assert_eq!(settled["settled"], "completed");
}
