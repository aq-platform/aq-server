//! Graph and database ports for research batch creation.
use crate::{
    AppState,
    playbooks::host_adapters::{GatewayGraph, WorkGraph},
};
use aq_research::{
    start::{self, Graph},
    summary::Direction,
};
use serde_json::Value;
use uuid::Uuid;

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
