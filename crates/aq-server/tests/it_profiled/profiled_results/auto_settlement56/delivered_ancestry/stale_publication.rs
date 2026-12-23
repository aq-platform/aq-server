//! Task 95309e37: a result published at its exact head stayed `result_ready`
//! because its publication fence still named a marker that could never carry
//! a push: a queued publication request no dispatch consumed (no publication
//! operation has its ID) and a duplicate publication of the same head. The
//! fence resolves such a marker with an audit record and delivery goes on;
//! nothing is dispatched, published or launched again. A marker of work that
//! is still going on keeps the fence, and `playbook.driver.recover` names a
//! published result such a marker still stalls.
use super::*;
use aq_delivery::retained_publication::stale;
use aq_server::{
    playbooks::{
        driver::Driver,
        service::{Namespace, Service},
    },
    protected_storage::{KeyFile, Keyring, ProtectionConfig},
};
use std::os::unix::fs::PermissionsExt;

/// The result's delivery effects: its publication operations, dispatches,
/// re-dispatches, and the task's attempts.
async fn effects(held: &Held) -> [i64; 4] {
    let pool = held.env.f.db.pool().await;
    let report = held.env.report.report_id;
    let task = held.env.f.selection.lineage.task_id;
    let mut counts = [0; 4];
    for (i, sql) in [
        "SELECT count(*) FROM playbook_host_operations WHERE command_name='branch.publish'
         AND request#>>'{result_ready,result_id}'=$1::text",
        "SELECT count(*) FROM retained_publication_dispatches WHERE report_id=$1",
        "SELECT count(*) FROM retained_publication_redispatches WHERE report_id=$1",
    ]
    .into_iter()
    .enumerate()
    {
        counts[i] = sqlx::query_scalar(sql)
            .bind(report)
            .fetch_one(&pool)
            .await
            .unwrap();
    }
    counts[3] = sqlx::query_scalar("SELECT count(*) FROM execution_attempts WHERE task_id=$1")
        .bind(task)
        .fetch_one(&pool)
        .await
        .unwrap();
    counts
}

/// The audit records of `held`'s resolved markers: marker, reason and the
/// publication that superseded it, by marker.
async fn resolved(held: &Held) -> Vec<(Uuid, String, Uuid)> {
    sqlx::query_as(
        "SELECT marker_id,reason,published_operation_id FROM retained_publication_stale_markers
         WHERE report_id=$1 ORDER BY marker_id",
    )
    .bind(held.env.report.report_id)
    .fetch_all(&held.env.f.db.pool().await)
    .await
    .unwrap()
}

async fn publish(held: &Held, operation: Uuid) {
    sqlx::query("UPDATE playbook_host_operations SET status='published',output=$2,completed_at_ms=$3 WHERE operation_id=$1")
        .bind(operation).bind(json!({"head":held.head})).bind(NOW as i64)
        .execute(&held.env.f.db.pool().await).await.unwrap();
}

#[tokio::test]
async fn a_dangling_marker_of_a_published_result_is_resolved_and_delivery_settles() {
    let held = Box::pin(granted()).await;
    held.history(intact());
    let env = &held.env;
    let pool = env.f.db.pool().await;
    let (id, _, request) = queue_first(&held).await;
    assert_eq!(id.head, held.head);
    // A publication genuinely running for a result not yet published keeps
    // the fence, and nothing is resolved.
    let (first, _) = enqueue_host_operation(&held, &id, "branch.publish").await;
    held.refused(
        held.receipt(Uuid::new_v4(), 0),
        observed::PUBLICATION_IN_FLIGHT,
    )
    .await;
    assert!(resolved(&held).await.is_empty());

    // A duplicate of the same head, then the first lands at the exact head
    // without consuming the queued request: no operation has the request's
    // ID, and the duplicate can never push anything else.
    let (duplicate, _) = enqueue_host_operation(&held, &id, "branch.publish").await;
    publish(&held, first).await;
    let before = effects(&held).await;
    assert_eq!(
        before[..3],
        [2, 0, 0],
        "two publications, nothing dispatched"
    );

    let (status, answer) = held.observe(held.receipt(Uuid::new_v4(), 0)).await;
    assert_eq!(status, axum::http::StatusCode::OK, "{answer}");
    assert_eq!(answer["verdict"], "delivered", "{answer}");
    assert_eq!(answer["settlement"]["settled"], "completed", "{answer}");
    assert_eq!(held.decision().await.as_deref(), Some("completed"));
    assert!(!env.holds_task().await, "the claim is released");

    // Each marker is resolved once, with its audit record.
    let mut expected = vec![
        (request, stale::NO_PUBLICATION.to_owned(), first),
        (duplicate, stale::SUPERSEDED.to_owned(), first),
    ];
    expected.sort();
    assert_eq!(resolved(&held).await, expected);
    let evidence: Value = sqlx::query_scalar(
        "SELECT evidence FROM retained_publication_stale_markers WHERE marker_id=$1",
    )
    .bind(request)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        evidence["marker"]["kind"], "publication_request",
        "{evidence}"
    );
    assert_eq!(evidence["head"], held.head);
    // No publication, dispatch or attempt was created, and the existing
    // records are as they were.
    assert_eq!(effects(&held).await, before);
    let statuses: Vec<String> = sqlx::query_scalar(
        "SELECT status FROM playbook_host_operations WHERE operation_id IN ($1,$2) ORDER BY operation_id=$1 DESC",
    )
    .bind(first)
    .bind(duplicate)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(statuses, ["published", "running"]);
    let requests: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM retained_publication_redispatch_requests WHERE operation_id=$1",
    )
    .bind(request)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(requests, 1, "the request is kept");
}

