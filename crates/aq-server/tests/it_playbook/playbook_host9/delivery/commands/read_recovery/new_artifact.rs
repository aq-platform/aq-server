//! A new delivery artifact decides the holds placed under the old one: every
//! held result of the project is announced once more, then waits for its facts.
use super::*;

const HOLDS: &str = include_str!("../../../../fixtures/delivery_reads_the_task.draft.json");

/// (reason, facts_digest) of the hold on `result`.
async fn hold(r: &Recovery, result: Uuid) -> Option<(String, Option<String>)> {
    sqlx::query_as(
        "SELECT reason,facts_digest FROM delivery_decisions WHERE result_id=$1 AND decision='held'",
    )
    .bind(result)
    .fetch_optional(&r.h.pool().await)
    .await
    .unwrap()
}

async fn activate(r: &Recovery, purpose: &str) {
    let mut draft: Value = serde_json::from_str(HOLDS).unwrap();
    draft["purpose"] = json!(purpose);
    install_draft(&r.h, &r.driver, builtin::delivery(false), draft).await;
}

/// Quanta over two decision repeats: how often each result was announced.
async fn announcements(r: &Recovery, results: &[Uuid]) -> Vec<usize> {
    let repeat = aq_role_settings::delivery::DeliveryLimits::default().decision_repeat_ms as i64;
    for _ in 0..2 {
        r.h.later(repeat + 1);
        for _ in 0..8 {
            r.driver.quantum().await.unwrap();
        }
    }
    let announced = r.announced().await;
    results
        .iter()
        .map(|id| {
            let named = |(ready, _): &&(Value, Value)| ready["result_id"] == id.to_string();
            announced.iter().filter(named).count()
        })
        .collect()
}

#[tokio::test]
async fn a_new_delivery_artifact_announces_each_held_result_once() {
    let (h, fake) = harness().await;
    *fake.input.lock().unwrap() = Some("input-1".into());
    let mut results = Vec::new();
    for _ in 0..2 {
        let (task, p) = h.stopped(h.scope.project_id, "success");
        h.seed_publication_result(&identity(task, &p, &oid('a')))
            .await;
        eligible(&h, &p, task).await;
        results.push((task, p));
    }
    let driver = open_driver(&h).await;
    let (task, original) = results[0];
    let ids = results.iter().map(|(_, p)| p.result_id).collect::<Vec<_>>();
    let r = Recovery {
        h,
        fake,
        driver,
        task,
        original,
    };
    activate(&r, "The first policy").await;
    // Each is announced and held; unchanged facts announce neither again.
    assert_eq!(announcements(&r, &ids).await, [1, 1]);
    for id in &ids {
        let (_, digest) = hold(&r, *id).await.expect("held");
        assert!(digest.is_some_and(|digest| !digest.is_empty()));
    }
    // One of them is a hold the server placed: it has no digest. (An owner
    // draft hold is asked of the forge without one; this kind is not.)
    sqlx::query(
        "UPDATE delivery_decisions SET reason='actorless_lineage',facts_digest=NULL WHERE result_id=$1",
    )
    .bind(ids[1])
    .execute(&r.h.pool().await)
    .await
    .unwrap();
    assert_eq!(announcements(&r, &ids).await, [1, 1]);

    activate(&r, "The second policy").await;
    assert_eq!(announcements(&r, &ids).await, [2, 2]);
    r.driver.stop().await.unwrap();
}

/// The attempt still holds the task, stopped, with this result as its head.
async fn eligible(h: &D, p: &Pending, task: Uuid) {
    dispatch::eligible(h, p).await;
    let mut tx = h.pool().await.begin().await.unwrap();
    sqlx::raw_sql(
        "SET LOCAL session_replication_role=replica;
         UPDATE execution_attempts SET holds_task=TRUE WHERE NOT holds_task",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query("UPDATE profiled_launches SET execution_spec=jsonb_set(execution_spec,'{task}',jsonb_build_object('task_id',$2::uuid,'workspace_id',$3::uuid)) WHERE attempt_id=$1")
        .bind(p.attempt_id)
        .bind(task)
        .bind(h.scope.workspace_id)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}
