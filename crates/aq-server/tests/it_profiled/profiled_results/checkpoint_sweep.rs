//! Real PostgreSQL owners with synthetic attempts; no model, forge or workload runs.
use super::*;
use aq_server::profiled_execution::expiry::CheckpointRecoverySweep;
use std::os::unix::fs::PermissionsExt;

struct Env {
    fixtures: [Fixture; 2],
    reports: [ResultReport; 2],
    _credentials: tempfile::TempDir,
}

impl Env {
    async fn new() -> Self {
        let first = fixture().await;
        let second = common::profiled::fixture_on(
            first.db.clone(),
            Some((
                first.actor,
                aq_selection::TaskLineage {
                    project_id: Uuid::new_v4(),
                    workspace_id: first.selection.lineage.workspace_id,
                    task_id: Uuid::new_v4(),
                },
            )),
        )
        .await;
        let (mut first, _, report0) =
            Box::pin(prepare_on(first, true, true, None, false, None, false)).await;
        let (second, _, report1) =
            Box::pin(prepare_on(second, true, true, None, false, None, false)).await;
        for (f, report) in [(&first, &report0), (&second, &report1)] {
            results::record(&f.state, &context(f).await, report)
                .await
                .unwrap();
        }
        let credentials = tempfile::tempdir().unwrap();
        let file = credentials.path().join("graph-service");
        std::fs::write(&file, Uuid::new_v4().simple().to_string()).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        first.state.agent_access = Some(Arc::new(
            aq_server::agent_access::Runtime::new(&aq_server::agent_access::AgentAccessConfig {
                // No test path should need a network request.
                graph_url: "http://127.0.0.1:1".into(),
                graph_token_file: file,
                credential_ttl_ms: 10000,
                mutation_actor_id: None,
            })
            .await
            .unwrap(),
        ));
        Self {
            fixtures: [first, second],
            reports: [report0, report1],
            _credentials: credentials,
        }
    }

    fn state(&mut self, projects: Vec<Uuid>) -> &aq_server::AppState {
        Arc::make_mut(&mut self.fixtures[0].state.config).checkpoint_recovery_projects = projects;
        &self.fixtures[0].state
    }

    fn project(&self, index: usize) -> Uuid {
        self.fixtures[index].selection.lineage.project_id
    }

    async fn seed(&self, project: usize, id: u128, stays_pending: bool) -> Uuid {
        let f = &self.fixtures[project];
        let report = &self.reports[project];
        let pool = f.db.pool().await;
        let decision = Uuid::from_u128(id);
        // An approval without receipts stays pending, so advancing beyond it
        // requires the same cursor to survive across ticks.
        let choice = if stays_pending {
            "approve"
        } else {
            "request_changes"
        };
        sqlx::query("INSERT INTO question_decisions
            (decision_id,attempt_id,operation_id,node_id,project_id,workspace_id,task_id,session,attempt_generation,
             question,question_digest,subject_revision,decision_revision,state,expires_at_ms,wait_id,created_at_ms,
             answer,answered_by,answer_operation_id,receipt_digest,answered_at_ms,delivery,options,selected_option_id)
            VALUES($1,$2,$3,$4,$5,$6,$7,$8,1,'Review checkpoint','synthetic','1',1,'answered',$9,$10,$11,
                   'Review recorded',$12,$13,'synthetic',$11,'{\"kind\":\"task_mail\"}',$14,$15)")
            .bind(decision).bind(report.binding.attempt_id).bind(Uuid::new_v4()).bind(f.node.node_id)
            .bind(f.selection.lineage.project_id).bind(f.selection.lineage.workspace_id).bind(f.selection.lineage.task_id)
            .bind(json!(report.binding.session)).bind((NOW + 60000) as i64).bind(Uuid::new_v4()).bind(NOW as i64)
            .bind(f.actor).bind(Uuid::new_v4())
            .bind(json!([
                {"option_id":"approve","label":"Approve","checkpoint_action":"approve"},
                {"option_id":"request_changes","label":"Request changes","checkpoint_action":"request_changes"}
            ])).bind(choice).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO question_checkpoints
            SELECT $1,report_id,report_revision,'explicit' FROM result_revision_pins WHERE report_id=$2")
            .bind(decision).bind(report.report_id).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO checkpoint_evaluations(decision_id,answer_revision,task_id) VALUES($1,1,$2)")
            .bind(decision).bind(f.selection.lineage.task_id).execute(&pool).await.unwrap();
        decision
    }

    async fn assert_state(&self, decision: Uuid, expected: &str) {
        let actual: String =
            sqlx::query_scalar("SELECT state FROM checkpoint_evaluations WHERE decision_id=$1")
                .bind(decision)
                .fetch_one(&self.fixtures[0].db.pool().await)
                .await
                .unwrap();
        assert_eq!(actual, expected, "decision {decision}");
    }
}

#[tokio::test]
async fn allowlist_evaluates_only_selected_projects() {
    let mut env = Env::new().await;
    let other = env.seed(1, 1, false).await;
    let selected = env.seed(0, 2, false).await;
    let project = env.project(0);
    CheckpointRecoverySweep::default()
        .tick(env.state(vec![project]))
        .await
        .unwrap();
    env.assert_state(selected, "review").await;
    env.assert_state(other, "pending").await;
}

#[tokio::test]
async fn absent_and_empty_allowlist_evaluate_all_projects() {
    let mut env = Env::new().await;
    assert!(
        env.fixtures[0]
            .state
            .config
            .checkpoint_recovery_projects
            .is_empty()
    );
    for explicit_empty in [false, true] {
        let base = if explicit_empty { 10 } else { 0 };
        let first = env.seed(0, base + 1, false).await;
        let second = env.seed(1, base + 2, false).await;
        let state = if explicit_empty {
            env.state(vec![])
        } else {
            &env.fixtures[0].state
        };
        CheckpointRecoverySweep::default()
            .tick(state)
            .await
            .unwrap();
        env.assert_state(first, "review").await;
        env.assert_state(second, "review").await;
    }
}

#[tokio::test]
async fn cursor_passes_pending_matches_and_interleaved_other_projects() {
    let mut env = Env::new().await;
    let mut matching = Vec::new();
    let mut other = Vec::new();
    for i in 0..20 {
        other.push(env.seed(1, i * 2 + 1, false).await);
        matching.push(env.seed(0, i * 2 + 2, i < 16).await);
    }
    let mut sweep = CheckpointRecoverySweep::default();
    let project = env.project(0);
    sweep.tick(env.state(vec![project])).await.unwrap();
    for &id in &matching {
        env.assert_state(id, "pending").await;
    }
    sweep.tick(env.state(vec![project])).await.unwrap();
    for (i, &id) in matching.iter().enumerate() {
        env.assert_state(id, if i < 16 { "pending" } else { "review" })
            .await;
    }
    for &id in &other {
        env.assert_state(id, "pending").await;
    }
    // Changing the filter must revisit decisions before the previous cursor.
    let project = env.project(1);
    sweep.tick(env.state(vec![project])).await.unwrap();
    for &id in &other[..16] {
        env.assert_state(id, "review").await;
    }
    sweep.tick(env.state(vec![project])).await.unwrap();
    for &id in &other {
        env.assert_state(id, "review").await;
    }
    // Exhaust the cursor, then confirm wraparound finds an earlier new row.
    sweep.tick(env.state(vec![project])).await.unwrap();
    let earlier = env.seed(1, 0, false).await;
    sweep.tick(env.state(vec![project])).await.unwrap();
    env.assert_state(earlier, "review").await;
}
