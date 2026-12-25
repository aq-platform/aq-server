//! An unchanged return inherits the exact task ref proven by the previous report.
use super::*;
use aq_delivery::{commands::SocketGit, git_grant::recover_unchanged};

fn at_base(f: &Fixture, served: &TaskRef, report: &mut ResultReport) -> Pushed {
    report.conclusion = aq_admission::Label::new(
        "Outcome: done; Changes: none; Copied: none; Result: checks passed",
    )
    .unwrap();
    let head = f.profiled.source.base.hex.clone();
    *served.at.lock().unwrap() = Some(head.clone());
    Pushed::At(PushedRef {
        reference: served.task_ref.clone(),
        head,
    })
}

async fn returned() -> (Fixture, TaskRef, ResultReport, Pushed, Uuid) {
    let (mut first, _, mut before) = Box::pin(prepare(true, true)).await;
    let original = task_ref(&mut first, &mut before).await;
    let pushed = at_base(&first, &original, &mut before);
    results::record_pushed(
        &first.state,
        &context(&first).await,
        &before,
        &headers(&pushed),
    )
    .await
    .unwrap();
    let prior = before.binding.attempt_id;
    let pool = first.db.pool().await;
    // Seed only the playbook decision and its released claim. Both reports and
    // the first publication use the normal result and central Git paths.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,update_from_main,decided_at_ms)
        VALUES($1,$2,'returned','checks_failed',false,1)")
        .bind(before.report_id).bind(first.selection.lineage.task_id).execute(&mut *tx).await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE execution_attempts SET holds_task=false WHERE attempt_id=$1")
        .bind(prior)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let mut next = Box::pin(crate::common::profiled::fixture_on(
        first.db.clone(),
        Some((first.actor, first.selection.lineage.clone())),
    ))
    .await;
    next.profiled.source = first.profiled.source.clone();
    let offer = &mut next.profiled.offer;
    offer.binding.assignment_generation = 2;
    offer.manifest.bindings.assignment_generation = 2;
    for session in [
        &mut offer.binding.session,
        &mut offer.manifest.bindings.session,
    ] {
        let aq_session_protocol::SessionIdentity::Remote {
            assignment_generation,
            ..
        } = session
        else {
            unreachable!()
        };
        *assignment_generation = 2;
    }
    let (mut f, _, mut report) = Box::pin(super::super::prepare_on(
        next, true, true, None, false, None, true,
    ))
    .await;
    let served = task_ref(&mut f, &mut report).await;
    sqlx::query("UPDATE delivery_git_grants SET lease=base WHERE attempt_id=$1")
        .bind(report.binding.attempt_id)
        .execute(&pool)
        .await
        .unwrap();
    let pushed = at_base(&f, &served, &mut report);
    (f, served, report, pushed, prior)
}

#[tokio::test]
async fn unchanged_return_confirms_the_previously_pushed_base() {
    let (f, served, report, pushed, _) = Box::pin(returned()).await;
    results::record_pushed(&f.state, &context(&f).await, &report, &headers(&pushed))
        .await
        .unwrap();
    let bound = aq_delivery::git_grant::pushed_of(&f.db.pool().await, report.report_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(bound.head, f.profiled.source.base.hex);
    assert_eq!(bound.reference, served.task_ref);
    assert_eq!(*served.calls.lock().unwrap(), 1);
}

#[tokio::test]
async fn missing_base_after_a_return_requires_the_same_head_and_return_before_redispatch() {
    let (f, served, report, _, prior) = Box::pin(returned()).await;
    results::record(&f.state, &context(&f).await, &report)
        .await
        .unwrap();
    let pool = f.db.pool().await;
    let git = SocketGit::new(served.dir().join("git.sock"));
    for invalid in [
        "DELETE FROM delivery_decisions WHERE result_id=(SELECT report_id FROM profiled_result_heads WHERE attempt_id=$1)",
        "UPDATE delivery_pushed_results SET head=repeat('6',40) WHERE attempt_id=$1",
        "UPDATE delivery_pushed_results SET source_receipt_id=gen_random_uuid() WHERE attempt_id=$1",
        "DELETE FROM profiled_result_heads WHERE attempt_id=$1",
        "UPDATE delivery_git_grants SET repository_id=gen_random_uuid() WHERE attempt_id=$1",
        "UPDATE delivery_git_grants SET update_from_main=true WHERE attempt_id=$1",
        "UPDATE delivery_git_grants SET update_from_main=true WHERE attempt_id<>$1",
        "UPDATE delivery_git_grants SET lease=repeat('6',40) WHERE attempt_id<>$1",
    ] {
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SET LOCAL session_replication_role=replica")
            .execute(&mut *tx)
            .await
            .unwrap();
        assert_eq!(
            sqlx::query(invalid)
                .bind(prior)
                .execute(&mut *tx)
                .await
                .unwrap()
                .rows_affected(),
            1
        );
        assert!(
            !recover_unchanged(&mut tx, &git, &report).await.unwrap(),
            "{invalid}"
        );
        tx.rollback().await.unwrap();
    }
    assert_eq!(*served.calls.lock().unwrap(), 0);
    let mut tx = pool.begin().await.unwrap();
    assert!(recover_unchanged(&mut tx, &git, &report).await.unwrap());
    assert!(!recover_unchanged(&mut tx, &git, &report).await.unwrap());
    tx.commit().await.unwrap();

    // A completed assessment is read-only. Explicit recovery still requires
    // work.read evidence of the missing head and an authorized actor.
    let ns = Uuid::new_v4();
    sqlx::query("INSERT INTO playbook_namespaces(namespace_id,generation,name,workspace_id,project_id,owner_user_id,catalog_digest,source_digest)
        VALUES($1,1,'earlier-judgment',$1,$2,$3,repeat('a',64),repeat('b',64))")
        .bind(ns).bind(f.selection.lineage.project_id).bind(f.actor).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO playbook_host_operations(operation_id,namespace_id,generation,intent_id,command_name,subject_id,subject_revision,request,status,output,created_at_ms,completed_at_ms)
        VALUES($1,$1,1,'assess','judgment.assess',$2,1,'{}','assessed','{}',1,1)")
        .bind(ns).bind(f.selection.lineage.task_id.to_string()).execute(&pool).await.unwrap();
    check_missing_head_redispatch(&f, &report, None).await;
}
