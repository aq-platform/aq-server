//! Task 384d1ac2: `result.publication.re_lease` for a result held on
//! `publish_conflict` whose recorded lease names a head the forge branch left
//! (task 27ccd63b: lease 44056beb, forge 727a9dc7, retained head 18f8fa48).
//!
//! Real here: the delivery database, the retained identity, the fence and
//! the delivery sweep that rechecks a `publish_conflict` hold. Synthetic:
//! central aq-git's `contains` answer and the forge ([`super::Fake`]).
use super::*;
use aq_delivery::{
    DeliveryError,
    commands::published_head,
    retained_publication::{self as publication, Identity, re_lease},
};

/// A stopped success held on `publish_conflict`, retained at head `a`, its
/// recorded lease `1` (a head the forge branch has left: it is at `b`).
async fn held(h: &D) -> (Identity, String) {
    let (attempt, task, result, branch) = seed_recoverable_hold(h, "publish_conflict").await;
    let pool = h.pool().await;
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE profiled_launches SET execution_spec=jsonb_set(execution_spec,'{source,repository_id}',to_jsonb($2::text)) WHERE attempt_id=$1")
        .bind(attempt).bind(Uuid::from_u128(1).to_string()).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO profiled_result_reports(report_id,attempt_id,node_id,operation_id,report_bytes,report_digest,receipt_bytes,outcome_artifact_id)
                 SELECT $1,$2,node_id,$3,$4,encode(sha256($4),'hex'),$4,$3 FROM execution_attempts WHERE attempt_id=$2")
        .bind(result).bind(attempt).bind(Uuid::new_v4()).bind(br#"{"outcome":"success"}"#.as_slice())
        .execute(&mut *tx).await.unwrap();
    // The stale lease: the last publication of the task put `1` on the forge.
    let op = Uuid::new_v4();
    sqlx::query("INSERT INTO playbook_host_operations(operation_id,namespace_id,generation,intent_id,command_name,subject_id,subject_revision,request,status,output,created_at_ms,completed_at_ms)
                 VALUES($1,$2,1,$3,'branch.publish',$4,3,'{}','published',$5,$6,$6)")
        .bind(op).bind(h.service.namespace.namespace_id).bind(op.to_string())
        .bind(task.to_string()).bind(json!({"head":oid('1')})).bind(h.clock())
        .execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let revision: String =
        sqlx::query_scalar("SELECT report_digest FROM profiled_result_reports WHERE report_id=$1")
            .bind(result)
            .fetch_one(&pool)
            .await
            .unwrap();
    let mut conn = pool.acquire().await.unwrap();
    let project = h.scope.project_id;
    let id = publication::identity(&mut conn, project, result, &revision, Uuid::from_u128(1))
        .await
        .unwrap();
    assert_eq!((id.task_id, id.head.as_str()), (task, oid('a').as_str()));
    (id, branch)
}

fn commands(fake: &Arc<Fake>) -> Delivery {
    Delivery::new(fake.clone(), fake.clone())
}

async fn leases(h: &D) -> (i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM retained_publication_leases),
                (SELECT count(*) FROM retained_publication_lease_receipts)",
    )
    .fetch_one(&h.pool().await)
    .await
    .unwrap()
}

