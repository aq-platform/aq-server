use super::*;
use aq_admission::{ObjectFormat, ObjectId, SourceSelection};
use aq_server::{
    profiled_execution::config::{ProfiledConfig, ProjectPolicy},
    source_retention::{Runtime, SourceRetentionConfig},
};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

async fn serve_git(listener: tokio::net::UnixListener, handle: Uuid, commit: String) {
    loop {
        let (stream, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let request: Value = serde_json::from_str(&line).unwrap();
        let result = match request["operation"].as_str().unwrap() {
            "inspect" => {
                assert_eq!(request["params"]["oid"]["hex"], commit);
                json!({"oid":request["params"]["oid"],"tree":{"algorithm":"sha1","hex":"b".repeat(40)}})
            }
            "retention.inspect" => {
                assert_eq!(request["params"]["handle_id"], json!(handle));
                json!({"version":1,"id":handle,"repository_id":request["repository_id"],
                    "binding_generation":1,"generation":1,"state":"active",
                    "refs":[{"name":"refs/aq-git/checkpoints/fixture","oid":commit}],
                    "release_operation":null,"release_reason":null})
            }
            other => panic!("unexpected Git operation {other}"),
        };
        let reply = json!({"protocol_version":1,"request_id":request["request_id"],"ok":true,"result":result});
        reader
            .get_mut()
            .write_all(format!("{reply}\n").as_bytes())
            .await
            .unwrap();
    }
}

async fn seed(e: &Env, project: Uuid, repository: Uuid, permissions: Value, enabled: bool) {
    let workspace = &e.binding["workspace_id"];
    let binding = json!({
        "schema_version":1,"project_id":project,"name":"Shared source","enabled":enabled,
        "repository_id":repository,"repository_binding_generation":1,
        "repository_adapter_reference":"aq.git.configured","graph_adapter_reference":"aq.graph.configured",
        "graph_workspace_id":workspace,"allowed_node_ids":[],"allowed_worker_groups":[],
        "allowed_environments":[],"policy":{"identity":"policy","revision":"1","digest":"b".repeat(64)},
        "context":[],"ceilings":{"permissions":permissions,"context_bytes":8192,"wall_time_ms":60000,
        "memory_bytes":268435456,"cpu_millis":60000,"process_limit":8,"cost_limit_microunits":null,
        "currency":null,"require_hard_cost_enforcement":false}
    });
    // Keep this fixture checked against the actual wire type.
    serde_json::from_value::<aq_project_policy::ProjectBinding>(binding.clone()).unwrap();
    let observation = json!({
        "repository_id":repository,"graph_workspace_id":workspace,
        "repository_adapter_reference":"aq.git.configured","graph_adapter_reference":"aq.graph.configured",
        "repository":"verified","graph":"verified","repository_generation":1,
        "observed_at_ms":1,"expires_at_ms":2
    });
    sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation) VALUES($1,1,$2,1,$3)")
        .bind(project).bind(binding).bind(observation).execute(&e.pool).await.unwrap();
}

