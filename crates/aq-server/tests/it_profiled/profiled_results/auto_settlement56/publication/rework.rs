use super::*;

/// Review R1-M2: a Failed report whose agent said `Outcome: blocked` is reworked
/// with the reason `agent_blocked`; any other failure stays `not_accepted`.
#[tokio::test]
async fn a_blocked_agent_is_reworked_as_agent_blocked() {
    use aq_admission::transport::ProcessOutcome;
    for (conclusion, reason) in [
        (
            "Outcome: blocked; Changes: none; Copied: none; Claude exit 0; Result: no access to the repo",
            "agent_blocked",
        ),
        (
            "Outcome: done; Changes: none; Copied: none; Claude exit 1; Result: crashed",
            "not_accepted",
        ),
    ] {
        let env = Box::pin(auto_env_source(
            "not_required",
            axum::http::StatusCode::OK,
            ReportSetup {
                keep_checks: false,
                process_outcome: Some(ProcessOutcome::Failed),
                changed: false,
                conclusion: Some(conclusion),
                ..ReportSetup::default()
            },
        ))
        .await;
        let s = env.settle().await;
        env.assert_not_completed(&s, AutoDisposition::ReworkRequired, reason)
            .await;
    }
}

/// Review I-2: a worker report whose agent claimed changes (or copied back
/// only files Git ignores) while the retained source is unchanged is refused
/// for rework, never completed as `no_change`; a claim of none completes.
#[tokio::test]
async fn claimed_changes_that_did_not_land_are_reworked() {
    for (conclusion, expected) in [
        (
            "Changes: src/lib.rs; Copied: none; Claude exit 0; Result: done",
            Some("claimed_changes_missing"),
        ),
        (
            "Changes: target/debug/aq-server; Claude exit 0; Summary: built",
            Some("claimed_changes_missing"),
        ),
        (
            "Changes: none; Copied: target/x; Claude exit 0; Result: CI passes",
            None,
        ),
    ] {
        let env = Box::pin(auto_env_source(
            "not_required",
            axum::http::StatusCode::OK,
            ReportSetup {
                keep_checks: false,
                changed: false,
                conclusion: Some(conclusion),
                ..ReportSetup::default()
            },
        ))
        .await;
        let s = env.settle().await;
        match expected {
            Some(reason) => {
                env.assert_not_completed(&s, AutoDisposition::ReworkRequired, reason)
                    .await
            }
            None => assert_eq!(
                s.disposition,
                AutoDisposition::Confirmed,
                "{conclusion}: {s:?}"
            ),
        }
    }
}

fn target_moved(observed: &str) -> Value {
    json!({"ok":true,"operation_state":"complete","result":{"outcome":"rejected","reason":"target_moved",
        "observed_target":{"algorithm":"sha1","hex":observed},"observed_at":"2026-11-05T00:00:00Z"}})
}

