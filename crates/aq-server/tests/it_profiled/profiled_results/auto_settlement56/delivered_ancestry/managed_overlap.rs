//! Marketplace D6/D7 shapes, with retained bundles and a host watcher.
use super::*;
use aq_delivery::host_ci::Watcher;
use axum::http::StatusCode;
use hmac::{Hmac, Mac};
use sha2::Sha256;

const D6_PATHS: &[&str] = &[
    "docs/review-task-engine.md",
    "src/app/reviewer/actions.ts",
    "src/app/reviewer/page.tsx",
    "src/app/reviewer/tasks/[id]/page.tsx",
];
const D7_PATHS: &[&str] = &[
    "docs/review-task-engine.md",
    "src/reviews/smoke-results.ts",
    "tests/tasks/standby-premium.test.ts",
];
const SUITE: &str = "marketplace-required-v1";

struct Managed {
    held: Held,
    main: MainSync,
    pool: sqlx::PgPool,
    revision: String,
    handle: Uuid,
    receipt: Value,
    watcher: Watcher,
    key: [u8; 32],
    paths: &'static [&'static str],
}

impl Managed {
    async fn new(paths: &'static [&'static str]) -> Self {
        let repo = Repo::new();
        for path in &paths[..paths.len() - 1] {
            std::fs::create_dir_all(repo.0.path().join(path).parent().unwrap()).unwrap();
            repo.write(path, "before\n");
        }
        let base = repo.commit();
        for path in paths {
            std::fs::create_dir_all(repo.0.path().join(path).parent().unwrap()).unwrap();
            repo.write(path, "retained change\n");
        }
        let head = repo.commit();
        for path in paths {
            repo.write(path, "integrated change after review\n");
        }
        let statement = if paths == D6_PATHS {
            "SELECT 'reviewer' = ANY(ARRAY['owner','reviewer']) AND 'viewer' <> ALL(ARRAY['owner','reviewer'])"
        } else {
            "SELECT sum(premium) = 200 FROM (VALUES (100),(100)) AS standby(premium)"
        };
        repo.write(paths[paths.len() - 1], &format!("{statement}\n"));
        let main_head = repo.commit();
        let tree = repo.oid("HEAD^{tree}");
        let mut f = fixture().await;
        f.profiled.source.base.hex = base;
        let (f, _, report) = Box::pin(prepare_on_checks(
            f,
            true,
            true,
            None,
            false,
            Some(default_policy("required")),
            false,
            Some((
                vec![aq_delivery::local_integration::required_check()],
                false,
            )),
        ))
        .await;
        let env = Box::pin(finish_auto_env(
            f,
            report,
            StatusCode::OK,
            ReportSource::LegacyAt(head.clone()),
        ))
        .await;
        env.check(
            CheckedSource {
                id: env.source,
                checkpoint: &head,
            },
            &env.validator,
            "passed",
        )
        .await;
        env.delivery("indeterminate").await;
        env.assert_not_completed(
            &env.settle().await,
            AutoDisposition::Held,
            "delivery_indeterminate",
        )
        .await;
        let mut held = Box::pin(synced(env, head.clone())).await;
        let source = admitted(&held.env).await;
        let pool = held.env.f.db.pool().await;
        let (revision, handle) = sqlx::query_as(
            "SELECT report_digest,artifact_id FROM profiled_result_reports r
             JOIN source_transfers s USING (attempt_id) WHERE r.report_id=$1 AND s.import_operation_id=$2",
        ).bind(held.env.report.report_id).bind(held.env.source).fetch_one(&pool).await.unwrap();
        let main = MainSync {
            schema_version: 1,
            project_id: source.project_id,
            repository_id: source.repository_id,
            binding_generation: source.repository_binding_generation,
            reference: "refs/heads/main".into(),
            head: main_head,
            retention_handle: Uuid::new_v4(),
            synced_at_ms: NOW + 1,
        };
        main_sync::record(&pool, &main, NOW + 1).await.unwrap();
        held.env.f.time.store(NOW as i64 + 1, Ordering::SeqCst);
        held.git.retained_heads.lock().unwrap().insert(handle, head);
        *held.git.repo.lock().unwrap() = Some(repo);

        let watcher = Watcher {
            required_suite: SUITE.into(),
            max_age_seconds: 60,
            receipt_file: held._dir.path().join("host-ci.json"),
            key_file: held._dir.path().join("watcher-key"),
        };
        let key = rand::random::<[u8; 32]>();
        std::fs::write(&watcher.key_file, key).unwrap();
        let config = Arc::make_mut(&mut held.env.f.state.config);
        config.delivery = None;
        config.host_ci.insert(main.project_id, watcher.clone());
        let steps: serde_json::Map<_, _> = (1..=25)
            .map(|step| {
                let name = format!("check-{step}");
                let hash = Digest::of(name.as_bytes());
                (name, json!({"exit_code":0,"log_sha256":hash.as_str()}))
            })
            .collect();
        let receipt = json!({"schema_version":1,"project_id":main.project_id,
            "repository_id":main.repository_id,"binding_generation":main.binding_generation,
            "commit":main.head,"tree":tree,"suite":SUITE,"completed_at_ms":NOW,"steps":steps});
        Self {
            held,
            main,
            pool,
            revision,
            handle,
            receipt,
            watcher,
            key,
            paths,
        }
    }

    fn sign(&self, receipt: &Value, key: &[u8]) -> Value {
        let mut mac = Hmac::<Sha256>::new_from_slice(key).unwrap();
        mac.update(b"aq.host-ci-receipt.v1\0");
        mac.update(&aq_agent_api::canonical(receipt).unwrap());
        json!({"receipt":receipt,"mac":hex::encode(mac.finalize().into_bytes())})
    }

    fn write(&self, signed: &Value) {
        std::fs::write(&self.watcher.receipt_file, signed.to_string()).unwrap();
    }

    async fn call(&self, input: Option<Value>) -> (StatusCode, Value) {
        self.route("overlap", &self.revision, self.main.repository_id, input)
            .await
    }

    async fn route(
        &self,
        kind: &str,
        revision: &str,
        repository: Uuid,
        input: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut uri = format!(
            "/api/projects/{}/results/{}/revisions/{revision}/delivery/{kind}",
            self.main.project_id, self.held.env.report.report_id
        );
        let method = if input.is_some() {
            "POST"
        } else {
            uri.push_str(&format!("?repository_id={repository}"));
            "GET"
        };
        let request = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(
                input.map(|v| v.to_string()).unwrap_or_default(),
            ))
            .unwrap();
        let res = human_results::routes()
            .with_state(self.held.env.f.state.clone())
            .oneshot(request)
            .await
            .unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 262144).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    async fn inspect(&self) -> Value {
        let (status, shown) = self.call(None).await;
        assert_eq!(status, StatusCode::OK, "{shown}");
        shown
    }

    async fn review(&self, shown: &Value) -> Value {
        let file = format!("{}:{}", self.main.head, self.paths[self.paths.len() - 1]);
        let statement = {
            let repo = self.held.git.repo.lock().unwrap();
            String::from_utf8(repo.as_ref().unwrap().git(&["show", &file])).unwrap()
        };
        assert!(
            sqlx::query_scalar::<_, bool>(&statement)
                .fetch_one(&self.pool)
                .await
                .unwrap()
        );
        let acceptance: serde_json::Map<_, _> = shown["acceptance_criteria"]
            .as_array()
            .unwrap()
            .iter()
            .map(|criterion| {
                (
                    criterion["id"].as_str().unwrap().into(),
                    json!("The reviewed integrated behavior returned true in PostgreSQL."),
                )
            })
            .collect();
        assert!(!acceptance.is_empty());
        let reviewed_paths: serde_json::Map<_, _> = self
            .paths
            .iter()
            .map(|path| {
                (
                    (*path).into(),
                    json!("The later edit preserves the pinned behavior."),
                )
            })
            .collect();
        json!({"operation_id":Uuid::new_v4(),"repository_id":self.main.repository_id,
            "review_digest":shown["review_digest"],"acceptance":acceptance,"reviewed_paths":reviewed_paths,
            "commands":[{"command":statement,"exit_code":0}]})
    }

    async fn no_grant_or_push(&self) {
        let env = &self.held.env;
        let actual: (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM delivery_git_grants WHERE attempt_id=$1),
              (SELECT count(*) FROM delivery_pushed_results WHERE attempt_id=$1 OR report_id=$2),
              (SELECT count(*) FROM repository_onboardings WHERE repository_id=$3)",
        )
        .bind(env.report.binding.attempt_id)
        .bind(env.report.report_id)
        .bind(self.main.repository_id)
        .fetch_one(&self.pool)
        .await
        .unwrap();
        assert_eq!(actual, (0, 0, 0));
    }

    async fn original(&self) -> (Vec<u8>, Vec<u8>, Value, Value) {
        sqlx::query_as(
            "SELECT report_bytes,receipt_bytes,s.receipt,b.binding FROM profiled_result_reports r
             JOIN source_transfers s USING(attempt_id)
             JOIN project_execution_bindings b ON b.project_id=$3
             WHERE r.report_id=$1 AND s.import_operation_id=$2",
        )
        .bind(self.held.env.report.report_id)
        .bind(self.held.env.source)
        .bind(self.main.project_id)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }
}

