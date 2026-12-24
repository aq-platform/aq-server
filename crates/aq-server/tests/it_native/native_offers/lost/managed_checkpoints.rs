//! The upload and successor use the mounted server routes and PostgreSQL.
//! The native fixture's command peer imports each bundle into a real bare Git repository.
use super::{Case, assert_released, native_offer, offers, revoke, running_started};
use aq_admission::transport::Register;
use aq_delivery::source_transport::GitManifest;
use aq_server::{profiled_execution::registration, store::NewNode, tokens, worker_api};
use aq_worker_protocol::{AttemptRef, NodeIdentity, SourceBinding, SourceRole, TransferManifest};
use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{path::Path, sync::Arc};
use tower::ServiceExt;
use uuid::Uuid;

async fn git(path: &Path, args: &[&str]) -> String {
    let out = tokio::process::Command::new("git")
        .current_dir(path)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.test")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.test")
        .output()
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

async fn json_request(c: &Case, token: &str, route: &str, body: &Value) -> (StatusCode, Value) {
    let response = native_offer::post(
        &c.env.env.state,
        token,
        route,
        serde_json::to_vec(body).unwrap(),
    )
    .await;
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap())
}

struct Upload {
    begin: Value,
    finalize: Value,
    manifest: Vec<u8>,
    bundle: Vec<u8>,
    transfer: Uuid,
    reference: String,
    head: String,
}

impl Upload {
    async fn new(c: &Case, worker: &Path, attempt: Uuid, sequence: i64) -> Self {
        let (source, binding): (Value, Value) = sqlx::query_as(
            "SELECT source_binding,launch_binding FROM profiled_launches WHERE attempt_id=$1",
        )
        .bind(attempt)
        .fetch_one(&c.env.env.pool)
        .await
        .unwrap();
        let source: SourceBinding = serde_json::from_value(source).unwrap();
        let binding: aq_admission::LaunchBinding = serde_json::from_value(binding).unwrap();
        let aq_session_protocol::SessionIdentity::Remote { session_id, .. } = binding.session
        else {
            panic!("expected a remote launch")
        };
        let identity = NodeIdentity {
            node_id: c.request.identity.node_id,
            boot_id: c.request.identity.boot_id,
        };
        let artifact = Uuid::new_v4();
        let transfer = Uuid::new_v4();
        let reference = format!("refs/aq-git/transfers/{artifact}");
        let head = git(worker, &["rev-parse", "HEAD"]).await;
        git(worker, &["update-ref", &reference, &head]).await;
        let path = format!("{artifact}.bundle");
        git(
            worker,
            &[
                "bundle",
                "create",
                &path,
                &reference,
                &format!("^{}", source.base.hex),
            ],
        )
        .await;
        let bundle = std::fs::read(worker.join(path)).unwrap();
        let checkpoint = aq_worker_protocol::ObjectId {
            algorithm: aq_worker_protocol::ObjectAlgorithm::Sha1,
            hex: head.clone(),
        };
        let bundle_digest = hex::encode(Sha256::digest(&bundle));
        let manifest = serde_json::to_vec(&GitManifest {
            format_version: 1,
            repository_id: source.repository_id.to_string(),
            repository_identity: source.logical_identity.clone(),
            binding_generation: source.binding_generation,
            transfer_id: artifact.to_string(),
            object_format: "sha1".to_owned(),
            base: source.base.clone(),
            source: checkpoint.clone(),
            prerequisites: vec![source.base.clone()],
            bundle_size: bundle.len() as u64,
            bundle_sha256: Some(bundle_digest.clone()),
            producer_installation_id: Uuid::new_v4().to_string(),
            reference_only: false,
            caller_correlation: Value::Null,
        })
        .unwrap();
        let envelope = TransferManifest {
            transfer_id: transfer,
            role: SourceRole::Checkpoint,
            attempt: AttemptRef {
                attempt_id: attempt,
                session_id,
                generation: binding.assignment_generation,
            },
            resolved_spec_digest: binding.execution_spec_digest.as_str().to_owned(),
            source,
            checkpoint,
            artifact_id: artifact,
            manifest_digest: hex::encode(Sha256::digest(&manifest)),
            bundle_digest: Some(bundle_digest),
            manifest_bytes: manifest.len() as u64,
            bundle_bytes: bundle.len() as u64,
        };
        Self {
            begin: json!({"identity":identity,"operation_id":Uuid::new_v4(),
                "manifest":envelope,"checkpoint_sequence":sequence}),
            finalize: json!({"identity":identity,"operation_id":Uuid::new_v4(),"transfer_id":transfer}),
            manifest,
            bundle,
            transfer,
            reference,
            head,
        }
    }