/// 11ea08ad: main advanced outside AQ while the attempt ran, so the publish was
/// refused with `target_moved`. The successful, retained result is re-applied on the
/// observed head and published, never reworked into a hold that discards it
/// (`replacement_after_unpublished_delivery_needs_new_source`).
#[tokio::test]
async fn moved_target_reapplies_the_retained_result_and_publishes() {
    use aq_server::profiled_execution::settlement::publication;
    let p = publish_env().await;
    let env = &p.env;
    let pool = env.f.db.pool().await;
    let (moved, rebased) = ("d".repeat(40), "e".repeat(40));
    let peer = git_peer(
        pool.clone(),
        p.socket.clone(),
        vec![
            ready_candidate(&"c".repeat(40)),
            target_moved(&moved),
            ready_candidate(&rebased),
            json!({"ok":true,"operation_state":"complete","result":{"outcome":"applied","target":"refs/heads/main",
                "old":{"algorithm":"sha1","hex":moved},"new":{"algorithm":"sha1","hex":rebased},
                "acknowledged_at":"2026-11-05T00:00:01Z"}}),
        ],
    )
    .await;
    let s = publication::deliver_then_settle(&env.f.state, &p.delivery, env.report.report_id)
        .await
        .unwrap()
        .unwrap();
    let sent = peer.await.unwrap();
    assert_eq!(s.disposition, AutoDisposition::Confirmed, "{s:?}");
    assert_eq!(s.evidence["delivery"]["state"], "published", "{s:?}");
    assert_eq!(env.writes.load(Ordering::SeqCst), 1, "one Graph completion");
    // The same retained checkpoint, built again on the observed head under new
    // operations; the refused push is never sent again.
    assert_eq!(sent[2]["operation"], "candidate.create");
    assert_eq!(sent[2]["params"]["base"]["hex"], json!(moved));
    assert_eq!(
        sent[2]["params"]["sources"], sent[0]["params"]["sources"],
        "same retained source"
    );
    assert_ne!(sent[2]["operation_id"], sent[0]["operation_id"]);
    assert_eq!(sent[3]["operation"], "publish");
    assert_eq!(sent[3]["params"]["expected_old"]["hex"], json!(moved));
    assert_eq!(sent[3]["params"]["candidate_id"], sent[2]["operation_id"]);
    assert_ne!(sent[3]["operation_id"], sent[1]["operation_id"]);
    let head = head_of(env).await.expect("source head");
    assert_eq!(
        (head.oid.as_str(), head.previous.as_str()),
        (rebased.as_str(), moved.as_str())
    );
    assert_eq!(head.sequence, 1);
    // Replay is idempotent and does no aq-git I/O.
    std::fs::remove_file(&p.socket).unwrap();
    let again = publication::deliver_then_settle(&env.f.state, &p.delivery, env.report.report_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(again.disposition, AutoDisposition::Confirmed);
    assert_eq!(env.writes.load(Ordering::SeqCst), 1);
}

/// A result that really conflicts with the moved target is still reworked: the
/// re-applied candidate conflicts, and nothing advances the source head.
#[tokio::test]
async fn moved_target_that_conflicts_is_unpublished_rework_and_never_advances_source() {
    Box::pin(moved_target_conflict(false)).await;
}

/// A malformed conflict reply is not proof of a conflict. Keep the successful
/// result held with its original checkpoint, rather than reworking it.
#[tokio::test]
async fn malformed_rebased_conflict_reply_keeps_the_retained_result_held() {
    Box::pin(moved_target_conflict(true)).await;
}

async fn moved_target_conflict(malformed: bool) {
    use aq_server::profiled_execution::settlement::publication;
    let p = publish_env().await;
    let env = &p.env;
    let pool = env.f.db.pool().await;
    let moved = "d".repeat(40);
    let mut conflicted = json!({"ok":true,"result":{"candidate_id":"OP","state":"conflicted","candidate":null,
        "clean_prefix":{"algorithm":"sha1","hex":moved},"retention_handle":"OP","conflict_step":0,
        "conflicting_paths":[{"encoding":"hex","value":"7372632f6c69622e7273"}],
        "conflict_path_count":1,"conflict_paths_truncated":false}});
    if malformed {
        // This was the invalid fixture in the original regression: it claimed
        // one untruncated path but supplied none, so protocol validation refused it.
        conflicted["result"]["conflicting_paths"] = json!([]);
    }
    let peer = git_peer(
        pool.clone(),
        p.socket.clone(),
        vec![
            ready_candidate(&"c".repeat(40)),
            target_moved(&moved),
            conflicted,
        ],
    )
    .await;
    let s = publication::deliver_then_settle(&env.f.state, &p.delivery, env.report.report_id)
        .await
        .unwrap()
        .unwrap();
    let sent = peer.await.unwrap();
    assert_eq!(sent.len(), 3, "no push of a conflicted candidate");
    if malformed {
        env.assert_not_completed(&s, AutoDisposition::Held, "delivery_evidence_missing")
            .await;
        assert!(evidence_rows(env).await.is_empty(), "fence released");
    } else {
        env.assert_not_completed(&s, AutoDisposition::ReworkRequired, "delivery_unpublished")
            .await;
        let rows = evidence_rows(env).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, "unpublished");
        assert_eq!(rows[0].1["result"]["reason"], "conflicted");
        assert_eq!(rows[0].1["expected_old"]["hex"], moved);
        assert_eq!(rows[0].1["candidate_operation_id"], sent[2]["operation_id"]);
    }
    assert!(head_of(env).await.is_none());
    let mut tx = pool.begin().await.unwrap();
    let result = results::load_locked(&env.f.state, &mut tx, env.report.report_id)
        .await
        .unwrap();
    // Neither a conflict nor an invalid reply releases the original checkpoint.
    let retained = aq_server::source_retention::load_confirmed_locked(&mut tx, env.source, &result)
        .await
        .unwrap();
    assert_eq!(retained.manifest.checkpoint.hex, env.checkpoint);
    let task = result.spec.task.task_id;
    tx.rollback().await.unwrap();
    if malformed {
        return;
    }
    // B4 never replaces it from the same immutable export: the conflict would recur.
    let assessed = aq_server::profiled_execution::replacement::assess_task(&env.f.state, task, NOW)
        .await
        .unwrap();
    assert!(
        matches!(
            assessed,
            aq_server::profiled_execution::replacement::Assessment::Blocked(
                "replacement_after_unpublished_delivery_needs_new_source"
            )
        ),
        "{assessed:?}"
    );
    // Replaying final conflict evidence never creates another candidate or push.
    std::fs::remove_file(&p.socket).unwrap();
    let calls = silent_git(&p.socket);
    let again = publication::deliver_then_settle(&env.f.state, &p.delivery, env.report.report_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(again.disposition, AutoDisposition::ReworkRequired);
    assert_eq!(again.reason.as_deref(), Some("delivery_unpublished"));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}
