//! Sanitized configured accounts; collection lives outside the server crate.
use crate::{AppState, authz::RequireOwner, error::AppError, intelligence::config::LoadedRegistry};
pub use aq_provider_quota::Account;
use axum::{Json, Router, extract::State, routing::get};
pub(crate) fn project(
    registry: Option<&LoadedRegistry>,
    now: u64,
) -> aq_provider_quota::inventory::Accounts {
    aq_provider_quota::inventory::project(
        registry.map(|r| r.config.revision),
        registry.map_or(&[], |r| &r.credentials),
        now,
    )
}
/// The inventory's copy of a credential's sign-in state.
pub(crate) fn quota_sign_in(sign_in: aq_login_store::sign_in::SignIn) -> aq_provider_quota::SignIn {
    let ms = |at: Option<i64>| at.and_then(|at| u64::try_from(at).ok());
    aq_provider_quota::SignIn {
        state: sign_in.state.code(),
        reason: sign_in.reason.map(|r| r.code()),
        evidence_at_ms: ms(sign_in.evidence_at_ms),
        fresh_until_ms: ms(sign_in.fresh_until_ms),
    }
}
/// [`project`] plus the typed `needs_reload` state of each credential profile
/// (and its account) whose stored login the provider refused
/// (`provider.credential.reload` clears it), and the sign-in state of each
/// profile and account (`aq_login_store::sign_in`).
pub(crate) async fn project_with_state(
    state: &AppState,
    now: u64,
) -> Result<aq_provider_quota::inventory::Accounts, AppError> {
    let registry = state.intelligence();
    let registry = registry.as_deref();
    let mut accounts = project(registry, now);
    let Some(registry) = registry else {
        return Ok(accounts);
    };
    let mut conn = state.store.pool.acquire().await.map_err(crate::error::db)?;
    let now_ms = i64::try_from(now).map_err(|_| AppError::Internal)?;
    let signs = aq_login_store::sign_in::states(&mut conn, registry, now_ms).await?;
    for (credential, sign_in) in registry.credentials.iter().zip(signs) {
        aq_provider_quota::inventory::set_sign_in(
            &mut accounts,
            (&credential.provider, &credential.account_reference),
            (
                &aq_login_store::identity(&credential.profile),
                credential.revision,
            ),
            quota_sign_in(sign_in),
        );
    }
    aq_provider_quota::inventory::summarize_sign_in(&mut accounts);
    accounts.sign_in_fresh_for_ms = Some(aq_login_store::sign_in::FRESH_FOR_MS as u64);
    for marked in aq_login_store::rotation::needs_reload(&mut conn, registry).await? {
        let credential = &registry.credentials[marked.index];
        aq_provider_quota::inventory::mark_needs_reload(
            &mut accounts,
            (&credential.provider, &credential.account_reference),
            (
                &aq_login_store::identity(&credential.profile),
                credential.revision,
            ),
            (
                marked.reason.code(),
                u64::try_from(marked.marked_at_ms).unwrap_or(0),
            ),
        );
    }
    Ok(accounts)
}
async fn read(
    State(state): State<AppState>,
    RequireOwner(_): RequireOwner,
) -> Result<impl axum::response::IntoResponse, AppError> {
    let time = u64::try_from((state.clock)().timestamp_millis())
        .ok()
        .filter(|value| *value > 0)
        .ok_or(AppError::Internal)?;
    Ok((
        [("Cache-Control", "private, no-store")],
        Json(project_with_state(&state, time).await?),
    ))
}
pub fn routes() -> Router<AppState> {
    Router::new().route("/api/human/provider-accounts", get(read))
}
