//! Task d4894acd: approving or removing a Home source branch raises the
//! repository binding generation but changes only `allowed_refs`. A result
//! admitted before such a change still publishes and is still recovered; any
//! other binding change still refuses it.
use super::*;

/// What `project.binding.refs.add` commits for each generation after the
/// case's launch: `steps` generations that only changed `allowed_refs`.
async fn approve_sources(c: &Case, steps: u64) -> DeliveryTarget {
    let from = c.target.git.binding_generation;
    for generation in from + 1..=from + steps {
        sqlx::query("INSERT INTO repository_binding_ref_changes(repository_id,generation,project_id,operation_id,recorded_at_ms) VALUES($1,$2,$3,$4,$5)")
            .bind(c.id.repository_id).bind(generation as i64).bind(c.id.project_id)
            .bind(Uuid::new_v4()).bind(NOW as i64)
            .execute(&c.pool).await.unwrap();
    }
    let mut later = c.target.clone();
    later.git.binding_generation = from + steps;
    later
}

/// A `branch.publish` of the case's result the host is still stepping.
async fn running(c: &Case, request: &Value) -> Uuid {
    let op = Uuid::new_v4();
    sqlx::query("INSERT INTO playbook_host_operations(operation_id,namespace_id,generation,intent_id,command_name,subject_id,subject_revision,request,status,created_at_ms) VALUES($1,$2,1,$3,'branch.publish',$4,0,$5,'running',$6)")
        .bind(op).bind(c.ns).bind(op.to_string()).bind(c.id.task_id.to_string())
        .bind(request).bind(NOW as i64).execute(&c.pool).await.unwrap();
    op
}

/// [`Case::step`] on `pool`: the host steps each publication on its own
/// connections (the case's pool has only two).
async fn step_on(
    c: &Case,
    pool: &sqlx::PgPool,
    operation: Uuid,
    request: &Value,
) -> aq_delivery::commands::Completion {
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL lock_timeout='10s'")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("SELECT 1 FROM execution_attempts WHERE attempt_id=$1 FOR UPDATE")
        .bind(c.id.attempt_id)
        .execute(&mut *tx)
        .await
        .unwrap();
    let step = aq_delivery::commands::run_step(
        pool,
        &mut tx,
        aq_delivery::commands::DeliveryRuntime {
            service: Some(&c.delivery),
            target: Some(&c.target),
        },
        FrozenCommand::new(operation, "branch.publish", request),
        NOW as i64,
    )
    .await
    .unwrap()
    .unwrap();
    tx.commit().await.unwrap();
    step
}

/// The frozen request without the host's diagnostic of an earlier refusal.
fn fresh(c: &Case) -> Value {
    let mut request = c.request();
    request.as_object_mut().unwrap().remove("answer_note");
    request
}

#[tokio::test]
async fn a_result_pinned_before_a_source_approval_publishes_and_reconciles_after_it() {
    let mut c = Box::pin(Case::new()).await;
    let launched = c.target.git.binding_generation;
    // Frozen by the delivery run before three approvals landed.
    let request = fresh(&c);
    c.target = approve_sources(&c, 3).await;
    // The retained identity is immutable: it keeps the launch's generation.
    let again = publication::identity(
        &mut c.pool.acquire().await.unwrap(),
        c.id.project_id,
        c.id.report_id,
        &c.id.revision,
        c.id.repository_id,
    )
    .await
    .unwrap();
    assert_eq!(again, c.id);
    assert_eq!(again.binding_generation, launched);

    c.journal.push_allowed.store(true, Ordering::SeqCst);
    let op = running(&c, &request).await;
    let step = c.step(op, &request).await;
    retainable(&step);
    assert_eq!(step.outcome, "published", "{step:?}");
    assert_eq!(c.pushes(), [(op, None, Some(c.id.head.clone()))]);

    // Reconcile under the current generation binds the original publication.
    c.journal.push_allowed.store(false, Ordering::SeqCst);
    let receipt = c.recover(Uuid::new_v4(), op).await.unwrap();
    assert_eq!(receipt["observation"]["state"], "published", "{receipt}");
    let selected = publication::inspect_operation(&c.pool, &c.delivery, &c.target, &c.id, op)
        .await
        .unwrap();
    assert_eq!(selected["frozen_target"]["binding_generation"], launched);
    assert_eq!(c.pushes().len(), 1, "recovery never pushes");
    assert!(c.env.holds_task().await);
}

