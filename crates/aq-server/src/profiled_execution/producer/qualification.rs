//! Self-repair P45, P46, R16: the project's two check Settings.
//! `sandbox_check` is what startup composition tells agents to run before
//! handing back. `node_check` is what the offer path qualifies nodes with: it
//! tests the node, not the project's main, so a broken main shuts no node out.
use crate::error::AppError;
use uuid::Uuid;

/// The project Setting `project.<project>.<name>` (declared with the scoped
/// playbook Settings in aq-playbook-authoring), or `default` when unset.
async fn setting<T: serde::de::DeserializeOwned>(
    pool: &sqlx::PgPool,
    project: Uuid,
    name: &str,
    default: T,
) -> Result<T, AppError> {
    let value: Option<serde_json::Value> =
        sqlx::query_scalar("SELECT value FROM scoped_playbook_settings WHERE key=$1")
            .bind(format!("project.{project}.{name}"))
            .fetch_optional(pool)
            .await
            .map_err(crate::error::db)?;
    Ok(value
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or(default))
}

/// `project.<id>.sandbox_check`; empty when unset.
pub(super) async fn sandbox_check(
    pool: &sqlx::PgPool,
    project: Uuid,
) -> Result<Vec<String>, AppError> {
    setting(pool, project, "sandbox_check", Vec::new()).await
}

/// Why `node` may not take the selected launch yet, if it may not: it has
/// not passed the project's `node_check` for the harness and this sandbox
/// setup. Queues its qualification job when it has none for its current boot
/// and build, and tells the project's supervisor once when a failure leaves
/// no node qualified.
pub(super) async fn refusal(
    state: &crate::AppState,
    (node, boot): (Uuid, Uuid),
    project: Uuid,
    choice: &aq_selection::ConcreteChoice,
    postgres: bool,
) -> Result<Option<aq_role_settings::refusals::OfferRefusal>, AppError> {
    use aq_environments::qualify::{Gate, Want, gate, untold_failure};
    let pool = &state.store.pool;
    let commands: Vec<String> = setting(pool, project, "node_check", Vec::new()).await?;
    // The default of `project.<id>.node_check_limit_secs`.
    let limit_secs = setting(pool, project, "node_check_limit_secs", 600u64).await?;
    let r = &choice.resources;
    let want = Want {
        node,
        boot,
        project,
        harness: &choice.harness,
        commands: &commands,
        limit_secs,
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
            let told = untold_failure(pool, &want).await;
            if let Some(tail) = told.map_err(crate::error::db)? {
                let body = format!(
                    "No node is qualified for this project: its node_check failed on node {node} \
                     for {}. Tasks wait until a node passes. Fix the node or the check, or empty \
                     project.{project}.node_check to qualify every node. The check runs again when \
                     main moves, the node reboots or updates, or node_check or \
                     node_check_limit_secs changes. Output tail:\n{tail}",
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
