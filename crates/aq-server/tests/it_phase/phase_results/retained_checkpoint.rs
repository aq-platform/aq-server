use aq_admission::execution_spec::ProfiledExecutionSpec;
use aq_worker_protocol::{
    AttemptRef, CentralRetentionReceipt, ObjectAlgorithm, ObjectId, SourceBinding, SourceRole,
    TransferManifest,
};
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use tower::ServiceExt;

struct CheckpointReport {
    spec: ProfiledExecutionSpec,
    manifest: TransferManifest,
    receipt: CentralRetentionReceipt,
}

impl CheckpointReport {
    async fn prepare(pool: &sqlx::PgPool, report: &mut ResultReport) -> Self {
        let attempt = report.binding.attempt_id;
        let spec: sqlx::types::Json<ProfiledExecutionSpec> =
            sqlx::query_scalar("SELECT execution_spec FROM profiled_launches WHERE attempt_id=$1")
                .bind(attempt)
                .fetch_one(pool)
                .await
                .unwrap();
        let spec = spec.0;
        let source = &spec.source;
        let task_ref = aq_delivery::commands::task_branch(spec.task.task_id);
        sqlx::query("INSERT INTO delivery_git_grants(attempt_id,repository_id,base,task_ref) VALUES($1,$2,$3,$4)")
            .bind(attempt).bind(source.repository_id).bind(&source.resolved_object.hex).bind(task_ref)
            .execute(pool).await.unwrap();
        let SessionIdentity::Remote { session_id, .. } = report.binding.session else {
            unreachable!()
        };
        let object = |hex| ObjectId {
            algorithm: ObjectAlgorithm::Sha1,
            hex,
        };
        let manifest = TransferManifest {
            transfer_id: Uuid::new_v4(),
            role: SourceRole::Checkpoint,
            checkpoint: object("b".repeat(40)),
            attempt: AttemptRef {
                attempt_id: attempt,
                session_id,
                generation: report.binding.assignment_generation,
            },
            resolved_spec_digest: report.binding.execution_spec_digest.as_str().into(),
            source: SourceBinding {
                repository_id: source.repository_id,
                binding_generation: source.repository_binding_generation,
                logical_identity: "fixture".into(),
                base: object(source.resolved_object.hex.clone()),
            },
            artifact_id: Uuid::new_v4(),
            manifest_digest: "c".repeat(64),
            bundle_digest: None,
            manifest_bytes: 1,
            bundle_bytes: 0,
        };
        let receipt = CentralRetentionReceipt {
            receipt_id: Uuid::new_v4(),
            transfer_id: manifest.transfer_id,
            repository_id: source.repository_id,
            binding_generation: source.repository_binding_generation,
            source: manifest.checkpoint.clone(),
            retention_handle: manifest.artifact_id,
            manifest_digest: "d".repeat(64),
        };
        report.source_receipt_ids = vec![Uuid::new_v4(), receipt.receipt_id];
        Self {
            spec,
            manifest,
            receipt,
        }
    }

    async fn confirm_import(&self, pool: &sqlx::PgPool, node_id: Uuid) {
        let m = &self.manifest;
        let r = &self.receipt;
        let ack = json!({
            "receiver_installation_id": Uuid::new_v4(), "repository_id": r.repository_id,
            "binding_generation": r.binding_generation, "transfer_id": m.artifact_id,
            "retention_handle": m.artifact_id, "manifest_digest": r.manifest_digest,
            "source": r.source, "retention_state": "active", "historical": false,
        });
        sqlx::query("INSERT INTO source_transfers(transfer_id,attempt_id,node_id,repository_id,artifact_id,import_operation_id,manifest,state,receipt,central_receipt) VALUES($1,$2,$3,$4,$5,$6,$7,'retained',$8,$9)")
            .bind(m.transfer_id).bind(m.attempt.attempt_id).bind(node_id).bind(r.repository_id)
            .bind(m.artifact_id).bind(r.receipt_id).bind(json!(m)).bind(json!(r)).bind(ack)
            .execute(pool).await.unwrap();
    }

