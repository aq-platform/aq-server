use super::*;
use aq_intelligence_config::parser_authorization as rules;
use base64::Engine;

#[tokio::test]
async fn authorize_rollback_and_runtime_catalog_are_durable_and_audited() {
    let manifest: rules::Manifest =
        serde_json::from_str(include_str!("../../../../../vendor/worker-candidate.json")).unwrap();
    let release = rules::Release::from_archive(
        manifest,
        include_bytes!("../../../../../vendor/aq-worker-source.tar.gz"),
    )
    .unwrap();
    let mut reg = registry(None);
    // Use an actual installed harness qualification; qualification tests below
    // exercise refusal before any catalog record can be installed.
    let reference = credential().profile;
    reg.qualified_harnesses = vec![serde_json::from_value(json!({"harness":"codex","cli_version":"selected-codex",
        "adapter":reference,"environment":reference,"qualification":reference,"failure_classifier":null,
        "capabilities":[],"limits":{"context_bytes":8192,"max_output_tokens":128,"wall_time_ms":60000,"memory_bytes":268435456,"cpu_millis":60000,"process_limit":8,"hard_cost_enforcer":null}})).unwrap()];
    let (db, state, app) = setup(reg).await;
    let path = "/api/intelligence/parsers";
    let upload = json!({"worker_version":format!("0.5.1+{}", &release.source_revision[..8]),"manifest":{"source_revision":release.source_revision,"archive_sha256":release.archive_sha256},"archive_base64":base64::engine::general_purpose::STANDARD.encode(include_bytes!("../../../../../vendor/aq-worker-source.tar.gz")),"reason":"test verified release"});
    let (code, body) = call(
        &app,
        &format!("{path}/release"),
        Some(upload.clone()),
        Session::Viewer,
    )
    .await;
    assert_eq!(code, StatusCode::FORBIDDEN, "{body}");
    let (code, body) = call(
        &app,
        &format!("{path}/release"),
        Some(upload),
        Session::Owner,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let node = Node::enroll(&db, &state, "parser-release-node", "parser node").await;
    sqlx::query("UPDATE nodes SET worker_version=$1 WHERE id=$2")
        .bind(format!("0.5.1+{}", &release.source_revision[..8]))
        .bind(node.identity.node_id)
        .execute(&db.pool().await)
        .await
        .unwrap();
    let (_, drift) = call(
        &app,
        &format!("{path}/check"),
        Some(json!({})),
        Session::Owner,
    )
    .await;
    assert_eq!(
        drift["workers"][0]["harnesses"]["codex"]["status"],
        "no_source"
    );
    assert_eq!(
        drift["workers"][0]["harnesses"]["claude"]["status"],
        "no_source"
    );
    // One complete native call: valid for both the cumulative and the per-call
    // Codex counter basis, whichever the pinned worker release declares.
    let usage = json!({"input_tokens":10,"output_tokens":3,"cached_input_tokens":2,"cache_write_input_tokens":0,"reasoning_output_tokens":1,"total_tokens":13});
    let transcript = [json!({"type":"session_meta","payload":{"id":"fixture","cli_version":"selected-codex"}}),json!({"type":"turn_context","payload":{"model":"model-a"}}),json!({"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":usage,"last_token_usage":usage,"last_usage_includes_reasoning":true}}})].iter().map(Value::to_string).collect::<Vec<_>>().join("\n");
    let cap = &release.parsers["codex"];
    let record = json!({"schema_version":1,"harness":"codex","parser":cap.parser,"worker_source_revision":release.source_revision,"cli":{"name":"codex","version":"selected-codex"},"transcript":{"sha256":rules::sha256(transcript.as_bytes())},"model_attribution":{"models":["model-a"],"verified":true},"counter_semantics":{"counter_basis":cap.counter_basis,"verified":true},"missing_values":{"absent_fields":cap.absent_fields,"verified":true},"qualified_by":"fixture","qualified_at":"2026-12-12"});
    let change = Uuid::new_v4();
    let request = json!({"operation_id":change,"qualification":record,"transcript":transcript,"reason":"qualified parser"});
    for pointer in [
        "/qualification/parser/digest",
        "/qualification/cli/version",
        "/qualification/transcript/sha256",
    ] {
        let mut invalid = request.clone();
        invalid["operation_id"] = json!(Uuid::new_v4());
        *invalid.pointer_mut(pointer).unwrap() =
            if pointer.ends_with("digest") || pointer.ends_with("sha256") {
                json!(rules::sha256(b"wrong"))
            } else {
                json!("wrong-version")
            };
        assert_eq!(
            call(
                &app,
                &format!("{path}/authorize"),
                Some(invalid),
                Session::Owner
            )
            .await
            .0,
            StatusCode::BAD_REQUEST
        );
    }
    // Staging fits the existing CLI bound, retries an identical chunk, and
    // refuses a changed chunk without replacing its bytes.
    let transcript_upload = Uuid::new_v4();
    let upload = json!({"upload_id":transcript_upload,"kind":"transcript","byte_offset":0,"data_base64":base64::engine::general_purpose::STANDARD.encode(transcript.as_bytes())});
    for _ in 0..2 {
        assert_eq!(
            call(
                &app,
                &format!("{path}/upload"),
                Some(upload.clone()),
                Session::Owner
            )
            .await
            .0,
            StatusCode::OK
        );
    }
    let mut changed = upload.clone();
    changed["data_base64"] =
        json!(base64::engine::general_purpose::STANDARD.encode(b"changed bytes"));
    assert_eq!(
        call(
            &app,
            &format!("{path}/upload"),
            Some(changed),
            Session::Owner
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    let mut request = request;
    request.as_object_mut().unwrap().remove("transcript");
    request["transcript_upload_id"] = json!(transcript_upload);
    for _ in 0..2 {
        let (code, body) = call(
            &app,
            &format!("{path}/authorize"),
            Some(request.clone()),
            Session::Owner,
        )
        .await;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(body["change_id"], json!(change));
    }
    let staged: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM observation_parser_upload_chunks WHERE upload_id=$1",
    )
    .bind(transcript_upload)
    .fetch_one(&db.pool().await)
    .await
    .unwrap();
    assert_eq!(staged, 0);
    let catalog = aq_server::intelligence::parser_authorization::effective_catalog(&state)
        .await
        .unwrap();
    assert_eq!(
        rules::status(&catalog, "codex", &cap.parser).unwrap(),
        "authorized"
    );
    let (_, drift) = call(
        &app,
        &format!("{path}/check"),
        Some(json!({})),
        Session::Owner,
    )
    .await;
    assert_eq!(
        drift["workers"][0]["harnesses"]["codex"]["status"],
        "authorized"
    );
    assert_eq!(
        drift["workers"][0]["source_revision"],
        release.source_revision
    );
    // A fresh AppState/router reads the same DB overlay without installation.
    let app = aq_server::build_admin_router(state.clone());
    let rollback =
        json!({"operation_id":Uuid::new_v4(),"change_id":change,"reason":"verification failed"});
    for _ in 0..2 {
        assert_eq!(
            call(
                &app,
                &format!("{path}/rollback"),
                Some(rollback.clone()),
                Session::Owner
            )
            .await
            .0,
            StatusCode::OK
        );
    }
    let catalog = aq_server::intelligence::parser_authorization::effective_catalog(&state)
        .await
        .unwrap();
    assert_eq!(
        rules::status(&catalog, "codex", &cap.parser).unwrap(),
        "no_source"
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM observation_parser_changes WHERE actor->>'kind'='owner' AND reason<>''").fetch_one(&db.pool().await).await.unwrap();
    assert_eq!(count, 2);
    let (code, view) = call(
        &app,
        &format!("{path}/check"),
        Some(json!({})),
        Session::Owner,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(view["recent_changes"].as_array().unwrap().len(), 2);
}
