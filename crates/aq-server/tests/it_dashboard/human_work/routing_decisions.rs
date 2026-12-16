use super::*;

async fn routes(x: &Fixture, id: Uuid, owner: bool) -> (StatusCode, Value) {
    let email = if owner {
        "owner@localhost"
    } else {
        "viewer@localhost"
    };
    let request = Request::get(format!("/api/tasks/{id}/routes")).header("x-aq-dev-email", email);
    let app = aq_server::build_admin_router(x.f.state.clone());
    let res = app
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

// The authority fixture seeds only outcome.resolved. Supply synthetic historic
// inputs in an isolated test transaction, never through the application under test.
async fn seed_inputs(x: &Fixture, inputs: &Value) {
    let mut tx = common::sealed::replica(&x.pool().await).await;
    sqlx::query("UPDATE intelligence_decisions SET decision=jsonb_set(decision,'{inputs}',$2::jsonb) WHERE decision_id=$1")
        .bind(x.f.decision).bind(inputs).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn routing_decision_requires_exact_current_attempt_and_route() {
    let mut fixture = common::profiled::fixture().await;
    let mut busy = fixture.selection.traces[0].clone();
    busy.harness = "opencode".into();
    busy.provider = "ollama".into();
    busy.model = "example".into();
    busy.state = aq_selection::CandidateState::Unavailable;
    busy.reason_codes = vec!["swarm_concurrency_limit_reached".into()];
    fixture.selection.traces.push(busy);
    common::profiled::insert(&fixture).await;
    let x = setup_graph(fixture).await;
    let id = x.held();
    let pool = x.pool().await;
    let f = &x.f;
    let route = json!({"class":"standard-high","harnesses":["codex","opencode"],"providers":["fixture-a","ollama"],
        "prefer":[],"lane":null,"provider_intent":"any","source":"owner","reasons":[]});
    sqlx::query("INSERT INTO task_routes(task_id,sequence,route,at_ms) VALUES($1,1,$2,1000)")
        .bind(id)
        .bind(&route)
        .execute(&pool)
        .await
        .unwrap();
    let limits = serde_json::from_value::<aq_routing::Route>(route.clone())
        .unwrap()
        .compact(1)
        .unwrap()
        .limits();
    let mut inputs = json!({"project":{"lineage":f.selection.lineage},"route":limits,
        "launches":[{"startup":"PRIVATE TEXT"}]});
    // A retained decision without its sequence cannot be inferred from timestamps.
    inputs["route"].as_object_mut().unwrap().remove("sequence");
    seed_inputs(&x, &inputs).await;
    assert!(routes(&x, id, true).await.1.get("selection").is_none());
    inputs["route"]["sequence"] = json!(1);
    seed_inputs(&x, &inputs).await;
    let (status, body) = routes(&x, id, true).await;
    assert_eq!(status, StatusCode::OK);
    let compact = &body["items"][0]["route"];
    assert_eq!(compact["required_harnesses"], json!(["codex", "opencode"]));
    assert_eq!(
        compact["required_providers"],
        json!(["fixture-a", "ollama"])
    );
    let selected = &body["selection"];
    assert_eq!(selected["route_sequence"], 1, "{body}");
    assert_eq!(
        selected["attempt_id"],
        json!(f.profiled.offer.binding.attempt_id)
    );
    assert_eq!(selected["at_ms"], f.selection.selected_at_ms);
    assert_eq!(
        selected["selected"],
        json!({"harness":f.selection.choice.harness,
        "provider":f.selection.choice.provider,"model":f.selection.choice.model})
    );
    assert!(!body.to_string().contains("PRIVATE TEXT"));
    assert!(!body.to_string().contains("account_reference"));
    assert!(
        routes(&x, Uuid::new_v4(), true)
            .await
            .1
            .get("selection")
            .is_none()
    );
    assert!(selected["excluded"].as_array().unwrap().contains(&json!({
        "harness":"opencode","provider":"ollama","model":"example",
        "reason":"All matching slots were busy."
    })));
    sqlx::query("INSERT INTO users(id,email,role,issuer,subject,created_at) VALUES(gen_random_uuid(),'viewer@localhost','viewer','dev','viewer@localhost',now())")
        .execute(&pool).await.unwrap();
    let (denied, response) = routes(&x, id, false).await;
    assert_eq!(denied, StatusCode::FORBIDDEN);
    assert!(response.get("selection").is_none());
    // A different project carrying the same task id is never sufficient.
    let mut unrelated = inputs.clone();
    unrelated["project"]["lineage"]["project_id"] = json!(Uuid::new_v4());
    seed_inputs(&x, &unrelated).await;
    assert!(routes(&x, id, true).await.1.get("selection").is_none());
    seed_inputs(&x, &inputs).await;
    assert!(routes(&x, id, true).await.1.get("selection").is_some());
    // Even byte-identical limits on a replacement route are a new decision.
    sqlx::query("INSERT INTO task_routes(task_id,sequence,route,at_ms) VALUES($1,2,$2,1001)")
        .bind(id)
        .bind(&route)
        .execute(&pool)
        .await
        .unwrap();
    assert!(routes(&x, id, true).await.1.get("selection").is_none());
    sqlx::query("DELETE FROM task_routes WHERE task_id=$1 AND sequence=2")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE execution_attempts SET holds_task=false WHERE attempt_id=$1")
        .bind(f.profiled.offer.binding.attempt_id)
        .execute(&pool)
        .await
        .unwrap();
    assert!(routes(&x, id, true).await.1.get("selection").is_none());
}
