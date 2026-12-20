//! Self-repair P45, P46: the project's `sandbox_check` Setting, as startup
//! composition shows it and as the offer path qualifies nodes with it.
use crate::error::AppError;
use uuid::Uuid;

/// `project.<id>.sandbox_check` (declared with the scoped playbook Settings
/// in aq-playbook-authoring); empty when unset.
pub(super) async fn sandbox_check(
    pool: &sqlx::PgPool,
    project: Uuid,
) -> Result<Vec<String>, AppError> {
    let value: Option<serde_json::Value> =
        sqlx::query_scalar("SELECT value FROM scoped_playbook_settings WHERE key=$1")
            .bind(format!("project.{project}.sandbox_check"))
            .fetch_optional(pool)
            .await
            .map_err(crate::error::db)?;
    Ok(value
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default())
}

/// Why `node` may not take the selected launch yet, if it may not: it has
/// not passed the project's `sandbox_check` for the harness at its current
/// boot and build. Queues its qualification job when it has none, and tells
/// the project's supervisor once when a failure leaves no node qualified.
#[cfg(feature = "project_environments")]
pub(super) async fn refusal(
    state: &crate::AppState,
    (node, boot): (Uuid, Uuid),
    project: Uuid,
    choice: &aq_selection::ConcreteChoice,
    postgres: bool,
) -> Result<Option<aq_role_settings::refusals::OfferRefusal>, AppError> {
    use aq_environments::qualify::{Gate, Want, gate, untold_failure};
    let pool = &state.store.pool;
    let commands = sandbox_check(pool, project).await?;
    let r = &choice.resources;
    let want = Want {
        node,
        boot,
        project,
        harness: &choice.harness,
        commands: &commands,
        setup: serde_json::json!({
            "environment": choice.environment,
            "resources": {"cpu_millis": r.cpu_millis, "memory_bytes": r.memory_bytes,
                "process_limit": r.process_limit},
            "postgres": postgres,
        }),
    };
    let output_tail = match gate(pool, &want).await.map_err(crate::error::db)? {
        Gate::Qualified => return Ok(None),
        Gate::Pending => None,
        Gate::Failed(tail) => {
            let told = untold_failure(pool, node, project, &choice.harness).await;
            if let Some(tail) = told.map_err(crate::error::db)? {
                let body = format!(
                    "No node is qualified for this project: its sandbox_check failed on node {node} \
                     for {}. Tasks wait until a node passes. Fix the check or the node, or empty \
                     project.{project}.sandbox_check to qualify every node. Output tail:\n{tail}",
                    choice.harness
                );
                let at = (state.clock)().timestamp_millis().max(1) as u64;
                let sent = crate::agent_access::messaging::global::system_message(
                    pool,
                    Some(project),
                    &body,
                    at,
                );
                if let Err(error) = sent.await {
                    tracing::warn!(%project, %node, ?error, "qualification notice not sent");
                }
            }
            Some(tail)
        }
    };
    Ok(Some(
        aq_role_settings::refusals::OfferRefusal::NodeNotQualified {
            node_id: node,
            harness: choice.harness.clone(),
            output_tail,
        },
    ))
}
