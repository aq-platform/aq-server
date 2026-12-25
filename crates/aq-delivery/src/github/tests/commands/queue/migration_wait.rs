//! Only candidate migrations sharing the same sequence need to wait.
use super::*;

fn catalog(names: &[&str]) -> Value {
    Value::Array(
        names
            .iter()
            .map(|name| json!({"path":format!("crates/aq-server/migrations/{name}.sql")}))
            .collect(),
    )
}

fn candidate(mock: &Mock) {
    queued(mock, None, None);
    mock.reply(200, vec![], catalog(&["0001_base", "0002_candidate"]));
    mock.reply(200, vec![], catalog(&["0001_base"]));
    mock.reply(200, vec![], json!({"merge_base_commit":{"sha":sha('d')}}));
}

fn earlier(mock: &Mock, names: &[&str], more: bool) {
    mock.reply(
        200,
        vec![],
        json!({"data":{"repository":{"ref":{"target":{"oid":sha('d')}},"mergeQueue":{"entries":{
            "nodes":[{"pullRequest":{"headRefOid":sha('b')}}],
            "pageInfo":{"hasNextPage":more,"endCursor":"cursor"}
        }}}}}),
    );
    mock.reply(200, vec![], catalog(names));
}

#[tokio::test]
async fn waits_before_dispatch_then_can_enqueue_when_the_other_pr_leaves() {
    let git = FakeGit::start(healthy);
    let (delivery, mock) = delivery(&git).await;
    mock.scripted_catalog
        .store(true, std::sync::atomic::Ordering::Relaxed);
    candidate(&mock);
    earlier(&mock, &["0001_base"], true);
    earlier(&mock, &["0001_base", "0002_other"], false);
    let waiting = merge(&delivery, false, 0).await;
    assert!(matches!(waiting, Step::Retry(ref reason) if reason.contains("queue state")));
    let reads = graphql_bodies(&mock);
    assert_eq!(reads.len(), 3);
    assert_eq!(reads[2]["variables"]["after"], "cursor");
    assert!(
        !reads
            .iter()
            .any(|v| v["query"].as_str().unwrap().contains("enqueuePullRequest"))
    );

    candidate(&mock);
    earlier(&mock, &["0001_base"], false);
    enqueue(&mock);
    assert!(matches!(merge(&delivery, false, 0).await, Step::Retry(_)));
    let calls = graphql_bodies(&mock);
    assert_eq!(calls.last().unwrap()["variables"]["head"], sha('a'));
}

#[tokio::test]
async fn rechecks_order_when_the_prior_pr_has_just_merged_and_the_queue_is_empty() {
    let git = FakeGit::start(healthy);
    let (delivery, mock) = delivery(&git).await;
    mock.scripted_catalog
        .store(true, std::sync::atomic::Ordering::Relaxed);
    candidate(&mock);
    mock.reply(
        200,
        vec![],
        json!({"data":{"repository":{
            "ref":{"target":{"oid":sha('e')}},
            "mergeQueue":{"entries":{"nodes":[],"pageInfo":{"hasNextPage":false,"endCursor":null}}}
        }}}),
    );
    assert!(matches!(merge(&delivery, false, 0).await, Step::Retry(_)));
    let reads = graphql_bodies(&mock);
    assert_eq!(reads.len(), 2);
    assert_eq!(reads[1]["variables"]["target"], "refs/heads/main");
    assert!(
        !reads[1]["query"]
            .as_str()
            .unwrap()
            .contains("enqueuePullRequest")
    );
}
