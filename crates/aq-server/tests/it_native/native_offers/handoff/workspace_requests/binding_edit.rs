//! A target binding edit that keeps the repository pins approved read shares
//! again and decides pending requests again, in the binding write itself.
use super::*;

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
        let mut binding: Value = sqlx::query_scalar(
            "SELECT binding FROM project_execution_bindings WHERE project_id=$1",
        )
        .bind(self.fixture.target)
        .fetch_one(&self.fixture.c.env.env.pool)
        .await
        .unwrap();
        binding["ceilings"]["permissions"] = permissions;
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
