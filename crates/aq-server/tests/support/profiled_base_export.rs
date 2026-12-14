use super::super::*;
use crate::{
    profiled_execution::source_exports::synthetic_reserved_export,
    source_retention::SourceRetentionConfig,
};
use std::{fs, path::PathBuf};

pub(super) struct Fixture {
    _dir: tempfile::TempDir,
    pub(super) root: PathBuf,
    pub(super) artifact: PathBuf,
    pub(super) token: ReservedExport,
    pub(super) response: Value,
    pub(super) retention: Value,
}
pub(super) fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("git");
    let request = Request {
        schema_version: 1,
        operation_id: Uuid::new_v4(),
        project_id: Uuid::new_v4(),
        project_revision: 1,
        repository_id: Uuid::new_v4(),
        logical_identity: "source-fixture".into(),
        binding_generation: 1,
        base: aq_worker_protocol::ObjectId {
            algorithm: aq_worker_protocol::ObjectAlgorithm::Sha1,
            hex: "a".repeat(40),
        },
        source_retention_handle: Uuid::new_v4(),
        source_observation: aq_admission::ArtifactRef {
            id: aq_admission::Text::new("source-observation").unwrap(),
            version: aq_admission::Text::new("1").unwrap(),
            digest: Digest::of(b"observation"),
        },
    };
    let artifact = root
        .join("artifacts")
        .join(request.operation_id.to_string());
    fs::create_dir_all(&artifact).unwrap();
    let producer = Uuid::new_v4();
    fs::write(
        root.join("format.json"),
        json!({"format_version":1,"installation_id":producer}).to_string(),
    )
    .unwrap();
    let bundle = b"synthetic bundle bytes, not a real Git export";
    fs::write(artifact.join("objects.bundle"), bundle).unwrap();
    let manifest = json!({"format_version":1,"repository_id":request.repository_id,"repository_identity":request.logical_identity,"binding_generation":1,"transfer_id":request.operation_id,"object_format":"sha1","base":request.base,"source":request.base,"prerequisites":[],"bundle_size":bundle.len(),"bundle_sha256":Digest::of(bundle),"producer_installation_id":producer,"reference_only":false,"caller_correlation":correlation(&request)});
    fs::write(
        artifact.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
    let response = json!({"artifact_handle":request.operation_id,"retention_handle":request.operation_id,"manifest":manifest});
    let retention = json!({"version":1,"id":request.operation_id,"repository_id":request.repository_id,"binding_generation":1,"generation":1,"resource":"transfer","refs":[{"name":format!("refs/aq-git/transfers/{}",request.operation_id),"oid":request.base.hex}],"state":"active","dependencies":[],"release_operation":null,"release_reason":null});
    Fixture {
        _dir: dir,
        root,
        artifact,
        token: synthetic_reserved_export(request, 2_097_152).unwrap(),
        response,
        retention,
    }
}
pub(super) fn fact(f: &Fixture) -> VerifiedExport {
    let v = read_files(&f.root, f.token.request(), &f.response, 4096).unwrap();
    VerifiedExport {
        schema_version: 1,
        request_digest: f.token.request_digest().clone(),
        export_operation_id: f.token.request().operation_id,
        manifest_json: v.0,
        manifest_digest: v.1,
        bundle_bytes: v.2,
        bundle_digest: v.3,
        producer_installation_id: v.4,
        export_response: f.response.clone(),
        retention_inspection: f.retention.clone(),
        observed_at_ms: 1000,
        expires_at_ms: 31000,
    }
}
pub(super) fn runtime_for(f: &Fixture) -> Runtime {
    Runtime::new(SourceRetentionConfig {
        keep_per_task: 2,
        max_age: 30 * 86400,
        staging_root: f._dir.path().join("staging"),
        git_root: f.root.clone(),
        git_socket: f._dir.path().join("git.sock"),
        bulk_concurrency: 2,
        incomplete_ttl_secs: 60,
        git_deadline_ms: 30_000,
    })
    .unwrap()
}
