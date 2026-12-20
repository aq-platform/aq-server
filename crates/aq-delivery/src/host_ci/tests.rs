use super::*;
use crate::{
    external_merge::tests::{Repo, run},
    reviewed_revision::{OverlapChecks, observe_overlap},
};
use serde_json::json;

struct Fixture {
    repo: Repo,
    base: String,
    identity: Identity,
    main: MainSync,
    tree: String,
    watcher: Watcher,
    key: [u8; 32],
    body: Value,
}

const NOW: i64 = 10_000;

impl Fixture {
    fn new() -> Self {
        let repo = Repo::new();
        let base = repo.write("f", "base\n").commit();
        let head = repo.write("f", "retained\n").commit();
        let main = MainSync {
            schema_version: 1,
            project_id: Uuid::new_v4(),
            repository_id: Uuid::new_v4(),
            binding_generation: 2,
            reference: "refs/heads/main".into(),
            head: repo.write("f", "retained and reviewed\n").commit(),
            retention_handle: Uuid::new_v4(),
            synced_at_ms: NOW as u64,
        };
        let tree = run(repo.path(), &["rev-parse", "HEAD^{tree}"]);
        let identity = Identity {
            project_id: main.project_id,
            repository_id: main.repository_id,
            binding_generation: main.binding_generation,
            task_id: Uuid::new_v4(),
            attempt_id: Uuid::new_v4(),
            report_id: Uuid::new_v4(),
            revision: "report-revision".into(),
            head,
            checkpoint: None,
            pin_candidate: None,
        };
        let watcher = Watcher {
            required_suite: "required-ci-v1".into(),
            max_age_seconds: 5,
            receipt_file: repo.path().join("receipt"),
            key_file: repo.path().join("watcher-key"),
        };
        let key = rand::random::<[u8; 32]>();
        std::fs::write(&watcher.key_file, key).unwrap();
        let body = json!({"schema_version":1,"project_id":main.project_id,
            "repository_id":main.repository_id,"binding_generation":main.binding_generation,
            "commit":main.head,"tree":tree,"suite":watcher.required_suite,"completed_at_ms":NOW,
            "steps":{"tests":{"exit_code":0,"log_sha256":"a".repeat(64)}}});
        Self {
            repo,
            base,
            identity,
            main,
            tree,
            watcher,
            key,
            body,
        }
    }

    fn write(&self, body: &Value, key: &[u8]) {
        let mut mac = Hmac::<Sha256>::new_from_slice(key).unwrap();
        mac.update(DOMAIN);
        mac.update(&aq_agent_api::canonical(body).unwrap());
        let wire = json!({"receipt":body,"mac":hex::encode(mac.finalize().into_bytes())});
        std::fs::write(&self.watcher.receipt_file, wire.to_string()).unwrap();
    }

    async fn verify(&self) -> Result<VerifiedReceipt> {
        self.watcher.observe(&self.main, &self.tree, NOW).await
    }
}

#[tokio::test]
async fn host_ci_requires_authentic_fresh_exact_scope_commit_tree_and_suite() {
    let fixture = Fixture::new();
    assert!(matches!(
        fixture.verify().await,
        Err(DeliveryError::InvalidInput(
            "host CI receipt is missing or unreadable"
        ))
    ));
    fixture.write(&fixture.body, Uuid::new_v4().as_bytes());
    assert!(matches!(
        fixture.verify().await,
        Err(DeliveryError::InvalidInput(
            "host CI receipt is unauthenticated"
        ))
    ));
    for (field, bad) in [
        ("project_id", json!(Uuid::new_v4())),
        ("repository_id", json!(Uuid::new_v4())),
        ("binding_generation", json!(1)),
        ("commit", json!("b".repeat(40))),
        ("tree", json!("c".repeat(40))),
        ("suite", json!("optional-ci")),
        ("completed_at_ms", json!(NOW - 5000)),
        (
            "steps",
            json!({"tests":{"exit_code":1,"log_sha256":"b".repeat(64)}}),
        ),
    ] {
        let mut body = fixture.body.clone();
        body[field] = bad;
        fixture.write(&body, &fixture.key);
        assert!(fixture.verify().await.is_err(), "{field}");
    }
    fixture.write(&fixture.body, &fixture.key);
    assert!(fixture.verify().await.is_ok());
}

#[tokio::test]
async fn observe_overlap_binds_verified_host_ci_to_the_reviewed_revision() {
    let fixture = Fixture::new();
    fixture.write(&fixture.body, &fixture.key);
    let verified = fixture.verify().await.unwrap();
    let observe = |id| {
        observe_overlap(
            OverlapChecks::HostCi(&verified),
            id,
            &fixture.base,
            &fixture.main.head,
            &fixture.repo,
        )
    };
    let observed = observe(&fixture.identity).await.unwrap();
    assert_eq!(
        observed.evidence["required_checks"],
        json!([fixture.watcher.required_suite])
    );
    assert_eq!(
        observed.evidence["host_ci_receipt"]["receipt"],
        fixture.body
    );
    assert_eq!(observed.evidence["overlaps"][0]["path"], "f");
    let mut wrong = fixture.identity.clone();
    wrong.binding_generation += 1;
    assert!(matches!(
        observe(&wrong).await,
        Err(DeliveryError::InvalidInput(
            "host CI receipt does not match the reviewed revision"
        ))
    ));
}
