use super::*;

#[tokio::test]
async fn swarm_projects_templates_empty_and_unreported_inventories_and_fences_boots() {
    let f = common::profiled::fixture().await;
    let pool = f.db.pool().await;
    let node = f.node.node_id;
    let boot = f.node.boot_id;
    let empty = add_node(&pool, "empty-templates", Some(common::profiled::NOW)).await;
    let unreported = add_node(&pool, "unreported-templates", None).await;
    mark_seen(&pool, node, common::profiled::NOW).await;
    let digest = "a".repeat(64);
    let registration = json!({"backend":{"templates":[
        {"digest":digest,"harnesses":[{"harness":"codex","version":"1"},{"harness":"opencode","version":"2"}]}
    ]}});
    for (id, boot_id, registration) in [
        (node, boot, registration),
        (empty, Uuid::new_v4(), json!({"backend":{"templates":[]}})),
    ] {
        sqlx::query(
            "INSERT INTO delegated_node_boots(node_id,boot_id,registration) VALUES($1,$2,$3)",
        )
        .bind(id)
        .bind(boot_id)
        .bind(registration)
        .execute(&pool)
        .await
        .unwrap();
    }
    let snapshot = json!({"observed_at_ms":common::profiled::NOW,"harnesses":[
        {"harness":"codex","cli_version":"1","adapter":{"id":"codex-adapter","digest":"adapter-digest"}}
    ]});
    sqlx::query("INSERT INTO intelligence_node_snapshots(node_id,boot_id,sequence,revision,snapshot) VALUES($1,$2,1,1,$3)")
        .bind(node).bind(boot).bind(snapshot).execute(&pool).await.unwrap();
    let app = aq_server::build_admin_router(f.state.clone());
    let (status, body) = read(&app, "/api/v1/swarm").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let find = |id: Uuid| -> Value {
        body["data"]["machines"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|m| m["nodes"].as_array().unwrap())
            .find(|n| n["node"]["id"] == id.to_string())
            .unwrap()
            .clone()
    };
    let reported = find(node);
    // Preserve the old digest-only array.
    assert_eq!(
        reported["sandbox_templates"],
        json!([format!("sha256:{digest}")])
    );
    let inventory = &reported["sandbox_template_inventory"];
    assert_eq!(inventory["boot_id"], boot.to_string());
    assert_eq!(inventory["reported_at_ms"], common::profiled::NOW);
    assert_eq!(inventory["inventory_revision"], 1);
    let entries = inventory["templates"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["template_digest"], digest);
    assert_eq!(entries[0]["harness"], "codex");
    assert_eq!(entries[0]["cli_version"], "1");
    assert_eq!(entries[0]["adapter_id"], "codex-adapter");
    assert_eq!(entries[0]["adapter_digest"], "adapter-digest");
    for entry in entries {
        assert_eq!(entry["boot_id"], boot.to_string());
        assert_eq!(entry["reported_at_ms"], common::profiled::NOW);
    }
    assert_eq!(entries[1]["adapter_id"], "unreported");
    assert_eq!(entries[1]["adapter_digest"], "unreported");
    assert_eq!(
        find(empty)["sandbox_template_inventory"]["templates_reported"],
        true
    );
    assert_eq!(
        find(empty)["sandbox_template_inventory"]["templates"],
        json!([])
    );
    assert_eq!(
        find(unreported)["sandbox_template_inventory"]["templates_reported"],
        false
    );
    // The server's read clock must not make an old report appear fresh.
    f.time
        .store((common::profiled::NOW + 60_000) as i64, Ordering::SeqCst);
    let inventories =
        aq_swarm::template_inventory::load(&mut *pool.acquire().await.unwrap(), &[node])
            .await
            .unwrap();
    assert_eq!(
        inventories[&node].templates[0].reported_at_ms,
        Some(common::profiled::NOW)
    );
    // Old snapshot metadata must not be attributed to the current boot.
    sqlx::query("UPDATE intelligence_node_snapshots SET boot_id=$2 WHERE node_id=$1")
        .bind(node)
        .bind(Uuid::new_v4())
        .execute(&pool)
        .await
        .unwrap();
    let (_, body) = read(&app, "/api/v1/swarm").await;
    let inventory = body["data"]["machines"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|m| m["nodes"].as_array().unwrap())
        .find(|n| n["node"]["id"] == node.to_string())
        .unwrap()["sandbox_template_inventory"]
        .clone();
    assert!(inventory["reported_at_ms"].is_null());
    assert!(inventory["inventory_revision"].is_null());
    assert_eq!(inventory["templates"][0]["adapter_id"], "unreported");
    // An advertisement belonging to a previous boot is unreported as well.
    sqlx::query("UPDATE delegated_node_boots SET registration=jsonb_set(registration,'{registration}',$2) WHERE node_id=$1")
        .bind(node)
        .bind(json!({"identity":{"boot_id":Uuid::new_v4()}}))
        .execute(&pool)
        .await
        .unwrap();
    let inventories =
        aq_swarm::template_inventory::load(&mut *pool.acquire().await.unwrap(), &[node])
            .await
            .unwrap();
    assert!(!inventories[&node].templates_reported);
    assert!(inventories[&node].templates.is_empty());
    // Readoption advances the delegated boot while native history stays put.
    let next_boot = Uuid::new_v4();
    sqlx::query("UPDATE delegated_node_boots SET boot_id=$2,registration=jsonb_set(registration,'{registration}',$3) WHERE node_id=$1")
        .bind(node).bind(next_boot).bind(json!({"identity":{"boot_id":next_boot}}))
        .execute(&pool).await.unwrap();
    let inventories =
        aq_swarm::template_inventory::load(&mut *pool.acquire().await.unwrap(), &[node])
            .await
            .unwrap();
    assert_eq!(inventories[&node].boot_id, Some(next_boot));
    assert!(inventories[&node].templates_reported);
    assert_eq!(inventories[&node].templates[0].adapter_id, "unreported");
}
