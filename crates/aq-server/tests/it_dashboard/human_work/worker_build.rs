use super::*;
use common::supervisor::{supervised, supervisor_token};

#[tokio::test]
async fn project_supervisor_reads_immutable_attempt_build_and_foreign_project_is_refused() {
    let mut f = common::profiled::fixture().await;
    let pool = f.db.pool().await;
    let version = "0.5.1+abcdef012345";
    sqlx::query("UPDATE nodes SET worker_version=$2 WHERE id=$1")
        .bind(f.node.node_id)
        .bind(version)
        .execute(&pool)
        .await
        .unwrap();
    // Supervisor authorization reads the sealed lifecycle project binding.
    // Use a typed launch rather than the scope-free authority-only fixture.
    let object = aq_admission::ObjectId {
        format: aq_admission::ObjectFormat::Sha1,
        hex: f.profiled.source.base.hex.clone(),
    };
    let admission = aq_admission::SourceAdmission {
        schema_version: 1,
        project_id: f.selection.lineage.project_id,
        project_revision: 1,
        repository_id: f.profiled.source.repository_id,
        repository_binding_generation: 1,
        policy: common::profiled::artifact("synthetic-source-policy", b"immutable-base-policy"),
        selection: aq_admission::SourceSelection::Immutable {
            object: object.clone(),
        },
        resolved_object: object,
        observed_at_ms: common::profiled::NOW,
        expires_at_ms: common::profiled::NOW + 30000,
    };
    let source = f.profiled.offer.manifest.bindings.source.clone();
    let spec = common::source_exports::typed_spec(&mut f, &admission, &source);
    let attempt = common::profiled::insert_typed(&f, &spec).await;
    let hot = aq_server::execution::authority::hot::HotState::from_compat(&f.profiled).unwrap();
    sqlx::query("INSERT INTO profiled_authority_hot(attempt_id,state,record_revision,authority_revision,grant_revision) VALUES($1,$2,1,1,0)")
        .bind(attempt).bind(json!(hot)).execute(&pool).await.unwrap();
    let x = setup_graph(f).await;
    let project = x.f.selection.lineage.project_id;
    let held = x.held();
    let record = task(held, x.w(), "Held", "active");
    x.put_context(held, alone(&record));
    x.graph.nodes.lock().unwrap().insert(held, record);
    let expected = json!({"worker_version":version,"worker_commit":"abcdef012345"});
    let work = x.work(held).await;
    assert_eq!(work["execution"]["worker_build"], expected);
    assert_eq!(work["execution"]["node_id"], json!(x.f.node.node_id));
    let history = x.get(&format!("/tasks/{held}/history")).await;
    assert_eq!(history["attempts"][0]["worker_build"], expected);

    // A heartbeat/upgrade cannot rewrite the evidence of an earlier attempt.
    sqlx::query("UPDATE nodes SET worker_version='0.6.0+012345abcdef' WHERE id=$1")
        .bind(x.f.node.node_id)
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        sqlx::query("UPDATE execution_attempts SET worker_build=NULL WHERE attempt_id=$1")
            .bind(attempt)
            .execute(&pool)
            .await
            .is_err()
    );
    assert_eq!(x.work(held).await["execution"]["worker_build"], expected);

    let other = Uuid::new_v4();
    sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation) VALUES($1,1,$2,1,'{}')")
        .bind(other).bind(json!({"name":"Other","enabled":true}))
        .execute(&pool).await.unwrap();
    let own = supervisor_token(&x.f.state, &pool, Some(project)).await;
    let foreign = supervisor_token(&x.f.state, &pool, Some(other)).await;
    let global = supervisor_token(&x.f.state, &pool, None).await;
    #[cfg(not(feature = "supervisor_full_access"))]
    let machine = aq_server::build_worker_router(x.f.state.clone());
    #[cfg(feature = "supervisor_full_access")]
    let machine = aq_server::build_worker_router_with_owner_app(
        x.f.state.clone(),
        aq_server::build_admin_router(x.f.state.clone()),
    );
    for token in [&own, &global] {
        let (status, view) = supervised(
            &machine,
            token,
            "attempt.show",
            json!({"attempt_id":attempt}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{view}");
        assert_eq!(view["node_id"], json!(x.f.node.node_id), "{view}");
        assert_eq!(view["worker_build"], expected, "{view}");
        assert_eq!(view["worker_build"].as_object().unwrap().len(), 2);
    }
    let (status, view) = supervised(
        &machine,
        &own,
        "task.work",
        json!({"project_id":project,"task_id":held}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(
        view["data"]["execution"]["worker_build"], expected,
        "{view}"
    );
    for (name, params) in [
        ("attempt.show", json!({"attempt_id":attempt})),
        ("task.work", json!({"project_id":project,"task_id":held})),
    ] {
        let (status, body) = supervised(&machine, &foreign, name, params).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{name}: {body}");
        assert!(!body.to_string().contains(version), "{body}");
        assert!(!body.to_string().contains(&attempt.to_string()), "{body}");
    }
}

#[tokio::test]
async fn unversioned_worker_captures_version_without_inventing_a_commit() {
    let x = setup().await;
    let held = x.held();
    x.put_context(held, alone(&task(held, x.w(), "Held", "active")));
    assert_eq!(
        x.work(held).await["execution"]["worker_build"],
        json!({"worker_version":"0.1.0","worker_commit":null})
    );
}

#[tokio::test]
async fn migration_keeps_historical_build_unknown_and_captures_new_attempts() {
    use aq_server::test_support::{TestDb, migrate_profile, migration};
    let db = TestDb::create().await;
    let pool = db.pool().await;
    let capture_format = migration("attempt_worker_build");
    migrate_profile(&pool, capture_format - 1).await.unwrap();
    let node = Uuid::new_v4();
    sqlx::query("INSERT INTO nodes(id,name,credential_hash,worker_version,protocol_version,enrolled_at) VALUES($1,'build-fixture',$1::text,'0.5.1+abcdef012345',2,now())")
        .bind(node).execute(&pool).await.unwrap();
    let insert = || {
        sqlx::query_scalar::<_, Uuid>("INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,holds_task,state) VALUES(gen_random_uuid(),gen_random_uuid(),$1,gen_random_uuid(),gen_random_uuid(),false,'{}') RETURNING attempt_id")
            .bind(node).fetch_one(&pool)
    };
    let old = insert().await.unwrap();
    migrate_profile(&pool, capture_format).await.unwrap();
    let new = insert().await.unwrap();
    let build = |attempt| {
        sqlx::query_scalar::<_, Option<Value>>(
            "SELECT worker_build FROM execution_attempts WHERE attempt_id=$1",
        )
        .bind(attempt)
        .fetch_one(&pool)
    };
    assert_eq!(build(old).await.unwrap(), None);
    assert_eq!(
        build(new).await.unwrap(),
        Some(json!({"worker_version":"0.5.1+abcdef012345","worker_commit":"abcdef012345"}))
    );
    // Ordinary state transitions do not recapture a build.
    sqlx::query("UPDATE execution_attempts SET state=jsonb_build_object('status','finished') WHERE attempt_id=$1")
        .bind(new).execute(&pool).await.unwrap();
    assert!(build(new).await.unwrap().is_some());
    // Startup must reject a missing/disabled snapshot guard too.
    sqlx::query("ALTER TABLE execution_attempts DISABLE TRIGGER attempt_worker_build_capture")
        .execute(&pool)
        .await
        .unwrap();
    assert!(migrate_profile(&pool, capture_format).await.is_err());
}
