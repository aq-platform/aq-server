//! Revisioned task capture policies through the existing owner/supervisor action boundary.
use super::{
    ReadRuntime,
    graph_actions::{Claim, OwnerRead},
};
use crate::dashboard_api::{
    actions::{ActionKind, ActionRequest, Operation, Outcome, Registry, existing},
    contract::Scope,
    errors::ApiError,
};
use crate::{AppState, milestones::Limits, store::User};
use aq_dashboard_contract::feedback_contract::{CaptureRequirement, Viewport};
use async_trait::async_trait;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MilestoneCaptureInput {
    pub kind: String,
    pub description: String,
    pub count: u16,
}
#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Set {
    pub operation_id: Uuid,
    pub project_id: Uuid,
    pub expected_version: String,
    /// null clears the milestone; [] means summary only.
    pub requirements: Option<Vec<MilestoneCaptureInput>>,
}
pub struct Milestone;
pub(crate) fn register(r: &mut Registry) {
    r.register(Milestone).expect("milestone action");
}
pub(crate) fn schemas(r: &mut Registry) {
    r.register_schema::<Milestone>().expect("milestone schema");
}
fn confirmed(task: Uuid, revision: i64) -> Outcome {
    Outcome::confirmed(
        vec![existing::entity(
            "capture_policy",
            task,
            Some(revision.to_string()),
        )],
        vec![existing::entity("task", task, None)],
    )
}
#[async_trait]
impl ActionKind for Milestone {
    type Payload = Set;
    const KIND: &'static str = "task.milestone.set";
    const GRANT: &'static str = "project.admin";
    const TARGET: aq_command_registry::TargetRule = aq_command_registry::TargetRule::Subject;
    async fn authorize(
        &self,
        state: &AppState,
        user: &User,
        request: &ActionRequest,
        p: &Set,
    ) -> Result<Scope, ApiError> {
        let limits = Limits::load(&state.store.pool)
            .await
            .map_err(ApiError::from)?;
        if let Some(rs) = &p.requirements {
            let total: usize = rs.iter().map(|r| usize::from(r.count)).sum::<usize>()
                + usize::from(
                    rs.iter().any(|r| r.kind == "video") && rs.iter().all(|r| r.kind != "image"),
                );
            if total > limits.media_count
                || rs.iter().any(|r| {
                    !matches!(r.kind.as_str(), "image" | "video")
                        || r.count == 0
                        || r.description.trim().is_empty()
                        || r.description.len() > limits.requirement_bytes
                        || r.description.contains(['\n', '\r'])
                })
            {
                return Err(ApiError::new(
                    axum::http::StatusCode::BAD_REQUEST,
                    "invalid_capture_requirements",
                    "Use image or video, a one-line description and a positive count within the presentation Settings.",
                ));
            }
        }
        OwnerRead {
            state,
            runtime: &ReadRuntime::new(state),
            user,
        }
        .admit(
            request,
            Claim {
                operation: p.operation_id,
                project: p.project_id,
                entity: "task",
                expected: &p.expected_version,
                tasks: &[],
            },
        )
        .await?;
        Ok(Scope::Project {
            project_id: p.project_id,
        })
    }
    async fn authorize_lookup(
        &self,
        state: &AppState,
        user: &User,
        scope: &Scope,
        op: Option<&Operation>,
    ) -> Result<(), ApiError> {
        OwnerRead {
            state,
            runtime: &ReadRuntime::new(state),
            user,
        }
        .lookup(scope, op, "task")
        .await
    }
    async fn reconcile(
        &self,
        state: &AppState,
        _: &User,
        op: &Operation,
    ) -> Result<Option<Outcome>, ApiError> {
        let row: Option<(Uuid, i64)> = sqlx::query_as(
            "SELECT task_id,revision FROM result_milestone_operations WHERE operation_id=$1",
        )
        .bind(op.operation_id)
        .fetch_optional(&state.store.pool)
        .await?;
        Ok(row.map(|(task, revision)| confirmed(task, revision)))
    }
    async fn execute(
        &self,
        state: &AppState,
        user: &User,
        request: &ActionRequest,
        p: Set,
    ) -> Outcome {
        let Ok(task) = request.subject.id.parse::<Uuid>() else {
            return Outcome::unknown();
        };
        let current = super::detail(
            state,
            &ReadRuntime::new(state),
            user.clone(),
            (p.project_id, task),
            "task",
            None,
            None,
        )
        .await;
        match current {
            Ok(current) if current.0.data["version"] == json!(p.expected_version) => {}
            Ok(_) => return Outcome::conflict(Default::default()),
            Err(_) => return Outcome::unknown(),
        }
        let run = async {
            let mut tx = state.store.pool.begin().await?;
            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
                .bind(format!("milestone:{task}"))
                .execute(&mut *tx)
                .await?;
            let revision: i64 = sqlx::query_scalar("SELECT COALESCE(max(revision),0)+1 FROM result_task_policies WHERE project_id=$1 AND task_id=$2").bind(p.project_id).bind(task).fetch_one(&mut *tx).await?;
            let active = p.requirements.is_some();
            let requirements: Vec<_> = p
                .requirements
                .unwrap_or_default()
                .into_iter()
                .enumerate()
                .map(|(i, r)| CaptureRequirement {
                    id: format!("capture-{}", i + 1),
                    policy_revision: revision.to_string(),
                    kind: r.kind,
                    scenario: r.description,
                    steps: vec![],
                    viewport: Viewport {
                        width_css: 1280,
                        height_css: 720,
                        dpr_milli: 1000,
                    },
                    environment: format!("milestone:capture-{}", i + 1),
                    count: r.count,
                    required: true,
                    applicability: "always".into(),
                    gate_binding: "delivery_playbook".into(),
                })
                .collect();
            sqlx::query("INSERT INTO result_task_policies(project_id,task_id,revision,requirements,active) VALUES($1,$2,$3,$4,$5)").bind(p.project_id).bind(task).bind(revision).bind(json!(requirements)).bind(active).execute(&mut *tx).await?;
            sqlx::query("INSERT INTO result_milestone_operations(operation_id,task_id,revision) VALUES($1,$2,$3)").bind(p.operation_id).bind(task).bind(revision).execute(&mut *tx).await?;
            tx.commit().await?;
            Ok::<_, sqlx::Error>(revision)
        };
        run.await
            .map_or_else(|_| Outcome::unknown(), |revision| confirmed(task, revision))
    }
}