/// Criterion 1: the forge head is re-observed, its ancestry verified in
/// central aq-git, a new lease recorded and the exact result published as a
/// fast-forward (never a replace); the hold then rejoins delivery.
#[tokio::test]
async fn a_descendant_result_is_re_leased_onto_the_forge_head_and_fast_forwarded() {
    let (h, fake) = harness().await;
    let (id, branch) = held(&h).await;
    let pool = h.pool().await;
    *fake.descends.lock().unwrap() = Some(true);
    let (delivery, target) = (commands(&fake), default_target());
    let (operation, actor) = (Uuid::new_v4(), h.f.actor);
    assert_eq!(
        published_head(&pool, id.task_id).await.unwrap(),
        Some(oid('1'))
    );

    let receipt = re_lease::re_lease(&pool, &delivery, &target, &id, operation, actor)
        .await
        .unwrap();
    assert_eq!(receipt["state"], "published");
    assert_eq!(receipt["lease"], oid('b'));
    assert_eq!(receipt["previous_lease"], oid('1'));
    assert_eq!(receipt["published_head"], oid('a'));
    assert_eq!(receipt["update"], "fast_forward");
    assert_eq!(
        *fake.log.lock().unwrap(),
        [
            format!("observe {branch}"),
            format!("contains {} {}", oid('b'), oid('a')),
            format!("fast-forward {branch} lease {}", oid('b')),
        ]
    );
    assert_eq!(leases(&h).await, (1, 1));
    // The new lease is the task's publication lease from now on.
    assert_eq!(
        published_head(&pool, id.task_id).await.unwrap(),
        Some(oid('a'))
    );
    let mut conn = pool.acquire().await.unwrap();
    assert!(
        publication::exact_published(&mut conn, id.report_id, &id.head)
            .await
            .unwrap()
    );
    drop(conn);

    // The same operation replays its receipt: nothing is observed or pushed again.
    fake.log.lock().unwrap().clear();
    let replay = re_lease::re_lease(&pool, &delivery, &target, &id, operation, actor)
        .await
        .unwrap();
    assert_eq!(replay, receipt);
    assert!(fake.log.lock().unwrap().is_empty());
    let other = re_lease::re_lease(&pool, &delivery, &target, &id, operation, Uuid::new_v4());
    assert!(matches!(
        other.await,
        Err(DeliveryError::IdempotencyConflict)
    ));
    // A new operation finds the exact result published.
    let again = re_lease::re_lease(&pool, &delivery, &target, &id, Uuid::new_v4(), actor);
    assert!(matches!(again.await, Err(DeliveryError::InvalidInput(_))));

    // Delivery's recheck of the held result reads the receipt and resumes it.
    fake.log.lock().unwrap().clear();
    h.later(120_000);
    assert_eq!(h.asked().await, 1);
    assert_eq!(
        h.events().await,
        [json!({"task_id":id.task_id,"attempt_id":id.attempt_id,
            "project_id":h.scope.project_id,"result_id":id.report_id,"version":3})]
    );
    assert!(
        fake.log
            .lock()
            .unwrap()
            .iter()
            .all(|call| !call.starts_with("fast-forward") && !call.starts_with("publish")),
        "the recheck pushes nothing"
    );
}

/// Criterion 2: a retained head that does not descend from the forge head,
/// or whose forge head central aq-git does not have, is refused with a typed
/// reason naming both commits; nothing is recorded or pushed.
#[tokio::test]
async fn a_result_that_does_not_descend_from_the_forge_head_is_refused_naming_both_commits() {
    let (h, fake) = harness().await;
    let (id, branch) = held(&h).await;
    let pool = h.pool().await;
    let (delivery, target) = (commands(&fake), default_target());
    for descends in [Some(false), None] {
        *fake.descends.lock().unwrap() = descends;
        fake.log.lock().unwrap().clear();
        let refused =
            re_lease::re_lease(&pool, &delivery, &target, &id, Uuid::new_v4(), h.f.actor).await;
        let Err(DeliveryError::LeaseRefused {
            reason,
            forge_head,
            result_head,
        }) = refused
        else {
            panic!("{descends:?}: {refused:?}");
        };
        assert_eq!(reason, re_lease::NOT_DESCENDANT);
        assert_eq!(forge_head, Some(oid('b')));
        assert_eq!(result_head, oid('a'));
        let refusal = DeliveryError::LeaseRefused {
            reason,
            forge_head,
            result_head,
        }
        .to_string();
        assert!(refusal.contains(&oid('b')) && refusal.contains(&oid('a')));
        assert_eq!(
            *fake.log.lock().unwrap(),
            [
                format!("observe {branch}"),
                format!("contains {} {}", oid('b'), oid('a')),
            ],
            "no push"
        );
    }
    assert_eq!(leases(&h).await, (0, 0));
    assert_eq!(
        published_head(&pool, id.task_id).await.unwrap(),
        Some(oid('1'))
    );
    let decision: String =
        sqlx::query_scalar("SELECT reason FROM delivery_decisions WHERE result_id=$1")
            .bind(id.report_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(decision, "publish_conflict", "the hold is kept");
}