async fn settles(case: &Managed, recover_receipt: bool) {
    case.no_grant_or_push().await;
    let original = case.original().await;
    let signed = case.sign(&case.receipt, &case.key);
    case.write(&signed);
    let shown = case.inspect().await;
    let env = &case.held.env;
    let basis = &shown["basis"];
    assert_eq!(
        basis["identity"],
        json!({
            "project_id":case.main.project_id,"repository_id":case.main.repository_id,
            "binding_generation":case.main.binding_generation,"task_id":env.f.selection.lineage.task_id,
            "attempt_id":env.report.binding.attempt_id,"report_id":env.report.report_id,
            "revision":case.revision,"head":env.checkpoint,
            "checkpoint":{"receipt_id":env.source,"retention_handle":case.handle},
        })
    );
    assert_eq!(
        basis["assignment_generation"],
        env.report.binding.assignment_generation
    );
    assert_eq!(basis["target"]["default_branch"], "main");
    assert_eq!(basis["integration"]["host_ci_receipt"], signed);
    assert_eq!(basis["integration"]["required_checks"], json!([SUITE]));
    assert_eq!(basis["integration"]["merge_sha"], case.main.head);
    let paths: Vec<_> = basis["integration"]["overlaps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|overlap| overlap["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, case.paths);

    let review = case.review(&shown).await;
    if recover_receipt {
        env.recovery.write_status.store(503, Ordering::SeqCst);
    }
    let (first, same) = tokio::join!(
        case.call(Some(review.clone())),
        case.call(Some(review.clone()))
    );
    assert_eq!(first.0, StatusCode::OK, "{first:?}");
    assert_eq!(same.0, StatusCode::OK, "{same:?}");
    assert_eq!(first.1["receipt"], same.1["receipt"]);
    assert_eq!(first.1["receipt"]["basis"], *basis);
    assert_eq!(first.1["receipt"]["original_outcome"], "success");
    assert_eq!(
        first.1["receipt"]["previous_settlement"]["delivery"]["state"],
        "indeterminate"
    );
    if recover_receipt {
        assert_eq!(first.1["settlement"]["disposition"], "possible");
        assert!(env.holds_task().await);
        let when = sqlx::query_scalar(
            "SELECT next_graph_check_at_ms FROM profiled_auto_settlements WHERE report_id=$1",
        )
        .bind(env.report.report_id)
        .fetch_one(&case.pool)
        .await
        .unwrap();
        env.f.time.store(when, Ordering::SeqCst);
        env.recovery.has_receipt.store(true, Ordering::SeqCst);
        // A possible Graph write is recovered by the original no-grant owner,
        // even after the watcher has removed its live receipt file.
        std::fs::remove_file(&case.watcher.receipt_file).unwrap();
        let mut cursor = None;
        aq_server::profiled_execution::expiry::check_graph_completion(&env.f.state, &mut cursor)
            .await
            .unwrap();
        assert_eq!(cursor, Some(env.report.report_id));
        assert_eq!(env.recovery.lookups.lock().unwrap().len(), 1);
    }
    assert_eq!(env.writes.load(Ordering::SeqCst), 1);
    let (status, replay) = case.call(Some(review.clone())).await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(replay["receipt"], first.1["receipt"]);
    assert_eq!(replay["settlement"]["disposition"], "confirmed");
    assert_eq!(
        replay["settlement"]["operation_id"],
        first.1["settlement"]["operation_id"]
    );
    assert!(replay["settlement"]["graph_receipt"].is_object());
    assert_eq!(case.inspect().await["receipt"], replay["receipt"]);
    let settlement = env.settle().await;
    assert_eq!(settlement.disposition, AutoDisposition::Confirmed);
    assert_eq!(settlement.evidence["decided_by"], "default_policy");
    assert_eq!(
        settlement.evidence["reviewed_revision"],
        review["operation_id"]
    );
    assert!(!env.holds_task().await);
    assert_eq!(env.writes.load(Ordering::SeqCst), 1);

    let mut different = review;
    different["operation_id"] = json!(Uuid::new_v4());
    assert_eq!(case.call(Some(different)).await.0, StatusCode::CONFLICT);
    case.no_grant_or_push().await;
    assert_eq!(case.original().await, original);
}

