use super::*;
use axum::http::StatusCode;

pub(super) async fn unpublished(checks: Vec<aq_admission::outcome::RequiredCheck>) -> Held {
    let (fixture, _, report) = Box::pin(prepare_on_checks(
        fixture().await,
        true,
        true,
        None,
        false,
        Some(default_policy("required")),
        false,
        Some((checks, false)),
    ))
    .await;
    let env = Box::pin(finish_auto_env(
        fixture,
        report,
        StatusCode::OK,
        ReportSource::Legacy { changed: true },
    ))
    .await;
    let head = env.checkpoint.clone();
    Box::pin(synced(env, head)).await
}

pub(super) async fn landings(held: &Held) -> Vec<Value> {
    sqlx::query_scalar("SELECT evidence FROM profiled_delivery_landings WHERE report_id=$1")
        .bind(held.env.report.report_id)
        .fetch_all(&held.env.f.db.pool().await)
        .await
        .unwrap()
}

pub(super) struct NamedMain {
    pub(super) held: Held,
    pub(super) remote: Repo,
    pub(super) scope: main_sync::Scope,
}

impl NamedMain {
    pub(super) async fn new() -> Self {
        let remote = Repo::new();
        let base = remote.write("f", "before\n").commit();
        let head = remote.write("f", "delivered\n").commit();
        remote.write("unrelated", "first main\n").commit();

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
        let mut held = Box::pin(synced(env, head)).await;
        let source = admitted(&held.env).await;
        let scope = main_sync::Scope::new(
            source.project_id,
            source.repository_id,
            source.repository_binding_generation,
            "refs/heads/main",
        );
        let f = &mut held.env.f;
        let config = Arc::make_mut(&mut f.state.config);
        config.delivery = Some(aq_delivery::github::DeliveryConfig::default());
        let profiled = Arc::make_mut(config.profiled_execution.as_mut().unwrap());
        profiled.revision += 1;
        profiled
            .projects
            .push(aq_server::profiled_execution::config::ProjectPolicy {
                project_id: source.project_id,
                enabled: true,
                priority: 0,
                source: aq_admission::SourceSelection::NamedRef {
                    reference: aq_admission::Label::new(scope.reference.clone()).unwrap(),
                },
                retention_handle: Uuid::new_v4(),
                placement: None,
                agent_grants: None,
            });
        aq_server::profiled_execution::policies::install(&f.state)
            .await
            .unwrap();
        f.time.store(NOW as i64 + 1, Ordering::SeqCst);
        *held.git.repo.lock().unwrap() = Some(Repo::new());
        *held.git.followed.lock().unwrap() = Some(Followed {
            scope: scope.clone(),
            remote: remote.0.path().into(),
            time: f.time.clone(),
            available: true,
            pause: None,
        });
        let pool = f.db.pool().await;
        let socket = &f.state.source_retention.as_ref().unwrap().config.git_socket;
        let follower = main_sync::MainFollower::new(&pool, socket, || NOW + 1);
        let initial = follower
            .refresh(&scope, &main_sync::limits(&pool).await.unwrap())
            .await
            .unwrap();
        assert_eq!(initial.head, remote.oid("main"));
        Self {
            held,
            remote,
            scope,
        }
    }

    pub(super) async fn latest(&self) -> MainSync {
        let pool = self.held.env.f.db.pool().await;
        let main = main_sync::latest(&pool, &self.scope)
            .await
            .unwrap()
            .unwrap();
        let central = self.held.git.repo.lock().unwrap();
        let central = central.as_ref().unwrap();
        assert_eq!(central.oid(&self.scope.reference), main.head);
        assert_eq!(
            central.oid(&format!("refs/aq-git/retained/{}", main.retention_handle)),
            main.head
        );
        main
    }

    pub(super) fn available(&self, available: bool) {
        self.held
            .git
            .followed
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .available = available;
    }

    fn receipt(&self, published_head: &str, exit: i32) -> Value {
        let mut receipt = self.held.receipt(Uuid::new_v4(), exit);
        receipt["published_head"] = json!(published_head);
        receipt
    }

