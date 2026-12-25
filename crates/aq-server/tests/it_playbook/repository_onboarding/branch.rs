//! `project.branch.change`: the owner moves an onboarded project to another
//! branch. The aq-git binding, the project binding, the execution entry and
//! the onboarding row agree afterwards, and delivery follows the new branch.
use super::projects::{OWNER, PATH, project_fixture, request_body};
use super::*;
use crate::common::sealed;
use aq_delivery::{project_execution, repository_onboarding::derived};

const RELEASE: &str = "release/v1.4.0";

pub(super) struct Project {
    pub(super) o: Onboarding,
    pub(super) id: Uuid,
}
impl Project {
    pub(super) async fn registered() -> Self {
        let o = project_fixture().await;
        let op = Uuid::new_v4();
        let (status, saved) = call(&o.app, PATH, Some(request_body(op, "existing")), OWNER).await;
        assert_eq!(status, StatusCode::OK, "{saved}");
        assert_eq!(saved["execution"], true, "{saved}");
        o.fake.lock().unwrap().remote_branches = vec![format!("refs/heads/{RELEASE}")];
        Self {
            o,
            id: derived(op, "project"),
        }
    }
    pub(super) async fn post(
        &self,
        suffix: &str,
        body: &Value,
        email: &str,
    ) -> (StatusCode, Value) {
        let uri = format!("/api/projects/{}/{suffix}", self.id);
        call(&self.o.app, &uri, Some(body.clone()), email).await
    }
    async fn change(&self, body: &Value) -> (StatusCode, Value) {
        self.post("branch", body, OWNER).await
    }
    async fn pause(&self) {
        let body = json!({"operation_id":Uuid::new_v4(),"reason":"change the branch"});
        let (status, paused) = self.post("pause", &body, OWNER).await;
        assert_eq!(status, StatusCode::OK, "{paused}");
    }
    pub(super) async fn record(&self) -> Value {
        let uri = format!("/api/projects/{}", self.id);
        call(&self.o.app, &uri, None, OWNER).await.1
    }
    fn updates(&self) -> usize {
        self.o.fake.lock().unwrap().binding_updates.len()
    }
    async fn delivery(&self, generation: u64) -> Option<aq_delivery::commands::DeliveryTarget> {
        let record = self.record().await;
        let git = aq_delivery::commands::GitTarget {
            repository_id: record["binding"]["repository_id"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap(),
            binding_generation: generation,
        };
        aq_delivery::commands::onboarded_target(&self.o.env.pool, self.id, git)
            .await
            .unwrap()
    }

    /// The four places that hold the branch name it and `generation`, and
    /// delivery and enrollment use exactly that branch and generation.
    async fn agrees(&self, branch: &str, generation: u64) {
        let target = format!("refs/heads/{branch}");
        {
            let f = self.o.fake.lock().unwrap();
            assert_eq!(f.generation, generation, "aq-git generation");
            let default = format!("refs/heads/{}", f.branch);
            assert!(target == default || f.extra_refs.contains(&target));
        }
        let record = self.record().await;
        let binding = &record["binding"];
        assert_eq!(binding["publication"]["target"], target, "{record}");
        assert_eq!(binding["repository_binding_generation"], generation);
        let entry = project_execution::entry::<Value>(&self.o.env.pool, self.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(entry.policy["source"]["reference"], target);
        let state: Value = sqlx::query_scalar(
            "SELECT state FROM repository_onboardings WHERE project_id=$1 AND step='bound'",
        )
        .bind(self.id)
        .fetch_one(&self.o.env.pool)
        .await
        .unwrap();
        assert_eq!(state["default_branch"], branch);
        assert_eq!(state["binding_generation"], generation);
        // Main-sync enrollment and GitHub delivery match the new generation.
        assert!(
            project_execution::enrolled(&self.o.env.pool, Some(self.id))
                .await
                .unwrap()
                .contains(&self.id)
        );
        let delivery = self.delivery(generation).await.expect("delivery target");
        assert_eq!(delivery.default_branch, branch);
        assert_eq!(delivery.git.binding_generation, generation);
        for older in 1..generation {
            assert!(self.delivery(older).await.is_none(), "generation {older}");
        }
    }
}

fn body(revision: u64, branch: &str) -> Value {
    json!({"operation_id":Uuid::new_v4(),"expected_revision":revision,"branch":branch})
}
fn codes(refused: &(StatusCode, Value)) -> Vec<String> {
    assert_eq!(refused.0, StatusCode::CONFLICT, "{}", refused.1);
    assert_eq!(refused.1["error"], "project_branch_change_blocked");
    refused.1["blockers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["code"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn owner_moves_a_quiet_project_to_another_branch_and_retries_safely() {
    let p = Project::registered().await;
    p.agrees("trunk", 1).await;
    let change = body(1, RELEASE);
    // Owner only.
    assert_eq!(
        p.post("branch", &change, "viewer@localhost").await.0,
        StatusCode::FORBIDDEN
    );
    let delegated = aq_supervisor_control::read::DelegatedSupervisor {
        actor_id: Uuid::new_v4(),
        project_id: None,
    };
    let refused = aq_supervisor_control::read::DELEGATED_SUPERVISOR
        .scope(delegated, p.change(&change))
        .await;
    assert_eq!(refused.0, StatusCode::FORBIDDEN, "{}", refused.1);
    for invalid in ["refs/heads/release", "a..b", "", "aq/task"] {
        assert_eq!(
            p.change(&body(1, invalid)).await.0,
            StatusCode::BAD_REQUEST,
            "{invalid}"
        );
    }
    // Dispatch must be held: an unpaused project is refused with a typed blocker.
    assert_eq!(codes(&p.change(&change).await), ["project_not_paused"]);
    assert_eq!(p.updates(), 0);
    p.pause().await;
    // aq-git moves, then the branch read fails before the commit.
    p.o.fake.lock().unwrap().fail_sync = true;
    let (status, failed) = p.change(&change).await;
    assert_eq!(status, StatusCode::CONFLICT, "{failed}");
    assert!(failed.get("disposition").is_none(), "{failed}");
    let generation = p.o.fake.lock().unwrap().generation;
    assert_eq!((generation, p.updates()), (2, 1));
    assert_eq!(p.record().await["revision"], 1);
    // The retry finds aq-git already at the new generation and finishes.
    let (status, changed) = p.change(&change).await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(changed["disposition"], "changed", "{changed}");
    assert_eq!(changed["revision"], 2);
    assert_eq!(changed["target"], format!("refs/heads/{RELEASE}"));
    assert_eq!(changed["previous_target"], "refs/heads/trunk");
    assert_eq!(changed["repository_binding_generation"], 2);
    assert_eq!(changed["execution_source_updated"], true);
    assert_eq!(p.updates(), 1);
    let update = p.o.fake.lock().unwrap().binding_updates[0].clone();
    assert_eq!(
        update["binding"]["allowed_targets"],
        json!(["refs/heads/trunk", format!("refs/heads/{RELEASE}")])
    );
    p.agrees(RELEASE, 2).await;
    // The same operation answers the same receipt; changed content is refused.
    assert_eq!(p.change(&change).await, (StatusCode::OK, changed.clone()));
    let mut reused = change.clone();
    reused["branch"] = json!("main");
    assert_eq!(p.change(&reused).await.0, StatusCode::CONFLICT);
    assert_eq!(p.updates(), 1);
    // History stays readable; the old revision still names the old branch.
    let uri = format!("/api/projects/{}/revisions/1", p.id);
    let (status, old) = call(&p.o.app, &uri, None, OWNER).await;
    assert_eq!(status, StatusCode::OK, "{old}");
    assert_eq!(old["binding"]["publication"]["target"], "refs/heads/trunk");
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM command_audit WHERE command='project.branch.change' AND project_id=$1 AND decision='allow'",
    )
    .bind(p.id)
    .fetch_one(&p.o.env.pool)
    .await
    .unwrap();
    assert_eq!(audited, 1);
    // A branch change is not a source approval: work pinned to the old
    // generation stays fenced (task d4894acd).
    let refs_only: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM repository_binding_ref_changes WHERE project_id=$1",
    )
    .bind(p.id)
    .fetch_one(&p.o.env.pool)
    .await
    .unwrap();
    assert_eq!(refs_only, 0);
    // Changing to the current branch is a no-op receipt.
    let (status, same) = p.change(&body(2, RELEASE)).await;
    assert_eq!(status, StatusCode::OK, "{same}");
    assert_eq!(same["disposition"], "unchanged");
    assert_eq!(
        (p.updates(), p.record().await["revision"].clone()),
        (1, json!(2))
    );
}

#[tokio::test]
async fn a_running_attempt_blocks_the_change_until_it_finishes() {
    let p = Project::registered().await;
    p.pause().await;
    let attempt = Uuid::new_v4();
    let mut tx = sealed::replica(&p.o.env.pool).await;
    sqlx::query("INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,holds_task,state) VALUES($1,gen_random_uuid(),$2,gen_random_uuid(),gen_random_uuid(),TRUE,jsonb_build_object('offer',jsonb_build_object('spec',jsonb_build_object('project_id',$3::text))))")
        .bind(attempt).bind(p.o.env.node).bind(p.id).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let change = body(1, RELEASE);
    let refused = p.change(&change).await;
    assert_eq!(codes(&refused), ["live_attempts"]);
    assert_eq!(refused.1["blockers"][0]["ids"], json!([attempt]));
    assert_eq!(p.updates(), 0);
    p.agrees("trunk", 1).await;
    let mut tx = sealed::replica(&p.o.env.pool).await;
    sqlx::query("UPDATE execution_attempts SET holds_task=FALSE WHERE attempt_id=$1")
        .bind(attempt)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let (status, changed) = p.change(&change).await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(changed["disposition"], "changed");
    p.agrees(RELEASE, 2).await;
}

#[tokio::test]
async fn a_branch_the_remote_lacks_is_refused_and_the_bindings_still_agree() {
    let p = Project::registered().await;
    p.pause().await;
    let change = body(1, "ghost");
    let (status, refused) = p.change(&change).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["disposition"], "refused", "{refused}");
    assert_eq!(refused["refusal"]["code"], "branch_not_found");
    assert_eq!(refused["target"], "refs/heads/trunk");
    // aq-git had to allow the ref to observe it: the generation advanced and
    // every place agrees on it, with the old branch.
    p.agrees("trunk", 2).await;
    assert_eq!(p.change(&change).await, (StatusCode::CONFLICT, refused));
    assert_eq!(p.updates(), 1);
    let entry = project_execution::entry::<Value>(&p.o.env.pool, p.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(entry.revision, 1);
    // The project can still move to a branch that exists.
    let (status, changed) = p.change(&body(2, RELEASE)).await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    p.agrees(RELEASE, 3).await;
}
