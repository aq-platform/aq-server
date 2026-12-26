//! Owner-approved refresh of an approved read share (task c6ad6b3c): the
//! reapproval re-pins the share to the target's current configured head,
//! retains it, audits the move, and the next attempt mounts the new commit.
use super::*;

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "cccccccccccccccccccccccccccccccccccccccc";

impl ReapprovalFixture {
    /// Advance the target's configured head to `oid`: the synthetic peer now
    /// retains it and the target policy resolves to it, as after main moves.
    pub(super) async fn advance(&mut self, oid: &str) {
        *self.fixture.head.lock().unwrap() = oid.to_owned();
        let state = &mut self.fixture.c.env.env.state;
        let config = Arc::make_mut(&mut state.config);
        let profiled = Arc::make_mut(config.profiled_execution.as_mut().unwrap());
        profiled.revision += 1;
        let policy = profiled
            .projects
            .iter_mut()
            .find(|p| p.project_id == self.fixture.target)
            .unwrap();
        policy.source = aq_admission::SourceSelection::Immutable {
            object: aq_admission::ObjectId {
                format: aq_admission::ObjectFormat::Sha1,
                hex: oid.to_owned(),
            },
        };
        aq_server::profiled_execution::policies::install(state)
            .await
            .unwrap();
        self.machine = aq_server::build_worker_router_with_owner_app(
            state.clone(),
            aq_server::build_admin_router(state.clone()),
        );
    }

    async fn audits(&self) -> Vec<Value> {
        sqlx::query_scalar(
            "SELECT target FROM command_audit WHERE command='workspace.binding.reapprove' AND decision='allow' AND target ? 'decision_id'",
        )
        .fetch_all(&self.fixture.c.env.env.pool)
        .await
        .unwrap()
    }

    async fn retained(&self, oid: &str) -> bool {
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM task_workspace_retained_bases WHERE repository_id=$1 AND commit_oid=$2)",
        )
        .bind(self.fixture.repository)
        .bind(oid)
        .fetch_one(&self.fixture.c.env.env.pool)
        .await
        .unwrap()
    }

    /// Apply the answered refresh and check the re-pinned share and its audit.
    async fn refresh(&self, revision: i64) -> Value {
        let (status, out) = self.apply(self.params.clone()).await;
        assert_eq!(status, 200, "{out}");
        let source = &out["sources"][0];
        assert_eq!(source["project_revision"], revision, "{out}");
        assert_eq!(source["commit_oid"], B, "{out}");
        assert_eq!(source["access"], "read");
        assert_eq!(source["state"], "approved");
        assert_eq!(source["repository_id"], json!(self.fixture.repository));
        assert_eq!(source["binding_generation"], 1);
        assert!(self.retained(B).await, "new base is retained");
        let audits = self.audits().await;
        assert_eq!(audits.len(), 1, "{audits:?}");
        assert_eq!(audits[0]["decision_id"], self.params["decision_id"]);
        assert_eq!(audits[0]["previous"]["commit_oid"], A);
        assert_eq!(audits[0]["previous_commit_oid"], A);
        assert_eq!(audits[0]["commit_oid"], B);
        assert_eq!(audits[0]["project_revision"], revision);
        // A second identical refresh is a no-op, not a refusal.
        let (status, replay) = self.apply(self.params.clone()).await;
        assert_eq!(status, 200, "{replay}");
        assert_eq!(replay, out);
        assert_eq!(self.audits().await.len(), 1);
        out
    }
}

#[tokio::test]
async fn owner_refresh_repins_stale_share_to_current_head_and_is_idempotent() {
    let mut f = ReapprovalFixture::new().await;
    assert_eq!(f.source().await["commit_oid"], A);
    f.advance(B).await;
    // Without an answered owner decision nothing moves.
    let (status, response) = f.apply(f.params.clone()).await;
    assert_eq!(status, 403, "{response}");
    assert_eq!(f.source().await["commit_oid"], A);
    f.unchanged().await;
    f.answer(&f.approval).await;
    f.refresh(2).await;
}

#[tokio::test]
async fn owner_refresh_repins_current_revision_share_and_next_attempt_mounts_new_head() {
    // The share already sits at the current target revision (the dead end):
    // a fresh request keeps the stored pin, and only the owner refresh moves it.
    let mut f = ReapprovalFixture::with("workspace.share.read", false).await;
    f.advance(B).await;
    let (status, body) = request(&f.fixture, "read").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["sources"][0]["commit_oid"], A, "{body}");
    let (status, response) = f.apply(f.params.clone()).await;
    assert_eq!(status, 403, "{response}");
    assert_eq!(f.source().await["commit_oid"], A);
    f.answer(&f.approval).await;
    f.refresh(1).await;
    assert_eq!(f.blocker().await, None);

    // The next offer pins and mounts B, not A.
    let c = &mut f.fixture.c;
    Arc::make_mut(&mut c.env.env.state.config).delivery =
        Some(aq_delivery::github::DeliveryConfig {
            git_http_socket: Some(c.env.env._dir.path().join("git-http.sock")),
            ..Default::default()
        });
    let first = f.fixture.first.offered.offer.binding.attempt_id;
    run_and_hand_off(c, &f.fixture.grant, &"5".repeat(40), false).await;
    let mut reply = workspace_poll(c).await;
    native_offer::assembled(c).await;
    if reply["body"]["offers"] == json!([]) {
        reply = workspace_poll(c).await;
    }
    let decoded = aq_profiled_state::git_author::decode_poll_reply(
        &serde_json::to_vec(&reply).unwrap(),
        &c.request,
    )
    .unwrap();
    assert_eq!(decoded.offers.len(), 1, "{reply}");
    assert!(decoded.offers[0].workspace_required);
    let offer = &decoded.offers[0].native;
    let next = offer.offered.offer.binding.attempt_id;
    assert_ne!(first, next);
    granted(c, offer).await;
    let (status, checkout) = call(
        c,
        &format!("/v1/git/grants/{next}/workspaces"),
        &c.env.env.credential,
        None,
    )
    .await;
    assert_eq!(status, 200, "{checkout}");
    let workspaces = checkout["workspaces"].as_array().unwrap();
    assert_eq!(workspaces.len(), 1, "{checkout}");
    let source = &workspaces[0];
    assert_eq!(source["project_id"], json!(f.fixture.target));
    assert_eq!(source["repository_id"], json!(f.fixture.repository));
    assert_eq!(source["access"], "read");
    assert_eq!(source["checkout_head"], B, "{checkout}");
    let pinned: String = sqlx::query_scalar(
        "SELECT commit_oid FROM task_workspace_git_grants WHERE attempt_id=$1 AND target_project_id=$2",
    )
    .bind(next)
    .bind(f.fixture.target)
    .fetch_one(&c.env.env.pool)
    .await
    .unwrap();
    assert_eq!(pinned, B);
}
