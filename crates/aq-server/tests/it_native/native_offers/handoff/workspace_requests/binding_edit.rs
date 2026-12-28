//! A target binding edit that keeps the repository pins approved read shares
//! again and decides pending requests again, in the binding write itself.
use super::*;

const STALE: &str = "workspace_expansion_binding_stale";

fn share(f: &ReapprovalFixture, operation: &str) -> Value {
    json!([{"operation":operation,
        "scope_reference":format!("project:{}", f.fixture.c.env.lineage.project_id)}])
}

impl ReapprovalFixture {
    fn owner_app(&self) -> axum::Router {
        aq_server::build_admin_router(self.fixture.c.env.env.state.clone())
    }

    /// Edit the target binding through the owner route, the write that
    /// `settings.set project.<id>.binding` also ends in.
    async fn edit(&self, expected: u64, permissions: Value) {
        self.edit_binding(expected, permissions, self.fixture.repository, 1)
            .await;
    }

    async fn edit_binding(
        &self,
        expected: u64,
        permissions: Value,
        repository: Uuid,
        generation: i64,
    ) {
        *self.fixture.git_binding.lock().unwrap() = (repository, generation);
        let mut binding: Value = sqlx::query_scalar(
            "SELECT binding FROM project_execution_bindings WHERE project_id=$1",
        )
        .bind(self.fixture.target)
        .fetch_one(&self.fixture.c.env.env.pool)
        .await
        .unwrap();
        binding["ceilings"]["permissions"] = permissions;
        binding["repository_id"] = json!(repository);
        binding["repository_binding_generation"] = json!(generation);
        // A binding write needs an eligible worker. This node never polls, so
        // the target still offers nothing.
        let idle = crate::common::sealed::node(&self.fixture.c.env.env.pool).await;
        binding["allowed_node_ids"] = json!([idle]);
        binding["name"] = json!(format!("Shared source, edit {expected}"));
        let (status, body) = crate::common::selection::call(
            &self.owner_app(),
            &format!("/api/projects/{}", self.fixture.target),
            Some(json!({"operation_id":Uuid::new_v4(),"expected_revision":expected,"binding":binding})),
            "owner@localhost",
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["record"]["revision"], expected + 1, "{body}");
    }

    async fn recheck(&self) {
        aq_server::test_support::recheck_workspace_pins(&self.fixture.c.env.env.state).await;
    }

    async fn generation_repins(&self) -> Vec<Value> {
        sqlx::query_scalar(
            "SELECT to_jsonb(r) FROM task_workspace_generation_repins r WHERE target_project_id=$1",
        )
        .bind(self.fixture.target)
        .fetch_all(&self.fixture.c.env.env.pool)
        .await
        .unwrap()
    }

    async fn assert_current_generation(&self, revision: i64, head: &str) {
        let source = self.source().await;
        assert_eq!(source["state"], "approved", "{source}");
        assert_eq!(source["project_revision"], revision, "{source}");
        assert_eq!(source["binding_generation"], 4, "{source}");
        assert_eq!(source["commit_oid"], head, "{source}");
        assert_eq!(self.blocker().await, None);

        let retained: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM task_workspace_retained_bases
             WHERE repository_id=$1 AND binding_generation=4 AND commit_oid=$2)",
        )
        .bind(self.fixture.repository)
        .bind(head)
        .fetch_one(&self.fixture.c.env.env.pool)
        .await
        .unwrap();
        assert!(retained);
        let audits = self.generation_repins().await;
        assert_eq!(audits.len(), 1, "{audits:?}");
        assert_eq!(audits[0]["previous_binding_generation"], 1);
        assert_eq!(audits[0]["binding_generation"], 4);
        assert_eq!(audits[0]["previous_commit_oid"], "a".repeat(40));
        assert_eq!(audits[0]["commit_oid"], head);
    }

    async fn work_hold(&self) -> Option<Value> {
        let lineage = &self.fixture.c.env.lineage;
        let (status, body) = crate::common::supervisor::supervised(
            &self.machine,
            &self.token,
            "task.work",
            json!({"project_id":lineage.project_id,"task_id":lineage.task_id}),
        )
        .await;
        assert_eq!(status.as_u16(), 200, "{body}");
        body["data"]["readiness"]["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .find(|reason| reason["code"] == STALE)
            .cloned()
    }

    /// The source's state and pinned revision; the commit never moves here.
    async fn pinned(&self) -> (String, i64) {
        let source = self.source().await;
        assert_eq!(source["commit_oid"], "a".repeat(40), "{source}");
        (
            source["state"].as_str().unwrap().to_owned(),
            source["project_revision"].as_i64().unwrap(),
        )
    }
}

#[tokio::test]
async fn binding_edit_repins_a_shared_read_source_to_the_new_generations_head() {
    let mut f = ReapprovalFixture::with("workspace.share.read", true).await;
    assert_eq!(f.blocker().await.as_deref(), Some(STALE));
    let head = "c".repeat(40);
    f.advance(&head).await;
    f.edit_binding(
        2,
        share(&f, "workspace.share.read"),
        f.fixture.repository,
        4,
    )
    .await;
    f.assert_current_generation(3, &head).await;
    assert!(f.work_hold().await.is_none());
}

