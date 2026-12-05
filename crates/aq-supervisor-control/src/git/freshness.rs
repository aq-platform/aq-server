//! A supervisor fetch reads the remote's current `main`.
//!
//! aq-git serves `refs/heads/main` from its own object store, and only
//! `repo.sync` and `repo.retain_ref` move it there. AQ's fast-forward
//! publication moves the remote only, so without a sync a supervisor read the
//! main that aq-git last synced, which can be older than a published result.
//! Before each upload-pack ref advertisement (one per fetch; never for a pack
//! request, and file reads are local to the supervisor's copy), the route
//! syncs and retains `main` with [`MainFollower::refresh`], the refresh offers
//! use. Concurrent and repeated fetches of a repository share refreshes: a
//! fetch that waited while another refresh ran uses it if that refresh began
//! after the fetch arrived, as it then saw everything published before.
use aq_delivery::main_sync::{self, MainFollower, Scope};
use serde_json::Value;
use sqlx::PgPool;
use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};
use uuid::Uuid;

/// The ref a supervisor fetches as `main` (`aq-supervisor-host`'s refspecs).
pub const FOLLOWED: &str = "refs/heads/main";

/// Why a fetch cannot be served current; the message is for the supervisor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stale(pub String);

impl Stale {
    fn new(cause: impl std::fmt::Display) -> Self {
        Self(format!(
            "AQ could not bring this repository's main up to date with its remote ({cause}), \
             so it refused to serve a main that may be stale.\n\
             Retry repo_sync shortly. If this persists, ask the owner to check the project's \
             repository binding, aq-git and the remote."
        ))
    }
}

/// The repositories' refresh gates, shared by every request of one route.
#[derive(Default)]
pub struct Refreshes(Mutex<HashMap<Uuid, Arc<Gate>>>);

#[derive(Default)]
struct Gate {
    /// How many refreshes have started; written only while `last` is held.
    started: AtomicU64,
    /// The `started` count of the newest refresh that succeeded.
    last: tokio::sync::Mutex<u64>,
}

impl Refreshes {
    fn gate(&self, repository: Uuid) -> Arc<Gate> {
        let mut gates = self.0.lock().unwrap_or_else(|poison| poison.into_inner());
        gates.entry(repository).or_default().clone()
    }

    /// Makes aq-git's `main` for `repository` at least as new as the remote's
    /// was when this call began, through `socket` (aq-git's operation socket).
    pub async fn ensure(
        &self,
        pool: &PgPool,
        socket: Option<&Path>,
        clock: impl Fn() -> u64,
        project: Option<Uuid>,
        repository: Uuid,
    ) -> Result<(), Stale> {
        let socket = socket.ok_or_else(|| Stale::new("aq-git's operation socket is not set"))?;
        let gate = self.gate(repository);
        let arrived = gate.started.load(Ordering::SeqCst);
        let mut last = gate.last.lock().await;
        if *last > arrived {
            return Ok(());
        }
        let ticket = gate.started.fetch_add(1, Ordering::SeqCst) + 1;
        let scope = scope(pool, project, repository).await?;
        let limits = main_sync::limits(pool).await.map_err(Stale::new)?;
        MainFollower::new(pool, socket, clock)
            .refresh(&scope, &limits)
            .await
            .map_err(Stale::new)?;
        *last = ticket;
        Ok(())
    }
}

/// The followed-main scope of a binding that names `repository`: the caller's
/// project's, or for the global supervisor the first such project's.
async fn scope(pool: &PgPool, project: Option<Uuid>, repository: Uuid) -> Result<Scope, Stale> {
    let row: Option<(Uuid, Value)> = sqlx::query_as(
        "SELECT project_id,binding FROM project_execution_bindings \
         WHERE binding->>'repository_id'=$1 AND ($2::uuid IS NULL OR project_id=$2) \
         ORDER BY project_id LIMIT 1",
    )
    .bind(repository.to_string())
    .bind(project)
    .fetch_optional(pool)
    .await
    .map_err(|_| Stale::new("the repository binding could not be read"))?;
    let (project, binding) = row.ok_or_else(|| Stale::new("no binding names the repository"))?;
    let generation = binding["repository_binding_generation"]
        .as_u64()
        .filter(|generation| *generation >= 1)
        .ok_or_else(|| Stale::new("the binding has no repository generation"))?;
    Ok(Scope::new(project, repository, generation, FOLLOWED))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_failure_names_its_cause_and_what_to_do() {
        let Stale(message) = Stale::new("aq-git transport unavailable");
        assert!(message.starts_with(
            "AQ could not bring this repository's main up to date with its remote \
             (aq-git transport unavailable)"
        ));
        assert!(message.contains("Retry repo_sync"), "{message}");
        // git shows a text/plain refusal line by line, each as `remote: …`.
        assert_eq!(message.lines().count(), 2, "{message}");
    }

    #[tokio::test]
    async fn without_an_operation_socket_a_fetch_is_refused_before_any_lookup() {
        // A pool that never connects: the socket check comes first.
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://nobody@127.0.0.1:1/none")
            .unwrap();
        let refreshes = Refreshes::default();
        let Stale(message) = refreshes
            .ensure(&pool, None, || 1, None, Uuid::from_u128(1))
            .await
            .unwrap_err();
        assert!(message.contains("operation socket is not set"), "{message}");
    }
}
