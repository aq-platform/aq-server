//! The PR's REST base.sha and GraphQL baseRefOid both describe c. The
//! destination branch has since advanced to d with its own 0312 migration.
use super::*;
use crate::policy::{InvalidQueueRemoval, QueueAction};

fn collision(mock: &Mock) {
    mock.scripted_catalog
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let catalog = |file: &str| json!([{"path":format!("crates/aq-server/migrations/{file}.sql")}]);
    mock.reply(200, vec![], catalog("0312_candidate"));
    mock.reply(200, vec![], catalog("0312_landed"));
    mock.reply(200, vec![], json!({"merge_base_commit":{"sha":sha('c')}}));
    mock.reply(200, vec![], catalog("0311_previous"));
}

fn checked_live_tip(mock: &Mock) {
    let bodies = graphql_bodies(mock);
    assert_eq!(bodies.len(), 1, "only the read is allowed");
    let query = bodies[0]["query"].as_str().unwrap();
    assert!(query.contains("baseRef{") && query.contains("target{oid}"));
    let seen = mock.seen();
    let catalogs: Vec<_> = seen
        .iter()
        .filter(|r| r.path.ends_with("/migrations"))
        .map(|r| r.query.clone().unwrap())
        .collect();
    assert_eq!(catalogs, ['a', 'd', 'c'].map(|c| format!("ref={}", sha(c))));
    let compare = format!("/compare/{}...{}", sha('d'), sha('a'));
    assert!(seen.iter().any(|r| r.path.ends_with(&compare)));
    assert!(!seen.iter().any(|r| r.method == "PUT"));
}

#[tokio::test]
async fn direct_merge_normal_enqueue_and_recovery_recheck_the_live_tip_before_dispatch() {
    let removal = InvalidQueueRemoval {
        id: "original".into(),
        created_at_ms: SINCE_MS,
    };
    for (enabled, action) in [
        (false, QueueAction::Normal),
        (true, QueueAction::Normal),
        (true, QueueAction::Enqueue(&removal)),
    ] {
        let git = FakeGit::start(healthy);
        let (delivery, mock) = delivery(&git).await;
        mock.reply(200, vec![], pull(7, json!({})));
        let look = match action {
            QueueAction::Enqueue(_) => recovery_look(
                &sha('a'),
                &[event("original", AFTER, Some("invalid_merge_commit"))],
            ),
            _ => queue_look(enabled, None, None),
        };
        mock.reply(200, vec![], look);
        collision(&mock);
        let queue = QueueWait {
            action,
            since_ms: SINCE_MS,
            ..Default::default()
        };
        let refused = done(merge_with(&delivery, queue, 0).await);
        assert_eq!(refused.outcome, "conflict");
        assert_eq!(refused.diagnostic, Some("migration_order_conflict"));
        assert!(
            refused
                .detail
                .unwrap()
                .contains(&format!("expected 0313 after {}", sha('d')))
        );
        checked_live_tip(&mock);
        assert!(git.operations().is_empty());
    }
}

#[tokio::test]
async fn operator_enqueue_checks_the_same_live_target() {
    let (app, mock) = app().await;
    mock.token("fixture", Utc::now() + Span::hours(1));
    mock.reply(200, vec![], recovery_look(&sha('a'), &[]));
    collision(&mock);
    let error = app
        .enqueue(&target().github, 7, &sha('a'))
        .await
        .unwrap_err();
    assert!(matches!(error, GitHubApiError::Invalid{message} if message.contains("expected 0313")));
    checked_live_tip(&mock);
}

#[tokio::test]
async fn unconfirmed_or_foreign_target_retries_without_using_the_historical_sha() {
    for (path, value) in [
        ("/baseRef", Value::Null),
        ("/baseRef/target", Value::Null),
        ("/baseRef/target/oid", json!("invalid")),
        ("/baseRef/target/oid", json!(sha('0'))),
        ("/baseRef/name", json!("other")),
        ("/baseRef/prefix", json!("refs/tags/")),
        ("/baseRef/repository/nameWithOwner", json!("other/widgets")),
    ] {
        let git = FakeGit::start(healthy);
        let (delivery, mock) = delivery(&git).await;
        mock.reply(200, vec![], pull(7, json!({})));
        let mut look = queue_look(true, None, None);
        *look["data"]["repository"]["pullRequest"]
            .pointer_mut(path)
            .unwrap() = value;
        mock.reply(200, vec![], look);
        assert!(
            matches!(merge(&delivery, false, 0).await, Step::Retry(_)),
            "{path}"
        );
        assert_eq!(paths(&mock).len(), 2, "only PR and queue reads for {path}");
        assert!(git.operations().is_empty());
    }
}

#[tokio::test]
async fn missing_catalog_only_allows_enqueue_when_the_same_revision_is_readable() {
    for status in [200, 404, 403] {
        let git = FakeGit::start(healthy);
        let (delivery, mock) = delivery(&git).await;
        mock.scripted_catalog
            .store(true, std::sync::atomic::Ordering::Relaxed);
        queued(&mock, None, None);
        mock.reply(404, vec![], json!({"message":"Not Found"}));
        mock.reply(status, vec![], json!([]));
        if status == 200 {
            enqueue(&mock);
        }
        let step = merge(&delivery, false, 0).await;
        if status == 403 {
            assert_eq!(done(step).output["reason"], "unreachable");
        } else {
            assert!(matches!(step, Step::Retry(_)), "{status}");
        }
        let calls = graphql_bodies(&mock);
        assert_eq!(calls.len(), if status == 200 { 2 } else { 1 });
        let seen = mock.seen();
        let reads: Vec<_> = seen
            .iter()
            .filter(|r| r.path.contains("/contents"))
            .collect();
        assert_eq!(reads.len(), 2);
        assert!(reads[1].path.ends_with("/contents"));
        assert_eq!(reads[0].query, reads[1].query);
        assert_eq!(reads[0].query, Some(format!("ref={}", sha('a'))));
    }
}