#[tokio::test]
async fn recheck_repins_an_already_stale_owner_approved_read_source() {
    let mut f = ReapprovalFixture::pending().await;
    f.answer(&f.approval).await;
    let (status, body) = f.apply(f.params.clone()).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(f.source().await["approved_by"], json!(f.owner));
    let head = "c".repeat(40);
    f.advance(&head).await;
    sqlx::query(
        "UPDATE project_execution_bindings SET revision=2,
         binding=jsonb_set(binding,'{repository_binding_generation}','4'),
         binding_observation=jsonb_set(binding_observation,'{repository_generation}','4')
         WHERE project_id=$1",
    )
    .bind(f.fixture.target)
    .execute(&f.fixture.c.env.env.pool)
    .await
    .unwrap();
    let hold = f.work_hold().await.unwrap();
    assert_eq!(
        hold["wake_condition"], "workspace_binding_current",
        "{hold}"
    );

    // The old Git generation cannot vouch for a retained head in the new one.
    let old = f.source().await;
    f.recheck().await;
    assert_eq!(f.source().await, old);
    assert!(f.generation_repins().await.is_empty());

    *f.fixture.git_binding.lock().unwrap() = (f.fixture.repository, 4);
    f.recheck().await;
    f.recheck().await;
    f.assert_current_generation(2, &head).await;
    assert_eq!(f.source().await["approved_by"], json!(f.owner));
    assert!(f.work_hold().await.is_none());
}

#[tokio::test]
async fn generation_repin_keeps_holds_for_replaced_unshared_and_write_sources() {
    for (access, grant, replace, withdraw) in [
        ("read", "workspace.share.read", true, false),
        ("read", "workspace.share.read", false, true),
        ("write", "workspace.share.write", false, false),
    ] {
        let f = ReapprovalFixture::with_access(grant, false, access).await;
        let old = f.source().await;
        assert_eq!(old["state"], "approved");
        assert_eq!(old["access"], access);
        let repository = if replace {
            Uuid::new_v4()
        } else {
            f.fixture.repository
        };
        let permissions = if withdraw {
            json!([])
        } else {
            share(&f, grant)
        };
        f.edit_binding(1, permissions, repository, 4).await;
        f.recheck().await;
        assert_eq!(f.source().await, old);
        assert_eq!(f.blocker().await.as_deref(), Some(STALE));
        let hold = f.work_hold().await.unwrap();
        assert!(
            hold["message"]
                .as_str()
                .unwrap()
                .contains("task.workspace.request"),
            "{hold}"
        );
        assert!(f.generation_repins().await.is_empty());
    }
}

#[tokio::test]
async fn binding_edit_keeps_an_approved_read_share_until_the_share_is_withdrawn() {
    let f = ReapprovalFixture::with("workspace.share.read", false).await;
    assert_eq!(f.pinned().await, ("approved".into(), 1));
    f.edit(1, share(&f, "workspace.share.read")).await;
    assert_eq!(f.pinned().await, ("approved".into(), 2));
    assert_eq!(f.blocker().await, None);
    // The target stops sharing: the pin stays behind and the task is held.
    f.edit(2, json!([])).await;
    assert_eq!(f.pinned().await, ("approved".into(), 2));
    assert_eq!(
        f.blocker().await.as_deref(),
        Some("workspace_expansion_binding_stale")
    );
    // A request grant does not restore an approval no owner gave.
    f.edit(3, share(&f, "workspace.share.request")).await;
    assert_eq!(f.pinned().await, ("approved".into(), 2));
    // Sharing again ends the hold without anyone approving.
    f.edit(4, share(&f, "workspace.share.read")).await;
    assert_eq!(f.pinned().await, ("approved".into(), 5));
    assert_eq!(f.blocker().await, None);
}

#[tokio::test]
async fn binding_edit_approves_a_pending_read_request_the_target_now_shares() {
    let f = ReapprovalFixture::pending().await;
    f.edit(1, share(&f, "workspace.share.read")).await;
    assert_eq!(f.pinned().await, ("approved".into(), 2));
    assert_eq!(f.blocker().await, None);
}

#[tokio::test]
async fn binding_edit_moves_a_pending_request_so_its_owner_can_still_decide_it() {
    let f = ReapprovalFixture::pending().await;
    f.edit(1, share(&f, "workspace.share.request")).await;
    assert_eq!(f.pinned().await, ("pending".into(), 2));
    assert_eq!(
        f.blocker().await.as_deref(),
        Some("workspace_expansion_approval_pending")
    );
    let (home, task) = (
        f.fixture.c.env.lineage.project_id,
        f.fixture.c.env.lineage.task_id,
    );
    let (status, body) = crate::common::selection::call(
        &f.owner_app(),
        &format!(
            "/api/projects/{}/workspace-requests/{home}/{task}/decision",
            f.fixture.target
        ),
        Some(json!({"decision":"approved","project_revision":2,
            "commit_oid":"a".repeat(40),"access":"read"})),
        "owner@localhost",
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(f.pinned().await, ("approved".into(), 2));
    // An owner's approval outlives a later edit that still lets the home ask.
    f.edit(2, share(&f, "workspace.share.request")).await;
    assert_eq!(f.pinned().await, ("approved".into(), 3));
    assert_eq!(f.blocker().await, None);
}