#[tokio::test]
async fn attempt_scoped_listing_matches_cross_project_requests_and_owner_review() {
    let mut e = setup_with(Some(
        json!([{"operation":"task.workspace.request","scope":"attempt:self"}]),
    ))
    .await;
    let home: Uuid = serde_json::from_value(e.binding["project_id"].clone()).unwrap();
    let task: Uuid = serde_json::from_value(e.binding["task_id"].clone()).unwrap();
    let home_repo = Uuid::new_v4();
    seed(&e, home, home_repo, json!([]), true).await;
    let dir = tempfile::tempdir().unwrap();
    let git_socket = dir.path().join("git.sock");
    let listener = tokio::net::UnixListener::bind(&git_socket).unwrap();
    let handle = Uuid::new_v4();
    let commit = "a".repeat(40);
    let git = tokio::spawn(serve_git(listener, handle, commit.clone()));
    e.state.source_retention = Some(Arc::new(
        Runtime::new(SourceRetentionConfig {
            git_root: dir.path().join("git"),
            git_socket,
            staging_root: dir.path().join("staging"),
            bulk_concurrency: 1,
            incomplete_ttl_secs: 60,
            keep_per_task: 2,
            max_age: 3600,
            git_deadline_ms: 30_000,
        })
        .unwrap(),
    ));
    let mut projects = Vec::new();
    let mut expected = Vec::new();
    for (operation, enabled, alias) in [
        ("read", true, false),
        ("write", true, false),
        ("request", true, false),
        ("read", false, false),
        ("write", true, true),
        ("wrong_home", true, false),
    ] {
        let project = Uuid::new_v4();
        let repository = if alias { home_repo } else { Uuid::new_v4() };
        seed(&e, project, repository, json!([{
            "operation":format!("workspace.share.{}", if operation == "wrong_home" { "read" } else { operation }),
            "scope_reference":format!("project:{}", if operation == "wrong_home" { Uuid::new_v4() } else { home })
        }]), enabled).await;
        projects.push(ProjectPolicy {
            project_id: project,
            enabled,
            priority: 0,
            source: SourceSelection::Immutable {
                object: ObjectId {
                    format: ObjectFormat::Sha1,
                    hex: commit.clone(),
                },
            },
            retention_handle: handle,
            placement: None,
            agent_grants: None,
        });
        sqlx::query("INSERT INTO repository_onboardings(operation_id,actor_id,request_digest,project_id,repository_id,step,state,created_at_ms,updated_at_ms) VALUES($1,$2,$3,$4,$5,'bound',$6,1,1)")
            .bind(Uuid::new_v4()).bind(Uuid::new_v4()).bind("b".repeat(64)).bind(project).bind(repository)
            .bind(json!({"binding_generation":1,"request":{"github":{"owner":"example","name":"source"}},"default_branch":"main"}))
            .execute(&e.pool).await.unwrap();
        // A sharing grant scoped to another home project grants this task nothing.
        expected.push((
            project,
            enabled && !alias && operation != "wrong_home",
            operation,
        ));
    }
    let unavailable = Uuid::new_v4();
    seed(
        &e,
        unavailable,
        Uuid::new_v4(),
        json!([{
            "operation":"workspace.share.write","scope_reference":format!("project:{home}")
        }]),
        true,
    )
    .await;
    expected.push((unavailable, false, "write"));
    expected.push((home, false, "none"));
    expected.push((Uuid::new_v4(), false, "none"));
    Arc::make_mut(&mut e.state.config).profiled_execution = Some(Arc::new(ProfiledConfig {
        revision: 1,
        qualified_runtimes: vec![],
        projects,
        definition_bodies: vec![],
    }));
    e.app = aq_server::build_worker_router(e.state.clone());
    let invoke = async |command: &str, params: Value| {
        structured(
            &e,
            &format!("/api/v1/commands/{command}"),
            &json!({"params":params}),
        )
        .await
    };
    let (status, listing) = invoke("task.workspace.targets", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{listing}");
    for selector in [
        json!({"task_id":Uuid::new_v4()}),
        json!({"project_id":Uuid::new_v4()}),
    ] {
        let status = status_only(&e, "/v1/agent/workspace/targets", &selector).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }
    let items = listing["items"].as_array().unwrap();
    assert_eq!(items.len(), 3, "{listing}");
    for item in items {
        assert_eq!(item["label"], "Shared source");
        assert_eq!(item["repository"], "example/source");
        assert_eq!(item["default_branch"], "main");
        assert_eq!(
            item.as_object().unwrap().len(),
            5,
            "no binding or private configuration"
        );
    }
    let operation_id = Uuid::new_v4();
    let (status, missing) = structured(
        &e,
        "/api/v1/commands/task.workspace.request",
        &json!({"operation_id":operation_id,"params":{"target_project_id":Uuid::new_v4(),"access":"read"}}),
    ).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{missing}");
    assert_eq!(missing["error"], "not_found");
    assert!(
        missing["message"]
            .as_str()
            .unwrap()
            .contains("target binding not found")
    );
    let (status, receipt) = invoke("operation.show", json!({"operation_id":operation_id})).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(receipt["refusal"], missing);

    let operation_id = Uuid::new_v4();
    let malformed = json!({"operation_id":operation_id,"params":["read"]});
    let route = "/api/v1/commands/task.workspace.request";
    let (status, refusal) = structured(&e, route, &malformed).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refusal}");
    assert_eq!(refusal["code"], "invalid_request");
    let (status, receipt) = invoke("operation.show", json!({"operation_id":operation_id})).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(receipt["refusal"], refusal);
    assert_eq!(
        structured(&e, route, &malformed).await,
        (StatusCode::BAD_REQUEST, refusal)
    );
    let corrected = json!({"operation_id":operation_id,"params":{"target_project_id":Uuid::new_v4(),"access":"read"}});
    assert_eq!(
        structured(&e, route, &corrected).await.0,
        StatusCode::CONFLICT
    );

    for (project, allowed, operation) in expected {
        for access in ["read", "write"] {
            let listed = items.iter().any(|item| {
                item["project_id"] == json!(project)
                    && item["access"].as_array().unwrap().contains(&json!(access))
            });
            assert_eq!(listed, allowed && (access == "read" || operation != "read"));
            let (status, response) = invoke(
                "task.workspace.request",
                json!({"target_project_id":project,"access":access}),
            )
            .await;
            assert_eq!(
                status.is_success(),
                listed,
                "{project} {access}: {response}"
            );
            if listed {
                let source = response["sources"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|source| source["target_project_id"] == json!(project))
                    .unwrap();
                let state = if operation == "request" {
                    "pending"
                } else {
                    "approved"
                };
                assert_eq!(source["state"], state);
                assert_eq!(source["access"], access);
                assert_eq!(source["commit_oid"], commit);
                assert_eq!(source["requested_attempt_id"], e.binding["attempt_id"]);
                if operation == "request" && access == "read" {
                    let (status, inbox) = send(
                        &e.admin,
                        &format!("/api/projects/{project}/workspace-requests"),
                        None,
                        None,
                    )
                    .await;
                    assert_eq!(status, StatusCode::OK, "{inbox}");
                    assert_eq!(inbox["sources"], json!([source]));
                    assert_eq!(source["task_id"], json!(task));
                }
            } else {
                assert!(
                    response["message"]
                        .as_str()
                        .unwrap()
                        .contains("task.workspace.targets"),
                    "{response}"
                );
                if (allowed && operation == "read" && access == "write")
                    || operation == "wrong_home"
                {
                    assert_eq!(status, StatusCode::FORBIDDEN, "{response}");
                    assert_eq!(response["error"], "target_share_not_granted");
                    let message = response["message"].as_str().unwrap();
                    assert!(message.contains("workspace.share.request"), "{response}");
                    assert!(message.contains("workspace.share.write"), "{response}");
                    assert_eq!(message.contains("workspace.share.read"), access == "read");
                    assert!(message.contains(&format!("project:{home}")), "{response}");
                }
            }
        }
    }
    // A write request cannot be downgraded by requesting read again. Discovery
    // follows the same task-specific restriction, even though sharing allows read.
    let (_, after) = structured(&e, "/v1/agent/workspace/targets", &json!({})).await;
    assert_eq!(
        after["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["access"] == json!(["write"]))
            .count(),
        2
    );
    for item in after["items"].as_array().unwrap() {
        if item["access"] == json!(["write"]) {
            let (status, _) = structured(
                &e,
                WORKSPACE_ROUTE,
                &json!({"target_project_id":item["project_id"],"access":"read"}),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }
    }
    git.abort();
}

/// Task d71e4a92: workers hit 503 `deadline 15s` on discovery. Each target and
/// access mode refreshed a stale main sync through aq-git, one after another.
/// Discovery now reads the recorded head, checks each target once, a few at a
/// time, so concurrent listings finish inside the general lane's deadline even
/// while `repo.retain_ref` never answers.
#[tokio::test]
async fn concurrent_discovery_stays_inside_its_deadline_while_main_sync_stalls() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let mut e = setup_with(Some(
        json!([{"operation":"task.workspace.request","scope":"attempt:self"}]),
    ))
    .await;
    let home: Uuid = serde_json::from_value(e.binding["project_id"].clone()).unwrap();
    seed(&e, home, Uuid::new_v4(), json!([]), true).await;
    let dir = tempfile::tempdir().unwrap();
    let git_socket = dir.path().join("git.sock");
    let listener = tokio::net::UnixListener::bind(&git_socket).unwrap();
    let (handle, commit) = (Uuid::new_v4(), "a".repeat(40));
    let retains = Arc::new(AtomicUsize::new(0));
    let git = tokio::spawn({
        let (retains, commit) = (retains.clone(), commit.clone());
        async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let (retains, commit) = (retains.clone(), commit.clone());
                tokio::spawn(async move {
                    let mut reader = BufReader::new(stream);
                    let mut line = String::new();
                    reader.read_line(&mut line).await.unwrap();
                    let request: Value = serde_json::from_str(&line).unwrap();
                    let result = match request["operation"].as_str().unwrap() {
                        // A fetch that never ends, as main sync saw on 2026-12-11.
                        "repo.retain_ref" => {
                            retains.fetch_add(1, Ordering::SeqCst);
                            std::future::pending::<()>().await;
                            unreachable!()
                        }
                        "inspect" => {
                            json!({"oid":request["params"]["oid"],"tree":{"algorithm":"sha1","hex":"b".repeat(40)}})
                        }
                        "retention.inspect" => {
                            json!({"version":1,"id":handle,"repository_id":request["repository_id"],
                                "binding_generation":1,"generation":1,"state":"active",
                                "refs":[{"name":"refs/aq-git/checkpoints/fixture","oid":commit}],
                                "release_operation":null,"release_reason":null})
                        }
                        other => panic!("unexpected Git operation {other}"),
                    };
                    // Slow but answering local reads.
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    let reply = json!({"protocol_version":1,"request_id":request["request_id"],"ok":true,"result":result});
                    let reply = format!("{reply}\n");
                    let _ = reader.get_mut().write_all(reply.as_bytes()).await;
                });
            }
        }
    });
    e.state.source_retention = Some(Arc::new(
        Runtime::new(SourceRetentionConfig {
            git_root: dir.path().join("git"),
            git_socket,
            staging_root: dir.path().join("staging"),
            bulk_concurrency: 1,
            incomplete_ttl_secs: 60,
            keep_per_task: 2,
            max_age: 3600,
            git_deadline_ms: 30_000,
        })
        .unwrap(),
    ));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let (mut projects, mut enrolled) = (Vec::new(), std::collections::BTreeSet::new());
    for _ in 0..6 {
        let (project, repository) = (Uuid::new_v4(), Uuid::new_v4());
        let grant = json!([{"operation":"workspace.share.write","scope_reference":format!("project:{home}")}]);
        seed(&e, project, repository, grant, true).await;
        projects.push(ProjectPolicy {
            project_id: project,
            enabled: true,
            priority: 0,
            source: SourceSelection::NamedRef {
                reference: aq_admission::Label::new("refs/heads/main").unwrap(),
            },
            retention_handle: Uuid::new_v4(),
            placement: None,
            agent_grants: None,
        });
        enrolled.insert(project);
        // The main sync loop's last record, long past `main_freshness_ms`.
        let synced = aq_delivery::main_sync::MainSync {
            schema_version: 1,
            project_id: project,
            repository_id: repository,
            binding_generation: 1,
            reference: "refs/heads/main".into(),
            head: commit.clone(),
            retention_handle: handle,
            synced_at_ms: 1,
        };
        aq_delivery::main_sync::record(&e.pool, &synced, now)
            .await
            .unwrap();
    }
    let config = Arc::make_mut(&mut e.state.config);
    config.profiled_execution = Some(Arc::new(ProfiledConfig {
        revision: 1,
        qualified_runtimes: vec![],
        projects,
        definition_bodies: vec![],
    }));
    config.delivery = Some(aq_delivery::github::DeliveryConfig {
        project_allowlist: enrolled.clone(),
        ..Default::default()
    });
    e.app = aq_server::build_worker_router(e.state.clone());
    let empty = json!({});
    let listings = futures_util::future::join_all(
        (0..8).map(|_| structured(&e, "/v1/agent/workspace/targets", &empty)),
    )
    .await;
    for (status, listing) in listings {
        assert_eq!(status, StatusCode::OK, "{listing}");
        let listed: std::collections::BTreeSet<Uuid> = listing["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| {
                assert_eq!(item["access"], json!(["read", "write"]), "{item}");
                serde_json::from_value(item["project_id"].clone()).unwrap()
            })
            .collect();
        assert_eq!(listed, enrolled);
    }
    // No remote sync.
    assert_eq!(retains.load(Ordering::SeqCst), 0);
    git.abort();
}