async fn driver(held: &Held) -> Driver {
    let env = &held.env;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stale-key");
    std::fs::write(&path, [7_u8; 32]).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let keys = Keyring::load(&ProtectionConfig {
        active_key_id: "test".into(),
        keys: vec![KeyFile {
            id: "test".into(),
            file: path,
        }],
    })
    .unwrap();
    let namespace = Namespace {
        namespace_id: Uuid::new_v4(),
        generation: 1,
        name: format!("stale-publication-{}", Uuid::new_v4()),
        workspace_id: env.f.selection.lineage.workspace_id,
        project_id: env.f.selection.lineage.project_id,
        owner_user_id: env.f.actor,
    };
    let service = Service::new(&env.f.state, namespace, Arc::new(keys))
        .await
        .unwrap();
    service.initialize(env.f.actor).await.unwrap();
    let mut url = reqwest::Url::parse(&std::env::var("DATABASE_URL").unwrap()).unwrap();
    url.set_path(env.f.db.options().get_database().unwrap());
    Driver::start(
        service,
        Default::default(),
        super::super::super::review_engine_factory(url.to_string()),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn recovery_resolves_stale_markers_and_names_a_published_result_still_stalled() {
    let held = Box::pin(granted()).await;
    held.history(intact());
    let env = &held.env;
    let pool = env.f.db.pool().await;
    let (id, _, request) = queue_first(&held).await;
    let (first, _) = enqueue_host_operation(&held, &id, "branch.publish").await;
    publish(&held, first).await;
    // A pull request operation is not a publication: it keeps the fence.
    let (open, _) = enqueue_host_operation(&held, &id, "pull_request.open").await;
    let now = (env.f.state.clock)().timestamp_millis();
    sqlx::query("UPDATE playbook_host_operations SET created_at_ms=$2 WHERE operation_id=$1")
        .bind(open)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
    let before = effects(&held).await;
    let driver = driver(&held).await;

    // Another project's supervisor recovers nothing of this result.
    let other = driver.recover_report(Some(Uuid::new_v4())).await.unwrap();
    assert_eq!(other["delivery"]["checked"], 0, "{other}");
    assert_eq!(other["engine"], "not_run", "{other}");
    assert!(resolved(&held).await.is_empty());

    // The queued request is resolved; the pull request operation a delivery
    // pass looked at just now is going on, so nothing is unresolved.
    let report = driver.recover_report(None).await.unwrap();
    assert_eq!(report["delivery"]["checked"], 1, "{report}");
    assert_eq!(report["reconciled"], 1, "{report}");
    let resolved_now = &report["delivery"]["resolved"][0];
    assert_eq!(resolved_now["marker_id"], json!(request), "{report}");
    assert_eq!(resolved_now["reason"], stale::NO_PUBLICATION, "{report}");
    assert_eq!(report["unresolved_count"], 0, "{report}");
    held.refused(
        held.receipt(Uuid::new_v4(), 0),
        observed::PUBLICATION_IN_FLIGHT,
    )
    .await;

    // No delivery pass looked at it since: recovery cannot fix it and names
    // the task, the result and the marker, for the owner and for the
    // result's own project supervisor.
    sqlx::query("UPDATE playbook_host_operations SET created_at_ms=$2 WHERE operation_id=$1")
        .bind(open)
        .bind(now - stale::UNOBSERVED_MS)
        .execute(&pool)
        .await
        .unwrap();
    for project in [None, Some(id.project_id)] {
        let report = driver.recover_report(project).await.unwrap();
        assert_eq!(report["reconciled"], 0, "{report}");
        assert_eq!(report["unresolved_count"], 1, "{report}");
        let stalled = report["unresolved"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["kind"] == "delivery_publication_fence")
            .unwrap_or_else(|| panic!("{report}"));
        assert_eq!(stalled["task"], json!(id.task_id), "{report}");
        assert_eq!(stalled["result"], json!(id.report_id), "{report}");
        assert_eq!(stalled["marker"], json!(open), "{report}");
        assert_eq!(stalled["command"], "pull_request.open", "{report}");
        assert_eq!(stalled["project"], json!(id.project_id.to_string()));
    }
    // Recovery changed no publication, dispatch, attempt or claim.
    assert_eq!(effects(&held).await, before);
    assert!(env.holds_task().await);
    assert_eq!(held.decision().await, None);
    driver.stop().await.unwrap();
}