#[tokio::test]
async fn marketplace_d6_managed_overlap_settles_once() {
    let case = Box::pin(Managed::new(D6_PATHS)).await;
    Box::pin(settles(&case, false)).await;
}

#[tokio::test]
async fn marketplace_d7_managed_overlap_recovers_graph_receipt_once() {
    let case = Box::pin(Managed::new(D7_PATHS)).await;
    Box::pin(settles(&case, true)).await;
}

#[tokio::test]
async fn managed_overlap_freeze_requires_exact_fresh_authenticated_ci_and_retention() {
    let case = Box::pin(Managed::new(D6_PATHS)).await;
    let refusal = |response: (StatusCode, Value), reason: &str| {
        assert_eq!(response.0, StatusCode::CONFLICT, "{response:?}");
        assert!(response.1.to_string().contains(reason), "{response:?}");
    };
    refusal(case.call(None).await, "missing or unreadable");
    case.write(&case.sign(&case.receipt, Uuid::new_v4().as_bytes()));
    refusal(case.call(None).await, "unauthenticated");
    for (field, value, reason) in [
        ("project_id", json!(Uuid::new_v4()), "does not match"),
        ("repository_id", json!(Uuid::new_v4()), "does not match"),
        ("binding_generation", json!(2), "does not match"),
        ("commit", json!("a".repeat(40)), "does not match"),
        ("tree", json!("b".repeat(40)), "does not match"),
        ("suite", json!("different-suite"), "does not match"),
        (
            "completed_at_ms",
            json!(NOW - u64::from(case.watcher.max_age_seconds) * 1000),
            "stale",
        ),
        ("completed_at_ms", json!(NOW + 2), "future"),
        ("steps", json!({}), "passing required CI"),
    ] {
        let mut wrong = case.receipt.clone();
        wrong[field] = value;
        case.write(&case.sign(&wrong, &case.key));
        refusal(case.call(None).await, reason);
    }
    case.write(&case.sign(&case.receipt, &case.key));
    let review = case.review(&case.inspect().await).await;
    assert_eq!(
        case.route("overlap", &"0".repeat(64), case.main.repository_id, None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        case.route("overlap", &case.revision, Uuid::new_v4(), None)
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    refusal(
        case.route("correction", &case.revision, case.main.repository_id, None)
            .await,
        "use an overlap review",
    );

    let env = &case.held.env;
    case.held
        .git
        .retained_heads
        .lock()
        .unwrap()
        .remove(&case.handle);
    refusal(case.call(None).await, "retained source head differs");
    case.held
        .git
        .retained_heads
        .lock()
        .unwrap()
        .insert(case.handle, case.main.head.clone());
    refusal(
        case.call(Some(review.clone())).await,
        "retained source head differs",
    );
    case.held
        .git
        .retained_heads
        .lock()
        .unwrap()
        .insert(case.handle, env.checkpoint.clone());

    let mut newer = case.receipt.clone();
    newer["completed_at_ms"] = json!(NOW + 1);
    case.write(&case.sign(&newer, &case.key));
    refusal(
        case.call(Some(review.clone())).await,
        "review evidence is stale",
    );
    case.write(&case.sign(&case.receipt, &case.key));

    let onboarding = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO repository_onboardings
         (operation_id,actor_id,request_digest,project_id,repository_id,step,state,created_at_ms,updated_at_ms)
         VALUES($1,$2,repeat('b',64),$3,$4,'bound',$5,$6,$6)",
    )
    .bind(onboarding)
    .bind(env.f.actor)
    .bind(case.main.project_id)
    .bind(case.main.repository_id)
    .bind(json!({"binding_generation":case.main.binding_generation,"default_branch":"main",
        "request":{"github":{"owner":"aq","name":"fixture"}}}))
    .bind(NOW as i64)
    .execute(&case.pool)
    .await
    .unwrap();
    refusal(case.call(None).await, "requires forge verification");
    sqlx::query("DELETE FROM repository_onboardings WHERE operation_id=$1")
        .bind(onboarding)
        .execute(&case.pool)
        .await
        .unwrap();

    let attempt = env.report.binding.attempt_id;
    sqlx::query(
        "INSERT INTO task_workspace_services(home_project_id,task_id,service,requested_attempt_id)
         VALUES ($1,$2,'postgres',$3)",
    )
    .bind(case.main.project_id)
    .bind(env.f.selection.lineage.task_id)
    .bind(attempt)
    .execute(&case.pool)
    .await
    .unwrap();
    refusal(
        case.call(Some(review.clone())).await,
        "explicit owner decision is required",
    );
    sqlx::query("DELETE FROM task_workspace_services WHERE requested_attempt_id=$1")
        .bind(attempt)
        .execute(&case.pool)
        .await
        .unwrap();

    sqlx::query(
        "DELETE FROM attempt_handoffs WHERE attempt_id=$1 AND reason='workspace_expansion'",
    )
    .bind(attempt)
    .execute(&case.pool)
    .await
    .unwrap();

    sqlx::query("UPDATE profiled_delivery_evidence SET evidence=evidence||'{\"phase\":\"publishing\"}' WHERE attempt_id=$1")
        .bind(env.report.binding.attempt_id).execute(&case.pool).await.unwrap();
    refusal(
        case.call(Some(review.clone())).await,
        "another delivery path",
    );
    sqlx::query(
        "UPDATE profiled_delivery_evidence SET evidence=evidence-'phase' WHERE attempt_id=$1",
    )
    .bind(env.report.binding.attempt_id)
    .execute(&case.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE source_transfers SET manifest=jsonb_set(manifest,'{attempt,generation}',to_jsonb($2::bigint)) WHERE import_operation_id=$1")
        .bind(env.source).bind(env.report.binding.assignment_generation as i64 + 1)
        .execute(&case.pool).await.unwrap();
    refusal(
        case.call(Some(review.clone())).await,
        "no confirmed retained source",
    );
    sqlx::query("DELETE FROM source_transfers WHERE import_operation_id=$1")
        .bind(env.source)
        .execute(&case.pool)
        .await
        .unwrap();
    refusal(
        case.call(Some(review)).await,
        "no confirmed retained source",
    );
    assert!(env.holds_task().await);
    assert_eq!(env.writes.load(Ordering::SeqCst), 0);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM reviewed_revision_deliveries")
        .fetch_one(&case.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}