    async fn stage(&self, c: &Case, corrupt: bool) {
        let token = &c.env.env.credential;
        let (status, out) =
            json_request(c, token, "/v1/execution/sources/begin", &self.begin).await;
        assert_eq!(status, StatusCode::OK, "{out}");
        let replay = json_request(c, token, "/v1/execution/sources/begin", &self.begin).await;
        assert_eq!(replay, (status, out));
        let mut bundle = self.bundle.clone();
        if corrupt {
            bundle[0] ^= 1;
        }
        let app = aq_server::build_worker_router(c.env.env.state.clone());
        for (file, bytes) in [("manifest", self.manifest.clone()), ("bundle", bundle)] {
            let operation = Uuid::new_v4();
            let digest = hex::encode(Sha256::digest(&bytes));
            let response = app.clone().oneshot(
                Request::put(format!(
                    "/v1/execution/sources/{}/{file}?operation_id={operation}&offset=0&digest={digest}",
                    self.transfer,
                ))
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/octet-stream")
                .body(Body::from(bytes))
                .unwrap(),
            ).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        }
    }

    async fn finish(&self, c: &Case) -> (StatusCode, Value) {
        json_request(
            c,
            &c.env.env.credential,
            "/v1/execution/sources/finalize",
            &self.finalize,
        )
        .await
    }
}