/// Task 49be299a: an attempt's `task.workspace.request` was refused "Invalid
/// workspace request body" for every shape. Each documented shape must pass
/// the command dispatcher, with the operation ID outside params, inside them,
/// or both; a malformed body must name its problem in the stored receipt.
#[tokio::test]
async fn documented_request_shapes_pass_the_command_dispatcher() {
    let mut e = setup_with(Some(
        json!([{"operation":"task.workspace.request","scope":"attempt:self"}]),
    ))
    .await;
    let home: Uuid = serde_json::from_value(e.binding["project_id"].clone()).unwrap();
    seed(&e, home, Uuid::new_v4(), json!([]), true).await;
    let dir = tempfile::tempdir().unwrap();
    let git_socket = dir.path().join("git.sock");
    let listener = tokio::net::UnixListener::bind(&git_socket).unwrap();
    let (handle, commit) = (Uuid::new_v4(), "a".repeat(40));
    let git = tokio::spawn(serve_git(listener, handle, commit.clone()));
    e.state.source_retention = Some(Arc::new(
        Runtime::new(SourceRetentionConfig {
            git_root: dir.path().join("git"),
            git_socket,
            staging_root: dir.path().join("staging"),
            bulk_concurrency: 1,
            incomplete_ttl_secs: 60,
            keep_per_task: 2,
            max_age: 3600,
            git_deadline_ms: 30_000,
        })
        .unwrap(),
    ));
    // One readable target per source request, so each request is a new one.
    let mut targets = Vec::new();
    let mut projects = Vec::new();
    for _ in 0..8 {
        let (project, repository) = (Uuid::new_v4(), Uuid::new_v4());
        let share = json!([{"operation":"workspace.share.read","scope_reference":format!("project:{home}")}]);
        seed(&e, project, repository, share, true).await;
        projects.push(ProjectPolicy {
            project_id: project,
            enabled: true,
            priority: 0,
            source: SourceSelection::Immutable {
                object: ObjectId {
                    format: ObjectFormat::Sha1,
                    hex: commit.clone(),
                },
            },
            retention_handle: handle,
            placement: None,
            agent_grants: None,
        });
        targets.push(project);
    }
    Arc::make_mut(&mut e.state.config).profiled_execution = Some(Arc::new(ProfiledConfig {
        revision: 1,
        qualified_runtimes: vec![],
        projects,
        definition_bodies: vec![],
    }));
    e.app = aq_server::build_worker_router(e.state.clone());
    let route = "/api/v1/commands/task.workspace.request";
    // Outer only, params only, both, neither.
    let placements = |params: Value| {
        let op = Uuid::new_v4();
        let mut inner = params.clone();
        inner["operation_id"] = json!(op);
        [
            (Some(op), json!({"operation_id":op,"params":params})),
            (Some(op), json!({"params":inner})),
            (Some(op), json!({"operation_id":op,"params":inner})),
            (None, json!({"params":params})),
        ]
    };
    let mut targets = targets.into_iter();
    for shape in ["source", "service", "batch"] {
        for index in 0..4 {
            let params = match shape {
                "source" => json!({"target_project_id":targets.next().unwrap(),"access":"read"}),
                "service" => json!({"service":"postgres"}),
                _ => {
                    json!({"workspace":[{"target_project_id":targets.next().unwrap(),"access":"read"}]})
                }
            };
            let requested = params["target_project_id"]
                .as_str()
                .or(params["workspace"][0]["target_project_id"].as_str())
                .map(str::to_owned);
            let (op, request) = placements(params)[index].clone();
            let (status, body) = structured(&e, route, &request).await;
            if shape == "service" {
                // Accepted as a request: refused only because no worker
                // provides PostgreSQL in this fixture.
                assert!(
                    matches!(
                        status,
                        StatusCode::CONFLICT | StatusCode::SERVICE_UNAVAILABLE
                    ),
                    "{request}: {status} {body}"
                );
                let reason = if cfg!(feature = "project_environments") {
                    "no live worker"
                } else {
                    "project_environments"
                };
                assert!(
                    body["message"].as_str().unwrap().contains(reason),
                    "{request}: {body}"
                );
            } else {
                assert_eq!(status, StatusCode::OK, "{request}: {body}");
                let requested = json!(requested.unwrap());
                let source = body["sources"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|source| source["target_project_id"] == requested);
                assert_eq!(source.unwrap()["state"], "approved", "{body}");
            }
            if let Some(op) = op {
                // The same request replays its receipt.
                assert_eq!(
                    structured(&e, route, &request).await,
                    (status, body.clone())
                );
                let changed =
                    json!({"operation_id":op,"params":{"service":"postgres","extra":true}});
                assert_eq!(
                    structured(&e, route, &changed).await.0,
                    StatusCode::CONFLICT
                );
                let (status, receipt) = structured(
                    &e,
                    "/api/v1/commands/operation.show",
                    &json!({"params":{"operation_id":op}}),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "{receipt}");
                if shape == "service" {
                    assert_eq!(receipt["refusal"], body);
                } else {
                    assert_eq!(receipt["result"], body);
                }
            }
        }
    }

    // A malformed body names its problem, and the receipt keeps that refusal.
    let target = Uuid::new_v4();
    for (params, problem) in [
        (
            json!({"target_project_id":target,"access":"reed"}),
            "unknown variant `reed`",
        ),
        (
            json!({"target_project_id":target,"access":"read","ref":"main"}),
            "unknown field `ref`",
        ),
        (
            json!({"target_project_id":target}),
            "missing field `access`",
        ),
        (json!({"service":"mysql"}), "unknown variant `mysql`"),
        (
            json!({"service":"postgres","padding":"x".repeat(5000)}),
            "length limit",
        ),
        (
            json!({"workspace":[]}),
            "workspace must name distinct projects",
        ),
        (json!({"workspace":"postgres"}), "invalid type"),
        (json!({"workspace":[null]}), "workspace[0]"),
        (
            json!({"service":"postgres","access":"read"}),
            "`service` cannot be combined",
        ),
        (
            json!({"workspace":[{"service":"postgres","x":1}]}),
            "workspace[0]",
        ),
        (
            json!({"target_project_id":"not-a-uuid","access":"read"}),
            "target_project_id",
        ),
        (
            json!({"target_project_id":target,"access":"read","operation_id":Uuid::new_v4()}),
            "operation_id",
        ),
    ] {
        let operation_id = Uuid::new_v4();
        let request = json!({"operation_id":operation_id,"params":params});
        let (status, refusal) = structured(&e, route, &request).await;
        assert!(status.is_client_error(), "{request}: {status} {refusal}");
        assert!(
            refusal["error"] == "invalid_request" || refusal["code"] == "invalid_request",
            "{request}: {refusal}"
        );
        let message = refusal["message"].as_str().unwrap();
        assert!(message.contains(problem), "{request}: {refusal}");
        let (_, receipt) = structured(
            &e,
            "/api/v1/commands/operation.show",
            &json!({"params":{"operation_id":operation_id}}),
        )
        .await;
        assert_eq!(receipt["state"], "rejected", "{receipt}");
        assert_eq!(receipt["refusal"], refusal);
        assert_eq!(
            structured(&e, route, &request).await,
            (status, refusal.clone())
        );
        let other = json!({"operation_id":operation_id,"params":{"service":"postgres"}});
        assert_eq!(
            structured(&e, route, &other).await.0,
            StatusCode::CONFLICT,
            "a different body with the same operation ID conflicts"
        );
    }

    // Malformed envelopes also retain an operation ID supplied only in params.
    let operation_id = Uuid::new_v4();
    let params = json!({"operation_id":operation_id,"service":"postgres"});
    let malformed = json!({"params":params,"unexpected":true});
    let (status, refusal) = structured(&e, route, &malformed).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refusal}");
    assert_eq!(refusal["code"], "invalid_request");
    assert!(
        refusal["message"]
            .as_str()
            .unwrap()
            .contains("unknown field `unexpected`"),
        "{refusal}"
    );
    let (_, receipt) = structured(
        &e,
        "/api/v1/commands/operation.show",
        &json!({"params":{"operation_id":operation_id}}),
    )
    .await;
    assert_eq!(receipt["refusal"], refusal);
    assert_eq!(structured(&e, route, &malformed).await, (status, refusal));
    let (status, conflict) = structured(&e, route, &json!({"params":params})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{conflict}");
    assert!(
        conflict["message"]
            .as_str()
            .unwrap()
            .contains("operation ID already used"),
        "{conflict}"
    );

    // Before this fix, outer + params operation IDs could retain a refusal.
    // Keep the original params digest so those receipts still replay exactly.
    let operation_id = Uuid::new_v4();
    let mut params = json!({"service":"postgres","operation_id":operation_id});
    params.sort_all_objects();
    let digest = format!("{:x}", Sha256::digest(serde_json::to_vec(&params).unwrap()));
    let legacy = json!({"error":"invalid_request","message":"Invalid workspace request body"});
    let attempt: Uuid = serde_json::from_value(e.binding["attempt_id"].clone()).unwrap();
    sqlx::query("INSERT INTO task_workspace_request_operations(attempt_id,operation_id,request_digest,http_status,response) VALUES($1,$2,$3,422,$4)")
        .bind(attempt).bind(operation_id).bind(digest).bind(&legacy)
        .execute(&e.pool).await.unwrap();
    let request = json!({"operation_id":operation_id,"params":params});
    assert_eq!(
        structured(&e, route, &request).await,
        (StatusCode::UNPROCESSABLE_ENTITY, legacy)
    );
    let changed = json!({"operation_id":operation_id,"params":{"service":"postgres"}});
    assert_eq!(
        structured(&e, route, &changed).await.0,
        StatusCode::CONFLICT
    );

    // Parameters at the top level are not a CommandRequest; say which field.
    let (status, refusal) = structured(
        &e,
        route,
        &json!({"target_project_id":target,"access":"read"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refusal}");
    assert_eq!(refusal["code"], "invalid_request");
    assert!(
        refusal["message"]
            .as_str()
            .unwrap()
            .contains("unknown field `access`"),
        "{refusal}"
    );
    git.abort();
}
