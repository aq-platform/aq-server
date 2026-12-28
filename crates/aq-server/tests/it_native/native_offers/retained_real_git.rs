//! Composed recovery qualification. Worker/host stop and checkpoint receipts use
//! the existing synthetic-worker fixture. Source admission, retained input
//! creation, supervisor retry and publication use the ordinary owners and real Git.
use super::{handoff, holds, launches};
use crate::common::{
    self,
    native_offer::{self, Case},
};
use aq_admission::{Label, SourceSelection};
use aq_delivery::local_integration::Plan;
use aq_server::profiled_execution::settlement;
use base64::Engine;
use serde_json::{Value, json};
use std::{path::Path, sync::Arc};
use uuid::Uuid;
#[allow(dead_code)]
#[path = "../../support/actual_git_owner.rs"]
mod actual_git_owner;
use actual_git_owner::{Owner, git};
#[path = "retained_real_git/graph.rs"]
mod graph;

async fn availability(c: &Case, sequence: u64) {
    let revision: i64 =
        sqlx::query_scalar("SELECT revision FROM intelligence_registry WHERE singleton")
            .fetch_one(&c.env.env.pool)
            .await
            .unwrap();
    let mut sample = c.env.manual.clone();
    sample["operation_id"] = json!(Uuid::new_v4());
    sample["expected_revision"] = json!(revision);
    sample["sequence"] = json!(sequence);
    let (status, body) = common::selection::call(
        &aq_server::build_admin_router(c.env.env.state.clone()),
        "/api/intelligence/observations",
        Some(sample),
        "owner@localhost",
    )
    .await;
    assert_eq!(status, 200, "{body}");
}
async fn commit(path: &Path, file: &str, bytes: &[u8], message: &str) -> String {
    std::fs::write(path.join(file), bytes).unwrap();
    git(path, &["add", "."]).await;
    git(path, &["commit", "-m", message]).await;
    git(path, &["rev-parse", "HEAD"]).await
}
async fn publication(c: &Case, report: Uuid) -> settlement::AutoSettlement {
    let state = &c.env.env.state;
    for _ in 0..200 {
        if let Some(s) = Box::pin(settlement::publication::deliver_then_settle(
            state,
            &state.delivery().unwrap(),
            report,
        ))
        .await
        .unwrap()
            && s.reason.as_deref() != Some("delivery_evidence_missing")
        {
            return s;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("publication owner did not finish report {report}");
}

#[tokio::test]
#[ignore = "requires pinned actual aq-git/Git and disposable PostgreSQL"]
async fn supervisor_recovers_retained_patch_and_fast_forwards_once() {
    Box::pin(qualify(false)).await;
}
#[tokio::test]
#[ignore = "requires pinned actual aq-git/Git and disposable PostgreSQL"]
async fn supervisor_recovery_conflict_preserves_original_and_main() {
    Box::pin(qualify(true)).await;
}
async fn pin(owner: &Owner, repo: Uuid, head: &str) -> Uuid {
    let oid = json!({"algorithm":"sha1","hex":head});
    let workspace = owner
        .call(repo, "workspace.create", json!({"base":oid}))
        .await;
    let checkpoint = owner
        .call(
            repo,
            "workspace.checkpoint",
            json!({"workspace_id":workspace["workspace_id"],
        "expected_generation":1,"expected_head":oid,"quiescent":true,"mode":"head"}),
        )
        .await;
    serde_json::from_value(checkpoint["retention_handle"].clone()).unwrap()
}
async fn qualify(conflict: bool) {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("aq_refusal=debug")
        .with_test_writer()
        .try_init();
    actual_git_owner::verify_pins();
    let mut c = native_offer::setup_with_policy(
        r#"{"schema_version":1,"kind":"aq.default-completion.v1","delivery":"required"}"#,
    )
    .await;
    let root = c.env.env._dir.path().to_path_buf();
    git(
        &root,
        &["init", "--bare", "--initial-branch=main", "remote.git"],
    )
    .await;
    git(&root, &["clone", "remote.git", "worker"]).await;
    let worker = root.join("worker");
    commit(&worker, "source", b"old\n", "initial main").await;
    git(&worker, &["push", "origin", "HEAD:main"]).await;
    // Externally advance main before the first admission.
    let source = commit(
        &worker,
        "external",
        b"before admission\n",
        "external source",
    )
    .await;
    git(&worker, &["push", "origin", "HEAD:main"]).await;
    git(&root, &["clone", "remote.git", "external"]).await;
    let retained = commit(
        &worker,
        "source",
        b"retained implementation\n",
        "retained work",
    )
    .await;
    git(&worker, &["push", "origin", "HEAD:saved"]).await;
    git(
        &worker,
        &["push", "origin", &format!("{source}:refs/heads/integrated")],
    )
    .await;
    println!("REAL_RECOVERY_ENTRY conflict={conflict} source={source} retained={retained}");
    let repo = c.env.frozen.project.binding.repository_id;
    let project = c.env.lineage.project_id;
    let task = c.env.lineage.task_id;
    let pool = c.env.env.pool.clone();
    let mut owner = Owner::start(&root, "real-recovery").await;
    // As in the retained entry reproduction, socket creation alone does not
    // prove that the foreground service is accepting connections yet.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if tokio::net::UnixStream::connect(&owner.socket).await.is_ok() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("foreground Git owner must accept connections");
    owner.call(repo, "repo.register", json!({"identity":"synthetic-native-repository",
        "mode":"central","remote_url":root.join("remote.git"),"allow_file_transport":true,
        "allowed_refs":["refs/heads/main","refs/heads/saved","refs/heads/integrated"],"allowed_targets":["refs/heads/main"]})).await;
    owner.call(repo, "repo.sync", json!({})).await;
    let mut config = (*c.env.env.state.config).clone();
    // This qualifies local fast-forward delivery, whose owner runs without a
    // delivery-playbook Git grant. No enrollment row or grant is removed.
    config.delivery = None;
    let profiled = Arc::make_mut(config.profiled_execution.as_mut().unwrap());
    profiled.revision += 1;
    profiled.projects[0].source = SourceSelection::NamedRef {
        reference: Label::new("refs/heads/main").unwrap(),
    };
    c.env.env.state.config = Arc::new(config);
    c.env.env.state.clock = Arc::new(chrono::Utc::now);
    c.env.env.state.source_retention = Some(Arc::new(
        aq_server::source_retention::Runtime::new(
            aq_server::source_retention::SourceRetentionConfig {
                keep_per_task: 2,
                max_age: 30 * 86400,
                git_socket: owner.socket.clone(),
                git_root: owner.root.clone(),
                staging_root: root.join("staging"),
                bulk_concurrency: 1,
                incomplete_ttl_secs: 60,
                git_deadline_ms: 30_000,
            },
        )
        .unwrap(),
    ));
    common::set_source_limits(&pool, 4_194_304, 1_048_576).await;
    common::roles::save(
        &pool,
        c.env.actor,
        aq_profiles::roles::Kind::Execution,
        "sandbox",
        &common::roles::execution(32768),
    )
    .await;
    sqlx::query("UPDATE project_execution_bindings SET binding=jsonb_set(binding,'{publication}',$2) WHERE project_id=$1")
        .bind(project).bind(json!({"mode":"fast_forward","target":"refs/heads/main"})).execute(&pool).await.unwrap();
    aq_server::profiled_execution::policies::install(&c.env.env.state)
        .await
        .unwrap();
    availability(&c, 2).await;
    let (status, body) = native_offer::poll_offered(&c).await;
    println!(
        "REAL_RECOVERY admission_status={status} refusal={:?}",
        aq_role_settings::refusals::shown(&pool, task).await
    );
    assert_eq!(status, 200, "{body}");
    let first = handoff::sole_offer(&body);
    let predecessor = first.offered.lifecycle_binding.attempt_id;
    let admitted: Value = sqlx::query_scalar("SELECT observation FROM admission_source_observations s JOIN profiled_launches l ON l.source_observation_id=s.observation_id WHERE l.attempt_id=$1")
        .bind(predecessor).fetch_one(&pool).await.unwrap();
    assert_eq!(admitted["resolved_object"]["hex"], source, "{admitted}");
    // Keep the existing synthetic worker's acceptance/start/stop clock at
    // the offered instant. Source admission above and every recovery source
    // refresh below use wall time; no freshness window is enlarged.
    let offered_at = first.offered.clock.server_time_ms as i64 + 1;
    c.env.env.state.clock =
        Arc::new(move || chrono::DateTime::from_timestamp_millis(offered_at).unwrap());
    let grant = handoff::granted(&mut c, &first).await;
    let external = root.join("external");
    let target = if conflict {
        commit(
            &external,
            "source",
            b"conflicting external implementation\n",
            "conflicting target",
        )
        .await
    } else {
        commit(
            &external,
            "unrelated",
            b"concurrent edit\n",
            "concurrent target",
        )
        .await
    };
    git(&external, &["push", "origin", "HEAD:main"]).await;
    owner.call(repo, "repo.sync", json!({})).await;
    // Current main automatically retries an unrelated target move. A real
    // one-shot remote hook refusal keeps the original clean result unpublished
    // so the supervisor's retained recovery path can be exercised too.
    let hook = root.join("remote.git/hooks/pre-receive");
    if !conflict {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(&hook, b"#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let original_handle = pin(&owner, repo, &retained).await;
    println!(
        "REAL_RECOVERY_ENTRY task={task} predecessor={predecessor} target={target} original_handle={original_handle}"
    );
    let original = handoff::record_stopped_result(
        &c,
        &grant,
        &retained,
        handoff::Completion::Retained {
            handle: original_handle,
            conflict: false,
        },
    )
    .await;
    c.env.env.state.clock = Arc::new(chrono::Utc::now);
    let stopped = publication(&c, original).await;
    assert_eq!(
        stopped.reason.as_deref(),
        Some("delivery_unpublished"),
        "{stopped:?}"
    );
    if !conflict {
        std::fs::remove_file(&hook).unwrap();
    }
    println!("REAL_RECOVERY original_report={original} unpublished={stopped:?}");
    let original_bytes: Vec<u8> =
        sqlx::query_scalar("SELECT report_bytes FROM profiled_result_reports WHERE report_id=$1")
            .bind(original)
            .fetch_one(&pool)
            .await
            .unwrap();
    let original_source: Value = sqlx::query_scalar("SELECT jsonb_build_object('manifest',manifest,'receipt',receipt,'central_receipt',central_receipt) FROM source_transfers WHERE attempt_id=$1")
        .bind(predecessor).fetch_one(&pool).await.unwrap();
    holds::owner_actions(&mut c).await;
    let token = common::supervisor::supervisor_token(&c.env.env.state, &pool, Some(project)).await;
    let operation = Uuid::new_v4();
    let request = json!({"operation_id":operation,"reason":"qualify retained integration",
        "params":{"project_id":project,"task_id":task,"expected_version":"1","fresh":true}});
    for _ in 0..2 {
        let receipt = holds::supervisor_command(&c, &token, "task.retry", &request).await;
        assert_eq!(receipt["data"]["disposition"], "confirmed", "{receipt}");
    }
    let plan: Plan = serde_json::from_value(
        sqlx::query_scalar::<_, Value>(
            "SELECT plan FROM retained_local_integrations WHERE operation_id=$1",
        )
        .bind(operation)
        .fetch_one(&pool)
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(plan.validate());
    assert_eq!(plan.source_base, source);
    assert_eq!(plan.source_head, retained);
    availability(&c, 3).await;
    let (status, body) = native_offer::poll_offered(&c).await;
    println!(
        "REAL_RECOVERY admission_status={status} refusal={:?}",
        aq_role_settings::refusals::shown(&pool, task).await
    );
    assert_eq!(status, 200, "{body}");
    let next = handoff::sole_offer(&body);
    let attempt = next.offered.lifecycle_binding.attempt_id;
    let admitted: Value = sqlx::query_scalar("SELECT observation FROM admission_source_observations s JOIN profiled_launches l ON l.source_observation_id=s.observation_id WHERE l.attempt_id=$1")
        .bind(attempt).fetch_one(&pool).await.unwrap();
    assert_eq!(admitted["resolved_object"]["hex"], target, "{admitted}");
    let payload = launches::startup_text(&c, &next).await;
    assert!(payload.contains(&serde_json::to_string(&plan).unwrap()));
    let attempts: Vec<Uuid> = sqlx::query_scalar(
        "SELECT attempt_id FROM retained_local_integration_attempts WHERE operation_id=$1",
    )
    .bind(operation)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(attempts, vec![attempt]);
    println!(
        "REAL_RECOVERY conflict={conflict} task={task} source={source} retained={retained} target={target} predecessor={predecessor} original_report={original} operation={operation} integration_attempt={attempt}"
    );
    // Integrate exactly the input delivered to this synthetic worker.
    git(&worker, &["fetch", "origin", "main"]).await;
    git(&worker, &["checkout", "--detach", "origin/main"]).await;
    let patch = base64::engine::general_purpose::STANDARD
        .decode(&plan.patch_base64)
        .unwrap();
    std::fs::write(root.join("retained.patch"), patch).unwrap();
    let applied = tokio::process::Command::new(std::env::var("AQ_TEST_GIT_EXECUTABLE").unwrap())
        .current_dir(&worker)
        .args([
            "apply",
            "--3way",
            root.join("retained.patch").to_str().unwrap(),
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(
        applied.status.success(),
        !conflict,
        "{}",
        String::from_utf8_lossy(&applied.stderr)
    );
    let offered_at = next.offered.clock.server_time_ms as i64 + 1;
    c.env.env.state.clock =
        Arc::new(move || chrono::DateTime::from_timestamp_millis(offered_at).unwrap());
    let next_grant = handoff::granted(&mut c, &next).await;
    let integrated = if conflict {
        let paths = git(&worker, &["diff", "--name-only", "--diff-filter=U"]).await;
        assert_eq!(paths, "source");
        target.clone()
    } else {
        git(&worker, &["commit", "-m", "integrate exact retained patch"]).await;
        let head = git(&worker, &["rev-parse", "HEAD"]).await;
        git(&worker, &["merge-base", "--is-ancestor", &target, &head]).await;
        assert_eq!(
            git(&worker, &["show", "HEAD:source"]).await,
            "retained implementation"
        );
        assert_eq!(
            git(&worker, &["show", "HEAD:unrelated"]).await,
            "concurrent edit"
        );
        git(&worker, &["push", "origin", "HEAD:integrated"]).await;
        owner.call(repo, "repo.sync", json!({})).await;
        head
    };
    let handle = pin(&owner, repo, &integrated).await;
    let report = handoff::record_stopped_result(
        &c,
        &next_grant,
        &integrated,
        handoff::Completion::Retained { handle, conflict },
    )
    .await;
    c.env.env.state.clock = Arc::new(chrono::Utc::now);
    let mut graph = None;
    if conflict {
        let settled = settlement::settle_after_record(&c.env.env.state, report)
            .await
            .unwrap()
            .unwrap();
        assert_ne!(settled.disposition, settlement::AutoDisposition::Confirmed);
        let conclusion: String = sqlx::query_scalar("SELECT convert_from(report_bytes,'UTF8')::jsonb->>'conclusion' FROM profiled_result_reports WHERE report_id=$1")
            .bind(report).fetch_one(&pool).await.unwrap();
        assert!(conclusion.contains("conflict in source"));
        let revision: String = sqlx::query_scalar(
            "SELECT report_digest FROM profiled_result_reports WHERE report_id=$1",
        )
        .bind(report)
        .fetch_one(&pool)
        .await
        .unwrap();
        let shown = holds::supervisor_command(
            &c,
            &token,
            "result.show",
            &json!({
            "params":{"result_id":report,"revision":revision}}),
        )
        .await;
        assert!(shown.to_string().contains("conflict in source"), "{shown}");
        let reports: i64 =
            sqlx::query_scalar("SELECT count(*) FROM profiled_result_reports WHERE attempt_id=$1")
                .bind(attempt)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(reports, 1);
        println!("REAL_RECOVERY conflict_report={report} supervisor={shown}");
        let assessment = aq_server::profiled_execution::replacement::assess_task(
            &c.env.env.state,
            task,
            chrono::Utc::now().timestamp_millis() as u64,
        )
        .await
        .unwrap();
        assert_eq!(
            assessment.blocked(),
            Some("retained_integration_attempt_exhausted")
        );
    } else {
        let settled = settlement::settle_after_record(&c.env.env.state, report)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            settled.reason.as_deref(),
            Some("required_check_evidence_missing")
        );
        // This disposable repository's CI is a patch-whitespace check plus the
        // file-content assertions above, all run against the exact retained head.
        git(&worker, &["diff", "--check", &target, &integrated]).await;
        let revision: String = sqlx::query_scalar(
            "SELECT report_digest FROM profiled_result_reports WHERE report_id=$1",
        )
        .bind(report)
        .fetch_one(&pool)
        .await
        .unwrap();
        graph = Some(graph::CompletionPeer::install(&mut c).await);
        let check_operation = Uuid::new_v4();
        let check = json!({"operation_id":check_operation,
            "params":{"project_id":project,"report_id":report,"revision":revision,"operation_id":check_operation,
                "head":integrated,"commands":[{"command":format!("git diff --check {target} {integrated}"),"exit_code":0}]}});
        for _ in 0..2 {
            let receipt =
                holds::supervisor_command(&c, &token, "result.integration.check", &check).await;
            println!("REAL_RECOVERY ci={receipt}");
        }
        let settled = publication(&c, report).await;
        assert_eq!(
            settled.disposition,
            settlement::AutoDisposition::Confirmed,
            "{settled:?}"
        );
        git(&external, &["fetch", "origin", "main"]).await;
        assert_eq!(
            git(&external, &["show", "origin/main:source"]).await,
            "retained implementation"
        );
        assert_eq!(
            git(&external, &["show", "origin/main:unrelated"]).await,
            "concurrent edit"
        );
        let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM profiled_auto_settlements WHERE report_id=$1 AND disposition='confirmed'")
            .bind(report).fetch_one(&pool).await.unwrap();
        assert_eq!(rows, 1);
        assert_eq!(settled.dispatch_count, 1);
        assert_eq!(
            graph
                .as_ref()
                .unwrap()
                .writes
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        println!("REAL_RECOVERY report={report} integrated={integrated} settlement={settled:?}");
    }
    assert_eq!(
        git(&external, &["ls-remote", "origin", "refs/heads/main"])
            .await
            .split_whitespace()
            .next(),
        Some(if conflict {
            target.as_str()
        } else {
            integrated.as_str()
        })
    );
    let unchanged: Vec<u8> =
        sqlx::query_scalar("SELECT report_bytes FROM profiled_result_reports WHERE report_id=$1")
            .bind(original)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(unchanged, original_bytes);
    let unchanged_source: Value = sqlx::query_scalar("SELECT jsonb_build_object('manifest',manifest,'receipt',receipt,'central_receipt',central_receipt) FROM source_transfers WHERE attempt_id=$1")
        .bind(predecessor).fetch_one(&pool).await.unwrap();
    assert_eq!(unchanged_source, original_source);
    assert_eq!(
        git(&external, &["ls-remote", "origin", "refs/heads/saved"])
            .await
            .split_whitespace()
            .next(),
        Some(retained.as_str())
    );
    let still_retained = owner
        .call(
            repo,
            "retention.inspect",
            json!({"handle_id":original_handle,"limit":1}),
        )
        .await;
    assert_eq!(still_retained["state"], "active", "{still_retained}");
    assert!(
        still_retained["refs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["oid"] == retained)
    );
    let replay = holds::supervisor_command(&c, &token, "task.retry", &request).await;
    assert_eq!(replay["data"]["disposition"], "confirmed", "{replay}");
    let attempts: Vec<Uuid> = sqlx::query_scalar(
        "SELECT attempt_id FROM retained_local_integration_attempts WHERE operation_id=$1",
    )
    .bind(operation)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(attempts, vec![attempt]);
    if let Some(graph) = graph {
        assert_eq!(graph.writes.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
    owner.stop().await;
}