async fn enroll_successor(c: &Case) -> (Uuid, String) {
    let env = &c.env.env;
    let key = tokens::new_node_credential();
    let now = (env.state.clock)();
    let code = Uuid::new_v4().to_string();
    env.state
        .store
        .create_enrollment(&code, c.env.actor, now, now + chrono::Duration::minutes(5))
        .await
        .unwrap();
    let node = env
        .state
        .store
        .redeem_enrollment(
            &code,
            NewNode {
                name: "checkpoint successor".into(),
                credential_hash: tokens::verifier(&key),
                worker_version: "0.1.0".into(),
                protocol_version: 1,
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
    (node.id, key)
}

async fn switch_node(c: &mut Case, node: Uuid, key: String) {
    let env = &mut c.env.env;
    let original = env.node;
    let raw: Value = sqlx::query_scalar(
        "SELECT state#>'{native,request}' FROM execution_nodes WHERE node_id=$1",
    )
    .bind(original)
    .fetch_one(&env.pool)
    .await
    .unwrap();
    let mut register: Register = serde_json::from_value(raw).unwrap();
    register.identity.node_id = node;
    register.identity.boot_id = Uuid::new_v4();
    register.operation_id = Uuid::new_v4();
    let config = Arc::make_mut(&mut env.state.config);
    config
        .projects
        .worker_groups
        .get_mut("engineering")
        .unwrap()
        .push(node);
    let mut registry = config.intelligence.as_ref().unwrap().config.clone();
    registry.revision += 1;
    for credential in &mut registry.credentials {
        if credential.allowed_node_ids.contains(&original) {
            credential.allowed_node_ids.push(node);
        }
    }
    config.intelligence = Some(Arc::new(registry.load().unwrap()));
    let (status, body) = crate::common::selection::call(
        &aq_server::build_admin_router(env.state.clone()),
        "/api/intelligence/register",
        Some(json!({})),
        "owner@localhost",
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let mut headers = axum::http::HeaderMap::new();
    headers.insert("authorization", format!("Bearer {key}").parse().unwrap());
    let auth = worker_api::authenticate_context(&env.state, &headers)
        .await
        .unwrap();
    registration::register_slots(&env.state, &auth, &register, Some(1))
        .await
        .unwrap();
    sqlx::query("UPDATE nodes SET last_seen_at=$2 WHERE id=$1")
        .bind(node)
        .bind((env.state.clock)())
        .execute(&env.pool)
        .await
        .unwrap();
    let mut snapshot = c.env.input.node.clone();
    snapshot.target = aq_selection::ExecutionTarget::Worker {
        node_id: node,
        boot_id: register.identity.boot_id,
    };
    sqlx::query(
        "INSERT INTO intelligence_node_snapshots(node_id,boot_id,sequence,revision,snapshot)
                 VALUES($1,$2,1,1,$3)",
    )
    .bind(node)
    .bind(register.identity.boot_id)
    .bind(json!(snapshot))
    .execute(&env.pool)
    .await
    .unwrap();
    env.node = node;
    env.credential = key;
    c.request.identity = register.identity;
}

async fn poll_for_offer(c: &Case) -> aq_admission::startup::NativeOffer {
    let task = c.env.lineage.task_id;
    let polled = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        native_offer::poll_offered(c),
    )
    .await;
    let Ok((status, body)) = polled else {
        let refusal = aq_role_settings::refusals::shown(&c.env.env.pool, task).await;
        panic!("no offer for {task}: {refusal:?}");
    };
    assert_eq!(status, 200, "{body}");
    let offer = offers(&body).remove(0);
    assert_eq!(offer.offered.offer.manifest.bindings.task_id, task);
    offer
}

#[tokio::test]
async fn revoked_managed_attempt_resumes_the_latest_confirmed_checkpoint_on_another_node() {
    let mut c = native_offer::setup().await;
    let worker = tempfile::tempdir().unwrap();
    git(worker.path(), &["init", "--initial-branch=main"]).await;
    git(
        worker.path(),
        &["commit", "--allow-empty", "-m", "launch base"],
    )
    .await;
    let base = git(worker.path(), &["rev-parse", "HEAD"]).await;
    let runtime = c.env.env.state.source_retention.as_ref().unwrap();
    let repos = runtime.config.git_root.join("git-http-repositories");
    std::fs::create_dir_all(&repos).unwrap();
    let repo = c.env.frozen.project.binding.repository_id.to_string();
    git(
        &repos,
        &["clone", "--bare", worker.path().to_str().unwrap(), &repo],
    )
    .await;
    let central = repos.join(repo);
    c.pin_source(base.clone()).await;
    let first = poll_for_offer(&c).await;
    let start = running_started(&mut c, &first).await;
    let attempt = start.binding.attempt_id;
    std::fs::write(worker.path().join("checkpoint.txt"), "first change\n").unwrap();
    git(worker.path(), &["add", "checkpoint.txt"]).await;
    git(worker.path(), &["commit", "-m", "first checkpoint"]).await;
    let first = Upload::new(&c, worker.path(), attempt, 1).await;
    std::fs::write(worker.path().join("checkpoint.txt"), "latest change\n").unwrap();
    git(worker.path(), &["commit", "-am", "latest checkpoint"]).await;
    let latest = Upload::new(&c, worker.path(), attempt, 2).await;

    // Finishing an older upload after a newer one does not change creation order.
    for checkpoint in [&latest, &first] {
        checkpoint.stage(&c, false).await;
        let (status, out) = checkpoint.finish(&c).await;
        assert_eq!(status, StatusCode::OK, "{out}");
        assert_eq!(out["receipt"]["source"]["hex"], checkpoint.head);
        assert_eq!(checkpoint.finish(&c).await, (status, out));
        assert_eq!(
            git(&central, &["rev-parse", &checkpoint.reference]).await,
            checkpoint.head
        );
    }
    assert_eq!(
        git(
            &central,
            &["show", &format!("{}:checkpoint.txt", latest.reference)]
        )
        .await,
        "latest change"
    );

    let corrupt = Upload::new(&c, worker.path(), attempt, 3).await;
    corrupt.stage(&c, true).await;
    assert_eq!(corrupt.finish(&c).await.0, StatusCode::CONFLICT);
    let pending = Upload::new(&c, worker.path(), attempt, 4).await;
    let (new_node, key) = enroll_successor(&c).await;
    let mut wrong_node = pending.begin.clone();
    wrong_node["identity"]["node_id"] = json!(new_node);
    assert_eq!(
        json_request(&c, &key, "/v1/execution/sources/begin", &wrong_node)
            .await
            .0,
        StatusCode::FORBIDDEN,
    );
    pending.stage(&c, false).await;
    let confirmed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM source_transfers WHERE attempt_id=$1 AND state='retained'
         AND receipt IS NOT NULL AND central_receipt IS NOT NULL",
    )
    .bind(attempt)
    .fetch_one(&c.env.env.pool)
    .await
    .unwrap();
    assert_eq!(confirmed, 2);
    let running: bool = sqlx::query_scalar(
        "SELECT a.holds_task AND h.state#>>'{stop,kind}'='running'
         FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id) WHERE a.attempt_id=$1",
    ).bind(attempt).fetch_one(&c.env.env.pool).await.unwrap();
    assert!(running);

    worker.close().unwrap();
    assert_eq!(revoke(&c).await, 1);
    assert_released(&c, attempt).await;
    assert_eq!(pending.finish(&c).await.0, StatusCode::UNAUTHORIZED);
    switch_node(&mut c, new_node, key).await;
    let next = poll_for_offer(&c).await;
    let successor = next.offered.lifecycle_binding.attempt_id;
    let (node, admitted, handle): (Uuid, String, Uuid) = sqlx::query_as(
        "SELECT a.node_id,l.source_binding#>>'{base,hex}',
                (convert_from(e.request_bytes,'UTF8')::jsonb->>'source_retention_handle')::uuid
         FROM execution_attempts a JOIN profiled_launches l USING(attempt_id)
         JOIN profiled_launch_source_exports x USING(attempt_id)
         JOIN profiled_source_exports e USING(operation_id)
         WHERE a.attempt_id=$1",
    )
    .bind(successor)
    .fetch_one(&c.env.env.pool)
    .await
    .unwrap();
    assert_eq!(node, new_node);
    assert_ne!(admitted, base);
    assert_eq!(admitted, latest.head);
    assert_eq!(handle.to_string(), latest.begin["manifest"]["artifact_id"]);
    assert_eq!(
        running_started(&mut c, &next).await.binding.attempt_id,
        successor
    );
}
