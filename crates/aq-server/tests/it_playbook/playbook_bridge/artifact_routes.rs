use super::{Env, api, protected_factory, pure_artifact, setup, source_url};
use aq_playbook_host::{Limits, model::Artifact};
use aq_server::{build_admin_router_with_playbooks, playbooks::driver::Driver};
use axum::Router;
use serde_json::{Value, json};
use std::sync::Arc;

struct OwnerApi {
    app: Router,
    driver: Arc<Driver>,
    env: Env,
}

impl OwnerApi {
    async fn start() -> Self {
        Self::open(setup().await).await
    }
    async fn open(env: Env) -> Self {
        let driver = Driver::start(
            env.service.clone(),
            Limits::default(),
            protected_factory(source_url(&env)),
        )
        .await
        .unwrap();
        let driver = Arc::new(driver);
        let app = build_admin_router_with_playbooks(env.f.state.clone(), Some(driver.clone()));
        Self { app, driver, env }
    }
    /// Stop the owner and start a new one on the same namespace.
    async fn restart(self) -> Self {
        self.driver.stop().await.unwrap();
        Self::open(self.env).await
    }

    async fn rollback(&self, id: &str, expected_status: u16) -> Value {
        let body = json!({"op_id":id, "grant_id":self.env.grant, "grant_revision":1});
        self.post("bindings/pure/rollback", body, expected_status)
            .await
    }

    async fn current(&self) -> Value {
        let path = "/api/playbooks/bindings/pure";
        let (status, binding) = api(self.app.clone(), "GET", path, true, Value::Null).await;
        assert_eq!(status.as_u16(), 200, "{binding}");
        binding["artifact"].clone()
    }

    /// The namespace's kept rollback artifacts.
    async fn kept(&self) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT artifact FROM playbook_rollback_artifacts WHERE namespace_id=$1 ORDER BY artifact",
        )
        .bind(self.env.service.namespace.namespace_id)
        .fetch_all(&self.env.f.db.pool().await)
        .await
        .unwrap()
    }

    async fn post(&self, path: &str, body: Value, expected_status: u16) -> Value {
        let path = format!("/api/playbooks/{path}");
        let (status, response) = api(self.app.clone(), "POST", &path, true, body).await;
        assert_eq!(status.as_u16(), expected_status, "{path}: {response}");
        response
    }

    async fn install(&self, id: &str, artifact: &Artifact) {
        let checked = self
            .post("artifacts/validate", json!({"artifact": artifact}), 200)
            .await;
        assert_eq!(checked["digest"], artifact.digest);
        let receipt = self
            .post("artifacts", json!({"op_id":id,"artifact":artifact}), 200)
            .await;
        assert_eq!(receipt["artifact"], artifact.digest);
        assert_eq!(receipt["kind"], "install");
    }

    async fn activate(&self, id: &str, artifact: &Artifact) {
        let body = json!({"op_id":id, "artifact":artifact.digest, "grant_id":self.env.grant, "grant_revision":1});
        let receipt = self.post("bindings/pure/activate", body, 200).await;
        assert_eq!(receipt["artifact"], artifact.digest);
        assert_eq!(receipt["kind"], "activate");
    }
}

#[tokio::test]
async fn granted_binding_routes_replay_and_restore_the_prior_artifact() {
    let owner = OwnerApi::start().await;
    let first = pure_artifact();
    let mut content = first.content.clone();
    content.compiler.push_str(" revision two");
    let second = Artifact::seal(content).unwrap();
    owner.install("install-first", &first).await;
    owner.install("install-second", &second).await;
    owner.activate("activate-first", &first).await;
    owner.activate("activate-second", &second).await;

    let rollback = json!({"op_id":"restore-first", "grant_id":owner.env.grant, "grant_revision":1});
    let restored = owner
        .post("bindings/pure/rollback", rollback.clone(), 200)
        .await;
    assert_eq!(restored["artifact"], first.digest);
    assert_eq!(restored["previous"], second.digest);
    assert_eq!(restored["kind"], "rollback");
    let replay = owner.post("bindings/pure/rollback", rollback, 200).await;
    assert_eq!(replay["duplicate"], true);
    assert_eq!(replay["artifact"], first.digest);
    owner.driver.stop().await.unwrap();
}

#[tokio::test]
async fn coding_default_route_retains_strict_input_and_policy_refusals() {
    let owner = OwnerApi::start().await;
    let mut request = json!({
        "op_id":"coding", "grant_id":owner.env.grant, "grant_revision":1,
        "policy":{"implementer_family":"one","reviewer_family":"two","checks":[],"max_repairs":99}
    });
    let invalid = owner.post("coding/default", request.clone(), 400).await;
    assert_eq!(invalid["disposition"], "refused");
    request["unexpected"] = true.into();
    owner.post("coding/default", request, 422).await;
    owner.driver.stop().await.unwrap();
}

