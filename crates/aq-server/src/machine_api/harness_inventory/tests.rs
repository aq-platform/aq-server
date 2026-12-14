use super::*;

#[tokio::test]
async fn reports_reach_sibling_slots_only_for_current_fresh_registrations() {
    let db = crate::test_support::TestDb::create().await;
    let store = db.store().await;
    let mut conn = crate::test_support::store_pool(&store)
        .acquire()
        .await
        .unwrap();
    let reporter = Uuid::new_v4();
    let target = Uuid::new_v4();
    let boot = Uuid::new_v4();
    for (node, slot) in [(reporter, 1), (target, 2)] {
        sqlx::query("INSERT INTO nodes(id,name,credential_hash,worker_version,protocol_version,enrolled_at,machine_key,slot) VALUES($1,'bundle-test',$1::text,'test',1,now(),'bundle-test',$2)")
            .bind(node).bind(slot).execute(&mut *conn).await.unwrap();
    }
    sqlx::query("INSERT INTO execution_nodes(node_id,state) VALUES($1,$2)")
        .bind(target)
        .bind(serde_json::json!({"identity":{"boot_id":boot},"native":{"registered_at_ms":1000,"request":{"identity":{"boot_id":boot}}}}))
        .execute(&mut *conn)
        .await
        .unwrap();
    let report: Vec<HarnessBundleStatus> = serde_json::from_value(serde_json::json!([
        {"name":"codex","version":"0.177.3","installed":true,
         "bundle_digest":"a".repeat(64),"unsupported_models":[]}
    ]))
    .unwrap();
    let reference = serde_json::json!({"id":"test","version":"1","digest":"b".repeat(64)});
    let mut harnesses: Vec<InstalledHarness> = serde_json::from_value(serde_json::json!([
        {"harness":"codex","cli_version":"0.177.3","adapter":reference,
         "environment":reference,"qualification":reference,"failure_classifier":null,"capabilities":[],
         "limits":{"context_bytes":1024,"max_output_tokens":128,"wall_time_ms":1000,
                   "memory_bytes":1024,"cpu_millis":1000,"process_limit":8,"hard_cost_enforcer":null}}
    ])).unwrap();
    record(&mut conn, reporter, 999, &report).await.unwrap();
    attach(&mut conn, target, boot, 2000, &mut harnesses)
        .await
        .unwrap();
    assert!(harnesses[0].bundle.is_none());

    record(&mut conn, reporter, 2000, &report).await.unwrap();
    record(&mut conn, reporter, 1999, &[]).await.unwrap();
    attach(&mut conn, target, boot, 2000, &mut harnesses)
        .await
        .unwrap();
    assert_eq!(
        harnesses[0].bundle.as_ref().unwrap().unsupported_models,
        Some(vec![])
    );
    let snapshot = serde_json::to_value(&harnesses).unwrap();
    // The report stays in the snapshot after two seconds and through the next
    // normal five-second report, so its age alone cannot invalidate a start.
    for now in [4001, 6999, 7000] {
        attach(&mut conn, target, boot, now, &mut harnesses)
            .await
            .unwrap();
        assert_eq!(serde_json::to_value(&harnesses).unwrap(), snapshot);
    }
    record(&mut conn, reporter, 7000, &report).await.unwrap();
    attach(&mut conn, target, boot, 7000, &mut harnesses)
        .await
        .unwrap();
    assert_eq!(serde_json::to_value(&harnesses).unwrap(), snapshot);
    attach(&mut conn, target, Uuid::new_v4(), 7000, &mut harnesses)
        .await
        .unwrap();
    assert!(harnesses[0].bundle.is_none());
    let stale = 7001 + aq_machine_control::limits::current().inventory_freshness_ms;
    attach(&mut conn, target, boot, stale, &mut harnesses)
        .await
        .unwrap();
    assert!(harnesses[0].bundle.is_none());
    record(&mut conn, reporter, 7000, &[]).await.unwrap();
    attach(&mut conn, target, boot, 7000, &mut harnesses)
        .await
        .unwrap();
    assert!(harnesses[0].bundle.is_none());
    sqlx::query("UPDATE nodes SET machine_key='other-machine' WHERE id=$1")
        .bind(target)
        .execute(&mut *conn)
        .await
        .unwrap();
    record(&mut conn, reporter, 7000, &report).await.unwrap();
    attach(&mut conn, target, boot, 7000, &mut harnesses)
        .await
        .unwrap();
    assert!(harnesses[0].bundle.is_none());
}
