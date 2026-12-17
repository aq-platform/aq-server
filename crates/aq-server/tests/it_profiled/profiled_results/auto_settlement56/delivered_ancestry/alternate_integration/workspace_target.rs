use super::*;
use common::supervisor::{supervised, supervisor_token};

const MERGED: &str = "result.delivery.merged";

async fn add_read_only_repository(c: &Case) {
    let (project, repository) = (Uuid::new_v4(), Uuid::new_v4());
    sqlx::query(
        "INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation)
         VALUES($1,1,$2,1,'{}')",
    )
    .bind(project)
    .bind(json!({"enabled":true,"repository_id":repository,"repository_binding_generation":1}))
    .execute(&c.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO task_workspace_sources(home_project_id,task_id,target_project_id,project_revision,
           repository_id,binding_generation,commit_oid,access,state)
         VALUES($1,$2,$3,1,$4,1,repeat('d',40),'read','approved')",
    )
    .bind(c.id.project_id)
    .bind(c.id.task_id)
    .bind(project)
    .bind(repository)
    .execute(&c.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO task_workspace_git_grants(attempt_id,home_project_id,task_id,target_project_id,
           project_revision,repository_id,binding_generation,commit_oid,access,task_ref,checkout_head)
         VALUES($1,$2,$3,$4,1,$5,1,repeat('d',40),'read','refs/heads/aq/'||$3::uuid::text,repeat('d',40))",
    )
    .bind(c.id.attempt_id)
    .bind(c.id.project_id)
    .bind(c.id.task_id)
    .bind(project)
    .bind(repository)
    .execute(&c.pool)
    .await
    .unwrap();
}

async fn advance(c: &Case, head: &str, offset: u64, later: Later) {
    let synced_at_ms = NOW + offset;
    main_sync::record(
        &c.pool,
        &MainSync {
            schema_version: 1,
            project_id: c.id.project_id,
            repository_id: c.id.repository_id,
            binding_generation: c.id.binding_generation,
            reference: "refs/heads/main".into(),
            head: head.into(),
            retention_handle: Uuid::new_v4(),
            synced_at_ms,
        },
        synced_at_ms,
    )
    .await
    .unwrap();
    c.forge.lock().unwrap().main = head.into();
    c.later(later);
}

