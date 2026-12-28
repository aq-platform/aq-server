//! A task with a read share of project P and a cross-project dependency on a
//! task in P (task f8adbcb2): once Graph reports the dependency satisfied, the
//! next admitted attempt's read checkout is P's current head, with no owner
//! decision, and the attempt shows the commit it was offered.
use super::*;

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "cccccccccccccccccccccccccccccccccccccccc";

impl ReapprovalFixture {
    /// Report a completed cross-project prerequisite of the task in the
    /// project Graph names for it; with `merge`, AQ delivered it at that merge.
    async fn satisfied_dependency(&self, merge: Option<&str>) -> (Uuid, Uuid) {
        let (edge, blocker) = (Uuid::new_v4(), Uuid::new_v4());
        let c = &self.fixture.c;
        c.cross_edges
            .lock()
            .unwrap()
            .push((edge, blocker, "completed"));
        if let Some(merge) = merge {
            sqlx::query(
                "INSERT INTO delivery_merge_evidence(operation_id,project_id,task_id,pull_request,
                 target,target_ref,expected_head_sha,merge_sha,observed_at_ms)
                 VALUES($1,$2,$3,414,'{}','refs/heads/main',$4,$5,1)",
            )
            .bind(Uuid::new_v4())
            .bind(Uuid::new_v5(
                &c.env.lineage.task_id,
                b"aq.test.remote-project",
            ))
            .bind(blocker)
            .bind("d".repeat(40))
            .bind(merge)
            .execute(&c.env.env.pool)
            .await
            .unwrap();
        }
        (edge, blocker)
    }

    async fn advances(&self) -> Vec<Value> {
        sqlx::query_scalar(
            "SELECT to_jsonb(a) FROM task_workspace_dependency_advances a ORDER BY recorded_at_ms",
        )
        .fetch_all(&self.fixture.c.env.env.pool)
        .await
        .unwrap()
    }

    /// Hand off the first attempt and grant the next one: its attempt id and
    /// the read checkout head of the sibling.
    async fn next_checkout(&mut self) -> (Uuid, String) {
        let c = &mut self.fixture.c;
        Arc::make_mut(&mut c.env.env.state.config).delivery =
            Some(aq_delivery::github::DeliveryConfig {
                git_http_socket: Some(c.env.env._dir.path().join("git-http.sock")),
                ..Default::default()
            });
        let first = self.fixture.first.offered.offer.binding.attempt_id;
        run_and_hand_off(c, &self.fixture.grant, &"5".repeat(40), false).await;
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
        assert_eq!(source["project_id"], json!(self.fixture.target));
        assert_eq!(source["repository_id"], json!(self.fixture.repository));
        assert_eq!(source["access"], "read");
        (next, source["checkout_head"].as_str().unwrap().to_owned())
    }

    /// `attempt.show` (`GET /api/execution/attempts/{id}`) lists the sibling
    /// checkout the attempt was offered with.
    async fn shown_sources(&self, attempt: Uuid) -> Value {
        let app = aq_server::build_admin_router(self.fixture.c.env.env.state.clone());
        let (status, view) = crate::common::selection::call(
            &app,
            &format!("/api/execution/attempts/{attempt}"),
            None,
            "owner@localhost",
        )
        .await;
        assert_eq!(status, 200, "{view}");
        view["workspace_sources"].clone()
    }
}

#[tokio::test]
async fn satisfied_dependency_advances_the_read_share_for_the_next_attempt() {
    let mut f = ReapprovalFixture::with_target("workspace.share.read", false, "read", true).await;
    let before = f.source().await;
    assert_eq!(before["commit_oid"], A);
    // The prerequisite merged in the shared project, whose main is now B.
    f.advance(B).await;
    let (edge, blocker) = f.satisfied_dependency(Some(B)).await;
    let (next, head) = f.next_checkout().await;
    assert_eq!(head, B, "the next attempt reads the delivered commit");

    // Only the commit and revision moved: no owner decision, same repository,
    // generation and access.
    let after = f.source().await;
    assert_eq!(after["commit_oid"], B, "{after}");
    for key in [
        "state",
        "access",
        "repository_id",
        "binding_generation",
        "approved_by",
    ] {
        assert_eq!(after[key], before[key], "{key}: {after}");
    }
    let advances = f.advances().await;
    assert_eq!(advances.len(), 1, "{advances:?}");
    let advance = &advances[0];
    assert_eq!(advance["target_project_id"], json!(f.fixture.target));
    assert_eq!(advance["blocker_task_id"], json!(blocker));
    assert_eq!(advance["edge_id"], json!(edge));
    assert_eq!(advance["previous_commit_oid"], A);
    assert_eq!(advance["commit_oid"], B);
    assert_eq!(advance["delivered_commit_oid"], B);
    let retained: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM task_workspace_retained_bases WHERE repository_id=$1 AND commit_oid=$2)",
    )
    .bind(f.fixture.repository)
    .bind(B)
    .fetch_one(&f.fixture.c.env.env.pool)
    .await
    .unwrap();
    assert!(retained, "the advanced pin is retained");

    // The attempt shows the commit its checkout pins.
    let shown = f.shown_sources(next).await;
    assert_eq!(
        shown,
        json!([{"target_project_id":f.fixture.target,"project_revision":1,
            "repository_id":f.fixture.repository,"binding_generation":1,
            "commit_oid":B,"access":"read"}])
    );
    let first = f.fixture.first.offered.offer.binding.attempt_id;
    assert_eq!(f.shown_sources(first).await, json!([]));
}

#[tokio::test]
async fn a_share_without_a_dependency_on_its_project_keeps_its_pin() {
    // Graph names another project for the satisfied prerequisite.
    let mut f = ReapprovalFixture::with("workspace.share.read", false).await;
    f.advance(B).await;
    f.satisfied_dependency(None).await;
    let (next, head) = f.next_checkout().await;
    assert_eq!(head, A, "an unrelated dependency does not move the pin");
    assert_eq!(f.source().await["commit_oid"], A);
    assert!(f.advances().await.is_empty());
    assert_eq!(f.shown_sources(next).await[0]["commit_oid"], A);
}
