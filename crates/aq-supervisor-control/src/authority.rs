//! Authentication of supervisor session leases.
use aq_manual_sessions::Error;
use axum::http::StatusCode;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;
type Result<T> = std::result::Result<T, Error>;
#[cfg(not(feature = "supervisor_full_access"))]
pub const SCOPES: [&str; 6] = [
    "graph.read",
    "graph.write",
    "enqueue",
    "messaging",
    "decisions",
    "settings",
];
#[cfg(feature = "supervisor_full_access")]
pub const SCOPES: [&str; 7] = [
    "graph.read",
    "graph.write",
    "enqueue",
    "messaging",
    "decisions",
    "settings",
    "owner",
];
/// The only identity a supervisor credential grants. No worker, task or attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SupervisorPrincipal {
    pub actor_id: Uuid,
    pub generation: u64,
    pub session_id: Uuid,
    pub scopes: Vec<String>,
    pub project_id: Option<Uuid>,
}
impl SupervisorPrincipal {
    /// Whether this principal, journaling as `user`, may enqueue in `project`.
    pub fn may_enqueue(&self, user: Uuid, project: Uuid) -> bool {
        user == self.session_id
            && self.scopes.iter().any(|s| s == "enqueue")
            && self.project_id.is_none_or(|id| id == project)
    }
}

fn rejected() -> Error {
    Error(StatusCode::UNAUTHORIZED, "supervisor credential rejected")
}
pub async fn authenticate(
    pool: &PgPool,
    bearer: &str,
    scope: &str,
    at_ms: u64,
) -> Result<SupervisorPrincipal> {
    let mut tx = pool.begin().await?;
    let principal = authenticate_in_transaction(pool, &mut tx, bearer, scope, at_ms).await?;
    tx.commit().await?;
    Ok(principal)
}
pub async fn authenticate_in_transaction(
    _pool: &PgPool,
    tx: &mut Transaction<'_, Postgres>,
    bearer: &str,
    scope: &str,
    at_ms: u64,
) -> Result<SupervisorPrincipal> {
    crate::session::authenticate(tx, bearer, scope, at_ms)
        .await?
        .ok_or_else(rejected)
}
#[cfg(all(test, feature = "supervisor_full_access"))]
mod tests {
    use super::SCOPES;

    #[test]
    fn scopes_include_owner_when_flagged() {
        assert!(SCOPES.contains(&"owner"));
        assert_eq!(SCOPES.len(), 7);
    }
}