// ada62696: the Home change traveled through a verification branch and the
// other checkout was only an input. Keep the exact merge and original claim.
#[test]
fn supervisors_settle_a_policy_held_multi_repo_alternate_merge() {
    common::on_large_stack(|| async {
        let c = Box::pin(Case::new(|base| {
            vec![pull(236, "verify/dashboard", VERIFY, base)]
        }))
        .await;
        c.later(Later::Intact);
        sqlx::query("UPDATE project_execution_bindings SET binding=binding-'publication' WHERE project_id=$1")
            .bind(c.id.project_id).execute(&c.pool).await.unwrap();
        add_read_only_repository(&c).await;
        let original = c.original_report().await;

        let state = &c.held.env.f.state;
        let project = supervisor_token(state, &c.pool, Some(c.id.project_id)).await;
        let global = supervisor_token(state, &c.pool, None).await;
        let router = aq_server::build_worker_router_with_owner_app(
            state.clone(),
            aq_server::build_admin_router(state.clone()),
        );
        let key = json!({"project_id":c.id.project_id,"report_id":c.id.report_id,
            "revision":c.id.revision,"repository_id":c.id.repository_id});
        let mut params = key.clone();
        let operation = Uuid::new_v4();
        params["operation_id"] = json!(operation);
        params["attempt_id"] = json!(c.id.attempt_id);
        params["assignment_generation"] = json!(c.held.env.report.binding.assignment_generation);
        params["pull_request"] = json!(236);

        let (status, recorded) = supervised(&router, &project, MERGED, params.clone()).await;
        assert_eq!(status, StatusCode::OK, "{recorded}");
        assert_eq!(recorded["receipt"]["merged"]["fit"], "alternate_branch");
        assert_eq!(recorded["replay"]["state"], "queued");
        sqlx::query(
            "INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms)
                     VALUES($1,$2,'held','policy',$3)",
        )
        .bind(c.id.report_id)
        .bind(c.id.task_id)
        .bind(NOW as i64)
        .execute(&c.pool)
        .await
        .unwrap();

        let held = aq_playbook_domain::delivery_store::external_replays::schedule(
            &mut c.pool.acquire().await.unwrap(),
            operation,
            NOW as i64,
        )
        .await
        .unwrap();
        assert_eq!(held["state"], "held");
        assert_eq!(
            settlement::complete_by_playbook(state, c.id.report_id)
                .await
                .unwrap(),
            aq_playbook_domain::delivery_decisions::Settled::Pending
        );
        c.unsettled().await;
        for command in [
            "result.delivery.correction.show",
            "result.delivery.independent.show",
        ] {
            let mut subject = key.clone();
            if command == "result.delivery.independent.show" {
                subject.as_object_mut().unwrap().remove("repository_id");
            }
            let (status, refusal) = supervised(&router, &project, command, subject).await;
            assert_eq!(status, StatusCode::CONFLICT, "{command}: {refusal}");
            assert!(refusal.to_string().contains(MERGED), "{refusal}");
        }
        let (status, refusal) = c.held.observe(c.held.receipt(Uuid::new_v4(), 0)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{refusal}");
        assert!(refusal.to_string().contains(MERGED), "{refusal}");

        c.forge.lock().unwrap().fail = Some(MAIN.into());
        let (status, refusal) = supervised(&router, &global, MERGED, params.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{refusal}");
        assert!(refusal.to_string().contains("passing CI"), "{refusal}");
        c.unsettled().await;
        c.forge.lock().unwrap().fail = None;

        let hold = Uuid::new_v4();
        sqlx::query("INSERT INTO task_holds(comment_id,task_id,attempts,project_id,reason,attempt_id,comment_body,held_at)
                     VALUES($1,$2,1,$3,'lineage_retry_budget_exhausted',$4,'held for the owner',to_timestamp(1))")
            .bind(hold).bind(c.id.task_id).bind(c.id.project_id).bind(c.id.attempt_id)
            .execute(&c.pool).await.unwrap();
        let (status, refusal) = supervised(&router, &project, MERGED, params.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{refusal}");
        assert!(refusal.to_string().contains("owner decision"), "{refusal}");
        c.unsettled().await;
        assert_eq!(c.held.decision().await.as_deref(), Some("held"));
        sqlx::query("UPDATE task_holds SET cleared_at=now(),cleared_by='owner_override' WHERE comment_id=$1")
            .bind(hold).execute(&c.pool).await.unwrap();

        let env = &c.held.env;
        env.recovery.write_status.store(503, Ordering::SeqCst);
        let (status, pending) = supervised(&router, &project, MERGED, params.clone()).await;
        assert_eq!(status, StatusCode::OK, "{pending}");
        assert_eq!(pending["replay"]["state"], "held");
        assert_eq!(env.writes.load(Ordering::SeqCst), 1);
        assert!(env.holds_task().await);

        sqlx::query("UPDATE task_holds SET cleared_at=NULL,cleared_by=NULL WHERE comment_id=$1")
            .bind(hold)
            .execute(&c.pool)
            .await
            .unwrap();
        env.recovery.write_status.store(200, Ordering::SeqCst);
        let advance_to_graph_check = || async {
            let next: i64 = sqlx::query_scalar(
                "SELECT next_graph_check_at_ms FROM profiled_auto_settlements WHERE report_id=$1",
            )
            .bind(c.id.report_id)
            .fetch_one(&c.pool)
            .await
            .unwrap();
            env.f.time.store(next, Ordering::SeqCst);
        };
        advance_to_graph_check().await;
        let (status, refusal) = supervised(&router, &global, MERGED, params.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{refusal}");
        assert!(refusal.to_string().contains("owner decision"), "{refusal}");
        assert_eq!(env.writes.load(Ordering::SeqCst), 1);
        assert!(env.holds_task().await);
        sqlx::query("UPDATE task_holds SET cleared_at=now(),cleared_by='owner_override' WHERE comment_id=$1")
            .bind(hold).execute(&c.pool).await.unwrap();
        advance_to_graph_check().await;

        // The previous send lost its response. A missing Graph receipt
        // cannot authorize sending the old completion after a revert.
        advance(&c, &"6".repeat(40), 1, Later::Reverted).await;
        let (status, refusal) = supervised(&router, &project, MERGED, params.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{refusal}");
        assert!(
            refusal.to_string().contains("reverts the retained change"),
            "{refusal}"
        );
        assert_eq!(env.writes.load(Ordering::SeqCst), 1);
        assert!(env.holds_task().await);
        advance_to_graph_check().await;

        advance(&c, &"7".repeat(40), 2, Later::Intact).await;
        let (status, settled) = supervised(&router, &project, MERGED, params.clone()).await;
        assert_eq!(status, StatusCode::OK, "{settled}");
        assert_eq!(settled["replay"]["state"], "completed", "{settled}");
        assert_eq!(settled["receipt"], recorded["receipt"]);
        let acceptance: (String, String, String) = sqlx::query_as(
            "SELECT kind,result_head,evidence FROM task_workspace_target_acceptance
             WHERE operation_id=$1 AND target_project_id=$2 AND task_id=$3",
        )
        .bind(operation)
        .bind(c.id.project_id)
        .bind(c.id.task_id)
        .fetch_one(&c.pool)
        .await
        .unwrap();
        assert_eq!(acceptance.0, "verified_merge");
        assert_eq!(acceptance.1, c.id.head);
        assert_eq!(
            serde_json::from_str::<Value>(&acceptance.2).unwrap()["main_head"],
            MAIN
        );
        assert_eq!(c.original_report().await, original);
        assert_eq!(c.held.decision().await.as_deref(), Some("completed"));
        assert!(!c.held.env.holds_task().await);

        let (status, repeated) = supervised(&router, &global, MERGED, params).await;
        assert_eq!(status, StatusCode::OK, "{repeated}");
        assert_eq!(repeated["replay"]["state"], "completed");
        assert_eq!(repeated["receipt"], recorded["receipt"]);
        assert_eq!(env.writes.load(Ordering::SeqCst), 2);
        let bodies = env.bodies.lock().unwrap();
        assert_eq!(bodies[0], bodies[1]);
    });
}
