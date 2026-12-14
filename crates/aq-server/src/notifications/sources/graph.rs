use super::ReadyNodes;
use crate::notifications::{Error, Result};
use aq_lifecycle_api::Scope;
use serde_json::Value;

#[async_trait::async_trait]
impl ReadyNodes for crate::AppState {
    async fn ready_nodes(&self, scope: &Scope) -> Result<Vec<Value>> {
        let graph = self.agent_access.as_ref().ok_or(Error::Unavailable)?;
        let mut ready = Vec::new();
        let mut cursor = None;
        // Bound work to the episode capacity. A partial projection is
        // retried without acknowledging the source or resolving gates.
        for _ in 0..64 {
            let page = graph
                .scheduling_ready_current(
                    scope.workspace_id,
                    64,
                    cursor.as_deref(),
                    self.clock.as_ref(),
                )
                .await
                .map_err(|_| Error::Unavailable)?;
            ready.extend(page.items.into_iter().map(|r| r.node));
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        if cursor.is_some() {
            return Err(Error::Overloaded);
        }
        Ok(ready)
    }
}
