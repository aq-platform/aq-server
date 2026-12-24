//! Exercise a real command between a held poll and a pinned offer.
use super::*;
use std::sync::Mutex;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

fn generations(value: &mut Value, generation: u64) {
    match value {
        Value::Object(fields) => {
            for (key, value) in fields {
                if key == "binding_generation" {
                    *value = json!(generation);
                } else {
                    generations(value, generation);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|v| generations(v, generation)),
        _ => {}
    }
}

// Delegate source/export operations to the native fixture; model binding
// replacements and remote branch authorization at the same socket boundary.
async fn binding_peer(c: &mut Case) -> Arc<Mutex<Value>> {
    let runtime = c.env.env.state.source_retention.as_ref().unwrap();
    let upstream = runtime.config.git_socket.clone();
    let socket = c.env.env._dir.path().join("approval.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let repository = c.env.frozen.project.binding.repository_id;
    let binding = Arc::new(Mutex::new(
        json!({"repository_id":repository,"binding_generation":1,
        "identity":"synthetic-native-repository","mode":"central","object_format":"sha1",
        "feature_profile":"no_attributes_v1","allowed_refs":["refs/heads/main"],"allowed_targets":["refs/heads/main"]}),
    ));
    let peer = binding.clone();
    let branch_handle = Uuid::new_v4();
    let now = (c.env.env.state.clock)().timestamp_millis();
    c.env.env.tasks.push(tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let upstream = upstream.clone();
            let peer = peer.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::new(stream);
                let mut line = Vec::new();
                reader.read_until(b'\n', &mut line).await.unwrap();
                if line.is_empty() { return; }
                let mut r: Value = serde_json::from_slice(&line).unwrap();
                let current = peer.lock().unwrap().clone();
                let generation = current["binding_generation"].as_u64().unwrap();
                let operation = r["operation"].as_str().unwrap().to_owned();
                let result = match operation.as_str() {
                    "repo.show" => Some(current.clone()),
                    "repo.binding-update" => {
                        assert_eq!(r["expected_binding_generation"], generation);
                        let next = r["params"]["binding"].clone();
                        assert_eq!(next["allowed_targets"], current["allowed_targets"]);
                        *peer.lock().unwrap() = next.clone();
                        Some(next)
                    }
                    "repo.sync" => Some(json!({"binding_generation":generation,"availability":"available",
                        "refs":{"refs/heads/owner/topic":"b".repeat(40)}})),
                    "repo.retain_ref" if !current["allowed_refs"].as_array().unwrap().contains(&r["params"]["ref"]) => {
                        Some(json!({"refused":{"code":"ref_not_allowed","message":"branch unapproved","details":{},"retry":"refresh_inputs"}}))
                    }
                    "repo.retain_ref" if r["params"]["ref"] == "refs/heads/owner/topic" => {
                        Some(json!({"ref":"refs/heads/owner/topic","head":{"algorithm":"sha1","hex":"b".repeat(40)},
                            "retention_handle":branch_handle,"synced_at_ms":now}))
                    }
                    "retention.inspect" if r["params"]["handle_id"] == json!(branch_handle) => {
                        Some(json!({"version":1,"id":branch_handle,"repository_id":repository,
                            "binding_generation":generation,"generation":1,"state":"active",
                            "refs":[{"name":"refs/aq-git/retained/topic","oid":"b".repeat(40)}],
                            "release_operation":null,"release_reason":null}))
                    }
                    _ => None,
                };
                let mut reply = if let Some(result) = result {
                    match result.get("refused") {
                        Some(error) => json!({"protocol_version":1,"request_id":r["request_id"],"ok":false,"error":error}),
                        None => json!({"protocol_version":1,"request_id":r["request_id"],"ok":true,"result":result}),
                    }
                } else {
                    r["expected_binding_generation"] = json!(1);
                    let mut request = serde_json::to_vec(&r).unwrap();
                    request.push(b'\n');
                    let mut stream = tokio::net::UnixStream::connect(&upstream).await.unwrap();
                    stream.write_all(&request).await.unwrap();
                    let mut reader = BufReader::new(stream);
                    let mut line = Vec::new();
                    reader.read_until(b'\n', &mut line).await.unwrap();
                    let mut reply: Value = serde_json::from_slice(&line).unwrap();
                    generations(&mut reply, generation);
                    reply
                };
                reply["operation_id"] = r["operation_id"].clone();
                let mut bytes = serde_json::to_vec(&reply).unwrap();
                bytes.push(b'\n');
                let _ = reader.into_inner().write_all(&bytes).await;
            });
        }
    }));
    let mut config = runtime.config.clone();
    config.git_socket = socket;
    c.env.env.state.source_retention = Some(Arc::new(
        aq_server::source_retention::Runtime::new(config).unwrap(),
    ));
    binding
}

#[tokio::test]
async fn approving_a_labelled_branch_releases_its_hold_and_pins_the_head() {
    let mut c = standard_worker().await;
    let binding = binding_peer(&mut c).await;
    let project = c.env.lineage.project_id;
    let repository = c.env.frozen.project.binding.repository_id;
    let now = (c.env.env.state.clock)().timestamp_millis();
    sqlx::query("INSERT INTO repository_onboardings(operation_id,actor_id,request_digest,project_id,repository_id,step,state,created_at_ms,updated_at_ms) VALUES($1,$2,repeat('b',64),$3,$4,'bound',$5,$6,$6)")
        .bind(Uuid::new_v4()).bind(c.env.actor).bind(project).bind(repository)
        .bind(json!({"binding_generation":1,"default_branch":"main"})).bind(now)
        .execute(&c.env.env.pool).await.unwrap();
    c.labels
        .lock()
        .unwrap()
        .push("git-branch:owner/topic".into());
    let mut held = None;
    for _ in 0..5 {
        c.request.operation_id = Uuid::new_v4();
        let poll = workspace_poll_with_history(&c, true).await;
        assert_eq!(poll["body"]["offers"], json!([]), "{poll}");
        native_offer::assembled(&c).await;
        let work = super::super::full_work(&c, c.env.lineage.task_id).await;
        held = work["readiness"]["reasons"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|r| r["code"] == "route_tool_unavailable")
            .cloned();
        if held.is_some() {
            break;
        }
    }
    let held = held.expect("unapproved branch readiness reason");
    assert!(held.to_string().contains("allowed_refs"), "{held}");
    let app = aq_server::build_admin_router(c.env.env.state.clone());
    let (_, record) = selection::call(
        &app,
        &format!("/api/projects/{project}"),
        None,
        "owner@localhost",
    )
    .await;
    let (status, changed) = selection::call(&app, &format!("/api/projects/{project}/binding/refs/add"),
        Some(json!({"operation_id":Uuid::new_v4(),"expected_revision":record["revision"],"branch":"owner/topic"})), "owner@localhost").await;
    assert_eq!(status, 200, "{changed}");
    assert_eq!(
        binding.lock().unwrap()["allowed_targets"],
        json!(["refs/heads/main"])
    );
    let offer = workspace_successor_with_history(&mut c, true).await;
    let attempt = offer.native.offered.offer.binding.attempt_id;
    let (status, grant) = get_grant_with_history(&c, &c.env.env.credential, attempt, true).await;
    assert_eq!(status, 200, "{grant}");
    assert_eq!(
        grant["branches"]["requested/owner/topic"]["head"],
        "b".repeat(40)
    );
    assert_eq!(
        c.labels.lock().unwrap().as_slice(),
        ["git-branch:owner/topic"]
    );
}