    async fn assert_bound(&self, pool: &sqlx::PgPool, report: &ResultReport, revision: &str) {
        let result = aq_delivery::retained_publication::identity(
            &mut pool.acquire().await.unwrap(),
            self.spec.lifecycle.project_id,
            report.report_id,
            revision,
            self.receipt.repository_id,
        )
        .await
        .unwrap();
        assert_eq!(result.attempt_id, report.binding.attempt_id);
        assert_eq!(result.head, self.receipt.source.hex);
        let checkpoint = result.checkpoint.unwrap();
        assert_eq!(checkpoint.receipt_id, self.receipt.receipt_id);
        assert_eq!(checkpoint.retention_handle, self.receipt.retention_handle);
        let facts: Value =
            sqlx::query_scalar("SELECT facts FROM delivery_result_facts WHERE report_id=$1")
                .bind(report.report_id)
                .fetch_one(pool)
                .await
                .unwrap();
        assert_eq!(
            facts["source"]["operation_id"],
            json!(self.receipt.receipt_id)
        );
        assert_eq!(facts["source"]["checkpoint"], json!(result.head));
        assert_eq!(facts["source"]["changed"], true);
        let work = aq_delivery::result_work::recorded(pool, report.report_id)
            .await
            .unwrap();
        assert_eq!(work.checkpoint, Some(checkpoint));
        assert!(
            aq_delivery::git_grant::pushed_of(pool, report.report_id)
                .await
                .unwrap()
                .is_none()
        );
    }
}

#[tokio::test]
async fn report_with_central_receipt_records_retained_result() {
    let (f, mut report) = Box::pin(ready()).await;
    let env = &f.c.env.env;
    let checkpoint = CheckpointReport::prepare(&env.pool, &mut report).await;
    checkpoint
        .confirm_import(&env.pool, report.identity.node_id)
        .await;
    let auth = terminal::auth(&f).await;
    let headers = axum::http::HeaderMap::new();
    let receipt = on_heap(|| results::record_pushed(&env.state, &auth, &report, &headers))
        .await
        .unwrap();
    let duplicate = on_heap(|| results::record_pushed(&env.state, &auth, &report, &headers))
        .await
        .unwrap();
    assert_eq!(json!(receipt), json!(duplicate));
    checkpoint
        .assert_bound(&env.pool, &report, receipt.report_digest.as_str())
        .await;
}

async fn redispatch(app: axum::Router, params: &Value) -> (StatusCode, Value) {
    let response = app
        .oneshot(
            Request::post("/api/v1/commands/result.publication.redispatch")
                .header("x-aq-dev-email", "owner@localhost")
                .header("x-aq-request", "1")
                .header("content-type", "application/json")
                .body(Body::from(json!({"params":params}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    (
        status,
        serde_json::from_slice(&to_bytes(response.into_body(), 262144).await.unwrap()).unwrap(),
    )
}

#[tokio::test]
async fn redispatch_repairs_missing_retained_result_from_recorded_receipt() {
    let (f, mut report) = Box::pin(ready()).await;
    let env = &f.c.env.env;
    let checkpoint = CheckpointReport::prepare(&env.pool, &mut report).await;
    let auth = terminal::auth(&f).await;
    let receipt = on_heap(|| results::record(&env.state, &auth, &report))
        .await
        .unwrap();
    let revision = receipt.report_digest.as_str();
    let app = aq_server::build_admin_router(env.state.clone());
    let operation = Uuid::new_v4();
    let params = json!({
        "project_id": checkpoint.spec.lifecycle.project_id, "report_id": report.report_id,
        "revision": revision, "repository_id": checkpoint.receipt.repository_id, "operation_id": operation,
    });
    let (status, refusal) = redispatch(app.clone(), &params).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refusal}");
    checkpoint
        .confirm_import(&env.pool, report.identity.node_id)
        .await;
    let missing = aq_delivery::retained_publication::identity(
        &mut env.pool.acquire().await.unwrap(),
        checkpoint.spec.lifecycle.project_id,
        report.report_id,
        revision,
        checkpoint.receipt.repository_id,
    )
    .await;
    assert!(matches!(
        missing,
        Err(aq_delivery::DeliveryError::InvalidInput(
            aq_delivery::retained_publication::MISSING_RESULT
        ))
    ));
    let (status, queued) = redispatch(app.clone(), &params).await;
    assert_eq!(status, StatusCode::OK, "{queued}");
    assert_eq!(queued["state"], "queued");
    assert_eq!(queued["operation_id"], json!(operation));
    assert!(queued["publication_operation_id"].is_null());
    assert_eq!(redispatch(app, &params).await, (StatusCode::OK, queued));
    checkpoint.assert_bound(&env.pool, &report, revision).await;
    let reports: i64 =
        sqlx::query_scalar("SELECT count(*) FROM profiled_result_reports WHERE attempt_id=$1")
            .bind(report.binding.attempt_id)
            .fetch_one(&env.pool)
            .await
            .unwrap();
    assert_eq!(reports, 1);
}
