//! Per-node evidence for a hosted Git and PostgreSQL workspace, as the task
//! admission inspection reports it. Each component names its own exclusion or
//! the evidence that is unavailable, with the node, its boot and the
//! observation times, so an unqualified node is visibly not admitted.
//!
//! The components follow the offer path's own checks: the node's qualified
//! boot (the operator's multi-UID rootless qualification), the DockerLocal
//! runtime with container confinement and workspace bind paths advertised by
//! the node's latest poll on that boot, and the admitted PostgreSQL 17
//! template ready on that boot.
//!
//! Admission does not reserve a slot. Each node also reports the slots its
//! latest polls on that boot advertised, so a qualified node with no idle
//! slot is visible next to its admission.
use super::{Catalog, PgPool, Uuid, WorkerScope, hosted_template_ready};
use aq_machine_control::worker_runtime;
use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ComponentState {
    Ready,
    /// Evidence shows the node cannot serve this component.
    Excluded,
    /// The evidence needed to decide is missing or stale.
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Component {
    pub component: &'static str,
    pub state: ComponentState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_at_ms: Option<i64>,
}

impl Component {
    fn ready(component: &'static str, observed_at_ms: Option<i64>) -> Self {
        Self {
            component,
            state: ComponentState::Ready,
            evidence: None,
            observed_at_ms,
        }
    }
    fn not(component: &'static str, state: ComponentState, evidence: &'static str) -> Self {
        Self {
            component,
            state,
            evidence: Some(evidence),
            observed_at_ms: None,
        }
    }
    pub fn is_ready(&self) -> bool {
        self.state == ComponentState::Ready
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NodeEvidence {
    pub node_id: Uuid,
    /// The boot of the node's latest inventory report.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub boot_id: Option<Uuid>,
    /// The boot the operator qualified for hosted workspaces.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub qualified_boot_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inventory_observed_at_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inventory_expires_at_ms: Option<i64>,
    /// The inventory is unexpired at the inspection time.
    pub fresh: bool,
    /// Every component is ready: the offer path may admit the task here.
    pub admitted: bool,
    pub components: Vec<Component>,
    /// The most available slots any slot of the node advertised in its latest
    /// poll on this boot within the online window. Zero: no slot is idle.
    /// Absent: no such poll in this server process.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available_slots: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slots_observed_at_ms: Option<i64>,
}

/// node, inventory boot, observed and expiry times, harnesses, registered boot, online.
type InventoryRow = (
    Uuid,
    Option<Uuid>,
    Option<i64>,
    Option<i64>,
    Option<Value>,
    Option<String>,
    bool,
);

/// Evidence for every node eligible for the project in `scope`.
pub async fn inspect(
    pool: &PgPool,
    scope: WorkerScope<'_>,
    catalog: &Catalog<'_>,
    environment: &str,
    now_ms: i64,
) -> sqlx::Result<Vec<NodeEvidence>> {
    let online_after = now_ms.saturating_sub(
        i64::try_from(scope.offline_after_secs)
            .unwrap_or(i64::MAX)
            .saturating_mul(1000),
    );
    let rows: Vec<InventoryRow> = sqlx::query_as(
        "SELECT n.id, s.boot_id, (s.snapshot->>'observed_at_ms')::bigint,
                    (s.snapshot->>'expires_at_ms')::bigint, s.snapshot->'harnesses',
                    e.state#>>'{identity,boot_id}',
                    n.last_seen_at >= to_timestamp($1::bigint / 1000.0)
             FROM nodes n
             LEFT JOIN intelligence_node_snapshots s ON s.node_id=n.id
                AND s.snapshot#>>'{target,kind}'='worker'
                AND s.snapshot#>>'{target,node_id}'=n.id::text
             LEFT JOIN execution_nodes e ON e.node_id=n.id
             WHERE n.revoked_at IS NULL
             ORDER BY n.id",
    )
    .bind(online_after)
    .fetch_all(pool)
    .await?;
    let mut nodes = Vec::new();
    let mut db = pool.acquire().await?;
    for (node, boot, observed, expires, harnesses, registered, online) in rows {
        if !scope.binding.eligible_node(scope.projects, node) {
            continue;
        }
        let qualified = scope.projects.hosted_git_postgres_nodes.get(&node).copied();
        let fresh = matches!((observed, expires), (Some(o), Some(e)) if o <= now_ms && now_ms < e);
        let held = aq_machine_control::offer_hold(&mut db, node)
            .await
            .map_err(|_| sqlx::Error::Protocol("cannot verify worker eligibility".into()))?
            .is_some();
        use ComponentState::{Excluded, Unavailable};
        let inventory = match boot {
            None => Component::not("inventory", Unavailable, "inventory_missing"),
            Some(_) if !fresh => Component::not("inventory", Unavailable, "inventory_expired"),
            Some(boot) if registered.as_deref() != Some(boot.to_string().as_str()) => {
                Component::not("inventory", Unavailable, "boot_not_registered")
            }
            Some(_) if !online => Component::not("inventory", Unavailable, "node_offline"),
            Some(_) if held => Component::not("inventory", Excluded, "node_offer_hold"),
            Some(_) => Component::ready("inventory", observed),
        };
        let qualification = match (qualified, boot) {
            (None, _) => Component::not("qualified_boot", Excluded, "node_not_qualified"),
            (Some(_), None) => Component::not("qualified_boot", Unavailable, "boot_unknown"),
            (Some(q), Some(b)) if q != b => {
                Component::not("qualified_boot", Excluded, "qualified_boot_differs")
            }
            (Some(_), Some(_)) => Component::ready("qualified_boot", None),
        };
        let runtime = worker_runtime::recall(node).filter(|r| Some(r.boot) == boot);
        let docker = match runtime {
            None => Component::not(
                "docker_local_bind_paths",
                Unavailable,
                "no_poll_on_current_boot",
            ),
            Some(r) if r.observed_at_ms < online_after => {
                Component::not("docker_local_bind_paths", Unavailable, "poll_stale")
            }
            Some(r) if !r.docker_local => Component::not(
                "docker_local_bind_paths",
                Excluded,
                "backend_not_docker_local",
            ),
            Some(r) if !r.container => Component::not(
                "docker_local_bind_paths",
                Excluded,
                "container_confinement_unavailable",
            ),
            Some(r) if !r.workspace_bind_paths => Component::not(
                "docker_local_bind_paths",
                Excluded,
                "workspace_bind_paths_unadvertised",
            ),
            Some(r) => Component::ready("docker_local_bind_paths", Some(r.observed_at_ms)),
        };
        let template = template(
            pool,
            scope,
            catalog,
            environment,
            node,
            boot,
            harnesses.as_ref(),
        )
        .await?;
        let components = vec![inventory, qualification, docker, template];
        let polls: Vec<_> = worker_runtime::slot_polls(node)
            .into_iter()
            .filter(|p| Some(p.boot) == boot && p.observed_at_ms >= online_after)
            .collect();
        nodes.push(NodeEvidence {
            available_slots: polls.iter().map(|p| p.available).max(),
            slots_observed_at_ms: polls.iter().map(|p| p.observed_at_ms).max(),
            node_id: node,
            boot_id: boot,
            qualified_boot_id: qualified,
            inventory_observed_at_ms: observed,
            inventory_expires_at_ms: expires,
            fresh,
            admitted: components.iter().all(Component::is_ready),
            components,
        });
    }
    Ok(nodes)
}

async fn template(
    pool: &PgPool,
    scope: WorkerScope<'_>,
    catalog: &Catalog<'_>,
    environment: &str,
    node: Uuid,
    boot: Option<Uuid>,
    harnesses: Option<&Value>,
) -> sqlx::Result<Component> {
    use ComponentState::{Excluded, Unavailable};
    const NAME: &str = "postgres_template";
    if !scope
        .binding
        .allowed_environments
        .iter()
        .any(|e| e == environment)
    {
        return Ok(Component::not(NAME, Excluded, "environment_not_allowed"));
    }
    let Some(boot) = boot else {
        return Ok(Component::not(NAME, Unavailable, "inventory_missing"));
    };
    let container = aq_selection::ConfinementMode::Container.capability();
    let listed = harnesses
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|h| serde_json::from_value::<aq_selection::InstalledHarness>(h.clone()).ok())
        .filter(|h| catalog.is_admitted(environment, &h.environment))
        .collect::<Vec<_>>();
    let Some(harness) = listed.iter().find(|h| {
        h.capabilities
            .iter()
            .any(|c| c.id.as_str() == container && c.version == 1)
    }) else {
        return Ok(Component::not(
            NAME,
            Excluded,
            if listed.is_empty() {
                "environment_not_listed"
            } else {
                "harness_container_unavailable"
            },
        ));
    };
    if !hosted_template_ready(
        pool,
        node,
        boot,
        scope.binding.project_id,
        &harness.environment,
    )
    .await?
    {
        return Ok(Component::not(NAME, Excluded, "template_not_ready_on_boot"));
    }
    Ok(Component::ready(NAME, None))
}
