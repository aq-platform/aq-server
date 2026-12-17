//! Graph, aq-git and database ports for research batches.
use crate::{
    AppState,
    playbooks::host_adapters::{GatewayGraph, WorkGraph},
};
use aq_research::{
    finish,
    output::{OUTPUT_PATH, OutputError},
    start::{self, Graph},
    summary::Direction,
};
use serde_json::{Value, json};
use uuid::Uuid;

pub use aq_research::finish::Finished;
pub use aq_research::start::{StartBatch, StartRefusal, Timestamp};

pub async fn start_loop(
    state: &AppState,
    project: Uuid,
    source_id: String,
    direction: Direction,
) -> Result<Uuid, StartRefusal> {
    start::start_loop(
        &state.store.pool,
        project,
        source_id,
        direction,
        (state.clock)(),
    )
    .await
}

pub async fn stop_loop(state: &AppState, loop_id: Uuid, reason: &str) -> Result<(), StartRefusal> {
    start::stop_loop(&state.store.pool, loop_id, reason, (state.clock)()).await
}

pub async fn start_batch(state: &AppState, request: StartBatch) -> Result<Uuid, StartRefusal> {
    start::start_batch(&state.store.pool, &GraphPort(state), request, &*state.clock).await
}

pub async fn drive_batch(state: &AppState, batch: Uuid) -> anyhow::Result<()> {
    start::drive_batch(&state.store.pool, &GraphPort(state), batch, &*state.clock).await
}

struct GraphPort<'a>(&'a AppState);

impl GraphPort<'_> {
    fn gateway(&self) -> anyhow::Result<GatewayGraph> {
        self.0
            .agent_access
            .clone()
            .map(GatewayGraph)
            .ok_or_else(|| anyhow::anyhow!("Graph transport unavailable"))
    }
}

#[async_trait::async_trait]
impl Graph for GraphPort<'_> {
    fn valid_request(&self, body: &Value) -> bool {
        crate::agent_access::settlement_request_valid(body)
    }

    async fn node(&self, workspace: Uuid, task: Uuid) -> anyhow::Result<Option<Value>> {
        Ok(self.gateway()?.node(workspace, task).await?)
    }

    async fn mutate(&self, workspace: Uuid, body: Value) -> anyhow::Result<(u16, Value)> {
        Ok(self.gateway()?.mutate(workspace, body).await?)
    }
}

/// One pass over open batches. Returns batches that became finished in this pass.
pub async fn sweep(state: &AppState, now: Timestamp) -> Vec<Finished> {
    finish::sweep(&state.store.pool, &FinishPort(state), now).await
}

/// A research task's output file, [`OUTPUT_PATH`] in the head it last pushed to
/// its task branch, read through aq-git up to the `research_output_max_bytes`
/// Setting.
pub async fn read_output(state: &AppState, task: Uuid) -> Result<Vec<u8>, OutputError> {
    use aq_delivery::offer_source::{BLOB_MAX_BYTES, Blob, blob};
    let unavailable = |error: &dyn std::fmt::Display| {
        tracing::warn!(%task, %error, "research output unavailable");
        OutputError::Unavailable
    };
    let pool = &state.store.pool;
    let source = finish::output_source(pool, task)
        .await
        .map_err(|e| unavailable(&e))?
        .ok_or(OutputError::NotPushed)?;
    let head = source.head.ok_or(OutputError::NotPushed)?;
    let limit = aq_role_settings::driver_limits(pool)
        .await
        .map_err(|e| unavailable(&e))?
        .research_output_max_bytes;
    let limit = u64::from(limit).clamp(1, BLOB_MAX_BYTES);
    let runtime = state
        .source_retention
        .as_ref()
        .ok_or_else(|| unavailable(&"no aq-git socket configured"))?;
    let repository = aq_delivery::source_checks::Repository {
        id: source.repository_id,
        generation: source.binding_generation,
    };
    match blob(
        &runtime.config.git_socket,
        repository,
        &head,
        OUTPUT_PATH,
        limit,
    )
    .await
    {
        Ok(Blob::Content(bytes)) => Ok(bytes),
        Ok(Blob::Missing) => Err(OutputError::NotFound),
        Ok(Blob::TooLarge { .. }) => Err(OutputError::OverLimit { limit }),
        Err(error) => Err(unavailable(&error)),
    }
}

struct FinishPort<'a>(&'a AppState);

#[async_trait::async_trait]
impl finish::Port for FinishPort<'_> {
    async fn node(&self, workspace: Uuid, task: Uuid) -> anyhow::Result<Option<Value>> {
        Graph::node(&GraphPort(self.0), workspace, task).await
    }

    /// The owner's `task.cancel` action, so its running attempt is stopped
    /// as for any owner cancel. One operation per observed task version.
    async fn cancel(&self, project: Uuid, task: Uuid, version: u64) -> anyhow::Result<()> {
        use crate::dashboard_api::actions::{self, ActionRequest, Disposition};
        let state = self.0;
        let owner = owner(state).await?;
        let operation = Uuid::new_v5(&task, format!("aq.research.cancel/{version}").as_bytes());
        let version = version.to_string();
        let request: ActionRequest = serde_json::from_value(json!({
            "operation_id": operation,
            "kind": "task.cancel",
            "subject": {"type": "task", "id": task, "revision": version},
            "expected_versions": {"task": version},
            "reason": "Research batch deadline reached",
            "payload": {"operation_id": operation, "project_id": project, "expected_version": version},
        }))?;
        let registry = actions::existing::registry(state, None, None);
        let done = actions::submit_legacy(state, &registry, &owner, request)
            .await
            .map_err(|error| anyhow::anyhow!("owner task cancel refused: {error:?}"))?;
        anyhow::ensure!(
            done.disposition == Disposition::Confirmed,
            "owner task cancel {:?}",
            done.disposition
        );
        Ok(())
    }

    async fn output(&self, task: Uuid) -> Result<Vec<u8>, OutputError> {
        read_output(self.0, task).await
    }
}

/// The owner a research loop acts as: the configured bootstrap owner, or the
/// installation's only owner.
async fn owner(state: &AppState) -> anyhow::Result<crate::store::User> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM users WHERE role='owner'
           AND ($1::text IS NULL OR lower(email)=lower($1)) ORDER BY id LIMIT 2",
    )
    .bind(state.config.bootstrap.owner_email.as_deref())
    .fetch_all(&state.store.pool)
    .await?;
    let [id] = ids.as_slice() else {
        anyhow::bail!("no single owner to cancel research tasks as");
    };
    state
        .store
        .find_user(*id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("owner removed"))
}