/// Revision `i` of the pure fixture: one source, distinct digests.
fn revision(i: usize) -> Artifact {
    let mut content = pure_artifact().content;
    content
        .compiler
        .push_str(&format!(" deep rollback revision {i}"));
    Artifact::seal(content).unwrap()
}

/// Six activations of one source through the owner API. The engine's
/// rollback window keeps the newest four, so the two oldest are disposed of.
/// Four consecutive rollbacks (two of them concurrent, one raced by its own
/// retry, one after an owner restart) reach the fifth-newest, which is
/// installed again from its kept bytes. A target whose bytes are gone is
/// refused with the binding and stack intact, until it is installed again.
#[tokio::test]
async fn deep_binding_rollback_restores_disposed_targets() {
    let owner = OwnerApi::start().await;
    let v: Vec<Artifact> = (0..6).map(revision).collect();
    for (i, artifact) in v.iter().enumerate() {
        owner.install(&format!("install-{i}"), artifact).await;
        owner.activate(&format!("activate-{i}"), artifact).await;
    }
    let mut every: Vec<String> = v.iter().map(|a| a.digest.clone()).collect();
    every.sort();
    assert_eq!(owner.kept().await, every);
    // Disposed of: a plain activation of v1 (no reinstall) fails.
    let body = json!({"op_id":"activate-disposed", "artifact":v[1].digest, "grant_id":owner.env.grant, "grant_revision":1});
    owner.post("bindings/pure/activate", body, 503).await;

    // Two concurrent rollbacks serialize on the binding: v4, then v3.
    let (first, second) = tokio::join!(owner.rollback("r1", 200), owner.rollback("r2", 200));
    let mut got = [first["artifact"].clone(), second["artifact"].clone()];
    got.sort_by_key(|v| v.to_string());
    let mut want = [json!(v[4].digest), json!(v[3].digest)];
    want.sort_by_key(|v| v.to_string());
    assert_eq!(got, want);
    assert_eq!(owner.current().await, v[3].digest);

    // A restart keeps the recorded stack and the kept bytes.
    let owner = owner.restart().await;
    let third = owner.rollback("r3", 200).await;
    assert_eq!(third["artifact"], v[2].digest);
    assert_eq!(third["previous"], v[3].digest);

    // The fourth consecutive rollback, raced by its own retry, restores the
    // disposed v1 exactly once.
    let (a, b) = tokio::join!(owner.rollback("r4", 200), owner.rollback("r4", 200));
    assert_eq!(
        (&a["artifact"], &b["artifact"]),
        (&json!(v[1].digest), &json!(v[1].digest))
    );
    assert_eq!(
        (&a["previous"], &b["previous"]),
        (&json!(v[2].digest), &json!(v[2].digest))
    );
    let duplicates = [&a, &b].iter().filter(|r| r["duplicate"] == true).count();
    assert_eq!(duplicates, 1);
    assert_eq!(owner.current().await, v[1].digest);
    let replay = owner.rollback("r1", 200).await;
    assert_eq!(
        (&replay["artifact"], &replay["duplicate"]),
        (&first["artifact"], &json!(true))
    );
    assert_eq!(owner.current().await, v[1].digest);
    // Popped entries are forgotten; the remaining stack is kept.
    let mut stack = vec![v[0].digest.clone(), v[1].digest.clone()];
    stack.sort();
    assert_eq!(owner.kept().await, stack);

    // History without bytes (an older server's) whose target is disposed of.
    sqlx::query("DELETE FROM playbook_rollback_artifacts WHERE namespace_id=$1 AND artifact=$2")
        .bind(owner.env.service.namespace.namespace_id)
        .bind(&v[0].digest)
        .execute(&owner.env.f.db.pool().await)
        .await
        .unwrap();
    let refused = owner.rollback("r5", 409).await;
    assert_eq!(refused["code"], "playbook_rollback_target_unavailable");
    assert_eq!(refused["artifact"], v[0].digest);
    assert!(
        refused["message"]
            .as_str()
            .unwrap()
            .contains("Install that artifact again")
    );
    assert_eq!(owner.current().await, v[1].digest);
    // Recovery as the refusal explains; the stack was left intact.
    owner.install("reinstall-0", &v[0]).await;
    let back = owner.rollback("r5", 200).await;
    assert_eq!(
        (&back["artifact"], &back["previous"]),
        (&json!(v[0].digest), &json!(v[1].digest))
    );
    assert_eq!(owner.current().await, v[0].digest);
    owner.driver.stop().await.unwrap();
}