#[tokio::test]
async fn a_binding_change_beyond_source_approvals_still_refuses() {
    let mut c = Box::pin(Case::new()).await;
    let request = fresh(&c);
    let original = c.original().await;
    // One approval, then a change that is not one (another remote, credentials,
    // object format or target): no refs-only record for that generation.
    let approved = approve_sources(&c, 1).await;
    let mut moved = approved.clone();
    moved.git.binding_generation += 1;
    c.target = moved;

    // Journal's publish_ref panics: nothing may be pushed.
    let op = running(&c, &request).await;
    let step = c.step(op, &request).await;
    assert_eq!(step.outcome, "refused", "{step:?}");
    assert_eq!(step.output["reason"], "no_branch");
    let mut unpinned = request.clone();
    unpinned
        .as_object_mut()
        .unwrap()
        .remove("publication_target");
    assert!(matches!(
        publication::validate_target(
            &c.pool,
            FrozenCommand::new(op, "branch.publish", &unpinned),
            &c.target
        )
        .await,
        Err(aq_delivery::DeliveryError::InvalidInput(
            "publication identity or repository binding differs"
        ))
    ));
    assert!(matches!(
        c.recover(Uuid::new_v4(), original).await,
        Err(aq_delivery::DeliveryError::InvalidInput(
            "publication identity or repository binding differs"
        ))
    ));
    // Another repository at an approved generation is refused too.
    let mut other = approved.clone();
    other.git.repository_id = Uuid::new_v4();
    assert!(
        !c.id
            .accepts(&mut c.pool.acquire().await.unwrap(), &other)
            .await
            .unwrap()
    );
    // Only the approved generation itself is still the result's target.
    assert!(
        c.id.accepts(&mut c.pool.acquire().await.unwrap(), &approved)
            .await
            .unwrap()
    );
    // The frozen target itself cannot be substituted either.
    let mut db = c.pool.acquire().await.unwrap();
    assert!(
        c.id.matches_target(&mut db, &request, &approved)
            .await
            .unwrap()
    );
    let mut forge = approved.clone();
    forge.github.name = "another".into();
    assert!(
        !c.id
            .matches_target(&mut db, &request, &forge)
            .await
            .unwrap()
    );
    let mut repository = approved.clone();
    repository.git.repository_id = Uuid::new_v4();
    assert!(
        !c.id
            .matches_target(&mut db, &request, &repository)
            .await
            .unwrap()
    );
    drop(db);
    assert!(c.pushes().is_empty());
    assert_eq!(c.journal.reads.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn two_running_publications_of_one_head_settle_on_a_single_push() {
    let mut c = Box::pin(Case::new()).await;
    let request = fresh(&c);
    // Both were stuck running while the approvals refused them.
    let first = running(&c, &request).await;
    let second = running(&c, &request).await;
    c.target = approve_sources(&c, 3).await;
    c.journal.push_allowed.store(true, Ordering::SeqCst);
    let other = c.env.f.db.pool().await;
    let (a, b) = tokio::join!(
        step_on(&c, &c.pool, first, &request),
        step_on(&c, &other, second, &request)
    );
    for step in [&a, &b] {
        retainable(step);
        assert_eq!(step.outcome, "published", "{step:?}");
        assert_eq!(step.output, json!({"head": c.id.head}));
    }
    let pushes = c.pushes();
    assert_eq!(pushes.len(), 1, "one dispatch: {pushes:?}");
    let dispatched = pushes[0].0;
    assert!([first, second].contains(&dispatched));
    let recorded: Uuid = sqlx::query_scalar(
        "SELECT operation_id FROM retained_publication_dispatches WHERE report_id=$1",
    )
    .bind(c.id.report_id)
    .fetch_one(&c.pool)
    .await
    .unwrap();
    assert_eq!(recorded, dispatched);
    // The other publication recovered the dispatch's receipt, without a push.
    let recoveries = c.recoveries().await;
    assert_eq!(recoveries.len(), 1, "{recoveries:?}");
    assert_eq!(
        recoveries[0]["publication"]["operation_id"],
        json!(dispatched)
    );
    assert_eq!(recoveries[0]["observation"]["state"], "published");
    assert!(c.env.holds_task().await);
}