    async fn binding(&self, field: &str, value: Value) {
        sqlx::query(
            "UPDATE project_execution_bindings
                     SET binding=jsonb_set(binding,ARRAY[$2],$3) WHERE project_id=$1",
        )
        .bind(self.scope.project_id)
        .bind(field)
        .bind(value)
        .execute(&self.held.env.f.db.pool().await)
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn no_grant_ancestry_refreshes_the_exact_main_and_keeps_the_fences() {
    let case = Box::pin(NamedMain::new()).await;
    let held = &case.held;
    let old = case.latest().await;
    let edited = case.remote.write("f", "edited again\n").commit();
    held.env.f.time.fetch_add(1, Ordering::SeqCst);
    // A supervisor repo.sync can advance central Git without recording a main sync.
    {
        let central = held.git.repo.lock().unwrap();
        let central = central.as_ref().unwrap();
        central.git(&[
            "fetch",
            "-q",
            "--no-tags",
            case.remote.0.path().to_str().unwrap(),
            &case.scope.reference,
        ]);
        central.git(&["update-ref", &case.scope.reference, "FETCH_HEAD"]);
        assert_eq!(central.oid(&case.scope.reference), edited);
    }
    let pool = held.env.f.db.pool().await;
    assert_eq!(
        main_sync::latest(&pool, &case.scope)
            .await
            .unwrap()
            .as_ref(),
        Some(&old),
        "central Git advanced while the recorded sync stayed stale"
    );
    held.refused(
        case.receipt(&old.head, 0),
        "published_head is not the latest synced main",
    )
    .await;
    assert_eq!(case.latest().await.head, edited);
    for (exit, reason) in [(1, observed::CI_FAILED), (0, observed::UNVERIFIABLE)] {
        let (status, response) = held.observe(case.receipt(&edited, exit)).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(response["reason"], reason, "{response}");
    }
    let reverted = case.remote.write("f", "before\n").commit();
    held.env.f.time.fetch_add(1, Ordering::SeqCst);
    let (status, response) = held.observe(case.receipt(&reverted, 0)).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["reason"], observed::REVERTED, "{response}");

    let head = case.remote.write("f", "delivered\n").commit();
    held.env.f.time.fetch_add(1, Ordering::SeqCst);
    let pause = Arc::new(GitPause::default());
    held.git.followed.lock().unwrap().as_mut().unwrap().pause = Some(pause.clone());
    let observe = held.observe(case.receipt(&head, 0));
    tokio::pin!(observe);
    tokio::select! {
        () = pause.entered.notified() => {}
        early = &mut observe => panic!("observation finished before retaining main: {early:?}"),
    }
    let generation = case.scope.binding_generation;
    case.binding("repository_binding_generation", json!(generation + 1))
        .await;
    pause.resume.notify_one();
    let (status, response) = observe.await;
    assert_eq!(status, StatusCode::CONFLICT, "{response}");
    assert!(
        response.to_string().contains("repository binding changed"),
        "{response}"
    );
    case.binding("repository_binding_generation", json!(generation))
        .await;

    let reads = held.git.operations();
    case.binding(
        "publication",
        json!({"mode":"fast_forward","target":"refs/heads/other"}),
    )
    .await;
    held.refused(
        case.receipt(&head, 0),
        "the delivery target is not an enabled named source ref",
    )
    .await;
    case.binding(
        "publication",
        json!({"mode":"fast_forward","target":"refs/heads/main"}),
    )
    .await;
    assert_eq!(
        held.git.operations(),
        reads,
        "refused before contacting Git"
    );
    assert_eq!(case.latest().await.head, head);
    case.available(false);
    let (status, response) = held.observe(case.receipt(&head, 0)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{response}");
    assert!(
        response
            .to_string()
            .contains("cannot refresh published main"),
        "{response}"
    );
    assert!(landings(held).await.is_empty());
    assert!(held.env.holds_task().await);
    assert_eq!(held.env.writes.load(Ordering::SeqCst), 0);

    case.available(true);
    let (status, response) = held.observe(case.receipt(&head, 0)).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["landing"]["main_sync"]["head"], head);
    assert_eq!(
        response["settlement"]["disposition"], "confirmed",
        "{response}"
    );
    assert!(!held.env.holds_task().await);
    assert_eq!(held.env.writes.load(Ordering::SeqCst), 1);
    assert!(held.git.operations().iter().all(|op| {
        matches!(
            op.as_str(),
            "repo.retain_ref" | "contains" | "capabilities" | "diff.patch"
        )
    }));
}

#[tokio::test]
async fn missing_delivery_and_integration_check_settle_only_from_the_certified_main() {
    let ci = aq_delivery::local_integration::required_check();
    let held = Box::pin(unpublished(vec![ci.clone()])).await;
    let env = &held.env;
    env.assert_not_completed(
        &env.settle().await,
        AutoDisposition::Held,
        "required_check_evidence_missing",
    )
    .await;
    assert!(evidence_rows(env).await.is_empty());

    held.history(intact());
    let operation = Uuid::new_v4();
    let mut wrong_main = held.receipt(operation, 0);
    wrong_main["published_head"] = json!("6".repeat(40));
    assert_eq!(held.observe(wrong_main).await.0, StatusCode::CONFLICT);

    let (_, red) = held.observe(held.receipt(operation, 1)).await;
    assert_eq!(red["reason"], observed::CI_FAILED, "{red}");
    held.history(mode_reverted());
    let (_, reverted) = held.observe(held.receipt(operation, 0)).await;
    assert_eq!(reverted["reason"], observed::REVERTED, "{reverted}");
    assert!(landings(&held).await.is_empty());
    assert!(env.holds_task().await);
    assert_eq!(env.writes.load(Ordering::SeqCst), 0);

    held.history(intact());
    let (status, delivered) = held.observe(held.receipt(operation, 0)).await;
    assert_eq!(status, StatusCode::OK, "{delivered}");
    assert_eq!(delivered["settlement"]["disposition"], "confirmed");
    let facts = &delivered["settlement"]["evidence"];
    assert_eq!(facts["source"]["operation_id"], json!(env.source));
    assert_eq!(facts["source"]["checkpoint"], held.head);
    assert_eq!(facts["delivery"]["state"], "published");
    assert_eq!(
        facts["checks"][0]["validator_digest"],
        ci.validator.digest.as_str()
    );
    assert_eq!(facts["checks"][0]["verdict"], "passed");
    assert_eq!(facts["checks"][0]["published_head"], MAIN);
    assert_eq!(facts["checks"][0]["landing_operation_id"], json!(operation));
    assert_eq!(landings(&held).await, vec![delivered["landing"].clone()]);
    assert!(!env.holds_task().await);
    assert!(evidence_rows(env).await.is_empty());

    assert_eq!(
        held.observe(held.receipt(operation, 0)).await,
        (status, delivered)
    );
    let (status, changed) = held.observe(held.receipt(operation, 1)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        changed.to_string().contains("operation ID already used"),
        "{changed}"
    );
    assert_eq!(env.writes.load(Ordering::SeqCst), 1);
    assert_eq!(landings(&held).await.len(), 1);
}

#[tokio::test]
async fn a_publication_refusal_remains_in_history_after_graph_completion() {
    let held = Box::pin(unpublished(vec![])).await;
    let env = &held.env;
    env.delivery("unpublished").await;
    env.assert_not_completed(
        &env.settle().await,
        AutoDisposition::ReworkRequired,
        "delivery_unpublished",
    )
    .await;
    let original = held.delivery_row().await;
    held.history(intact());
    let (status, delivered) = held.observe(held.receipt(Uuid::new_v4(), 0)).await;
    assert_eq!(status, StatusCode::OK, "{delivered}");
    assert_eq!(
        delivered["settlement"]["disposition"], "confirmed",
        "{delivered}"
    );
    assert_eq!(env.writes.load(Ordering::SeqCst), 1);
    assert!(!env.holds_task().await);
    assert_eq!(held.delivery_row().await, original);
}

#[tokio::test]
async fn a_landing_does_not_pass_an_unrelated_validator_or_settle_from_stale_main() {
    let mut check = aq_delivery::local_integration::required_check();
    check.validator.digest = Digest::of(b"different validator");
    let held = Box::pin(unpublished(vec![check])).await;
    let env = &held.env;
    held.history(intact());
    let observation = held.receipt(Uuid::new_v4(), 0);
    let (status, delivered) = held.observe(observation.clone()).await;
    assert_eq!(status, StatusCode::OK, "{delivered}");
    assert_eq!(delivered["verdict"], "delivered");
    assert_eq!(
        delivered["settlement"]["reason"],
        "required_check_evidence_missing"
    );
    assert!(env.holds_task().await);
    assert_eq!(env.writes.load(Ordering::SeqCst), 0);

    advance_main(&held).await;
    let validator = env.validator.clone();
    env.check(
        CheckedSource {
            id: env.source,
            checkpoint: &held.head,
        },
        &validator,
        "passed",
    )
    .await;
    env.assert_not_completed(
        &env.settle().await,
        AutoDisposition::Held,
        "delivery_evidence_missing",
    )
    .await;
    assert_eq!(held.observe(observation).await.0, StatusCode::CONFLICT);
    assert_eq!(landings(&held).await.len(), 1);
}

async fn advance_main(held: &Held) {
    let pool = held.env.f.db.pool().await;
    let source = admitted(&held.env).await;
    main_sync::record(
        &pool,
        &MainSync {
            schema_version: 1,
            project_id: source.project_id,
            repository_id: source.repository_id,
            binding_generation: source.repository_binding_generation,
            reference: "refs/heads/main".into(),
            head: "6".repeat(40),
            retention_handle: Uuid::new_v4(),
            synced_at_ms: NOW + 1,
        },
        NOW + 1,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn concurrent_owner_hold_publication_and_main_sync_are_rechecked_after_git_reads() {
    let held = Box::pin(unpublished(vec![])).await;
    held.history(intact());
    let pool = held.env.f.db.pool().await;
    let owner_gate = "an explicit owner decision";
    for fence in [
        owner_gate,
        observed::PUBLICATION_IN_FLIGHT,
        "published_head is not the latest synced main",
    ] {
        let pause = Arc::new(GitPause::default());
        *held.git.pause_contains.lock().unwrap() = Some(pause.clone());
        let observation = held.observe(held.receipt(Uuid::new_v4(), 0));
        tokio::pin!(observation);
        tokio::select! {
            () = pause.entered.notified() => {}
            early = &mut observation => panic!("observation finished before the Git read: {early:?}"),
        }
        if fence == owner_gate {
            let lineage = &held.env.f.selection.lineage;
            sqlx::query("INSERT INTO task_holds(comment_id,task_id,attempts,project_id,reason,attempt_id,comment_body,held_at)
                         VALUES($1,$2,1,$3,'lineage_cost_budget_exhausted',$4,'fixture owner hold',now())")
                .bind(Uuid::new_v4()).bind(lineage.task_id).bind(lineage.project_id)
                .bind(held.env.report.binding.attempt_id).execute(&pool).await.unwrap();
        } else if fence == observed::PUBLICATION_IN_FLIGHT {
            sqlx::query("INSERT INTO profiled_delivery_evidence(attempt_id,source_operation_id,state,evidence,recorded_at_ms)
                         VALUES($1,$2,'indeterminate','{\"phase\":\"publishing\"}',$3)")
                .bind(held.env.report.binding.attempt_id).bind(held.env.source).bind(NOW as i64)
                .execute(&pool).await.unwrap();
        } else {
            advance_main(&held).await;
        }
        pause.resume.notify_one();
        let (status, response) = observation.await;
        assert_eq!(status, StatusCode::CONFLICT, "{response}");
        assert!(response.to_string().contains(fence), "{response}");
        assert!(landings(&held).await.is_empty());
        assert!(held.env.holds_task().await);
        assert_eq!(held.env.writes.load(Ordering::SeqCst), 0);
        sqlx::query("DELETE FROM task_holds WHERE task_id=$1")
            .bind(held.env.f.selection.lineage.task_id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM profiled_delivery_evidence WHERE attempt_id=$1")
            .bind(held.env.report.binding.attempt_id)
            .execute(&pool)
            .await
            .unwrap();
    }
    let mut receipt = held.receipt(Uuid::new_v4(), 0);
    receipt["published_head"] = json!("6".repeat(40));
    held.git
        .patches
        .lock()
        .unwrap()
        .insert((held.head.clone(), "6".repeat(40)), intact().1);
    let (status, delivered) = held.observe(receipt).await;
    assert_eq!(status, StatusCode::OK, "{delivered}");
    assert!(!held.env.holds_task().await);
}
