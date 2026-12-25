//! Sign-in state of provider records (`aq_login_store::sign_in`), served by
//! `provider.list`, `provider.show` and `provider.login.import`. Each record
//! gets a `sign_in` object; list and show also answer `server_time_ms`,
//! `sign_in_fresh_for_ms` and `sign_in_contract`. Typed state only: never a
//! login byte, path, fingerprint or provider response text.
use super::{Snapshot, current, now};
use crate::{
    AppState,
    error::{AppError, db},
};
use aq_login_store::sign_in::{self, Evidence, SignIn};
use aq_provider_records::Record;
use serde_json::{Value, json};
use uuid::Uuid;

/// The registry index of `record`'s credential in `snapshot`.
fn index(snapshot: &Snapshot, record: &Record) -> Option<usize> {
    let profile = record.profile().ok()?;
    let registry = snapshot.registry.as_ref()?;
    registry
        .credentials
        .iter()
        .position(|c| c.profile == profile)
}

/// A record whose credential is not in the live registry serves no login.
fn absent(record: &Record, now_ms: i64) -> SignIn {
    let login = !matches!(
        record.spec.credential_kind.as_str(),
        "api_key" | aq_provider_records::NONE_KIND
    );
    sign_in::derive(
        Evidence {
            login,
            ..Evidence::default()
        },
        now_ms,
    )
}

/// The sign-in state of every record of `snapshot`, by record ID.
async fn states(
    state: &AppState,
    snapshot: &Snapshot,
    now_ms: i64,
) -> Result<Vec<(Uuid, SignIn)>, AppError> {
    let all = match &snapshot.registry {
        Some(registry) => {
            let mut conn = state.store.pool.acquire().await.map_err(db)?;
            sign_in::states(&mut conn, registry, now_ms).await?
        }
        None => Vec::new(),
    };
    Ok((snapshot.records.iter())
        .map(|record| {
            let found = index(snapshot, record).and_then(|i| all.get(i).copied());
            (record.id, found.unwrap_or_else(|| absent(record, now_ms)))
        })
        .collect())
}

fn envelope(value: &mut Value, now_ms: i64) {
    value["server_time_ms"] = json!(now_ms);
    value["sign_in_fresh_for_ms"] = json!(sign_in::FRESH_FOR_MS);
    value["sign_in_contract"] = json!(sign_in::CONTRACT);
}

/// Adds `sign_in` to each record of a `provider.list` answer.
pub(super) async fn list(
    state: &AppState,
    snapshot: &Snapshot,
    value: &mut Value,
) -> Result<(), AppError> {
    let now_ms = now(state)?;
    let signs = states(state, snapshot, now_ms).await?;
    if let Some(records) = value["records"].as_array_mut() {
        for (record, (_, sign_in)) in records.iter_mut().zip(signs) {
            record["sign_in"] = json!(sign_in);
        }
    }
    envelope(value, now_ms);
    Ok(())
}

/// Adds `sign_in` to a `provider.show` answer for `record_id`.
pub(super) async fn show(
    state: &AppState,
    snapshot: &Snapshot,
    record_id: Uuid,
    value: &mut Value,
) -> Result<(), AppError> {
    let now_ms = now(state)?;
    let signs = states(state, snapshot, now_ms).await?;
    let found = signs.into_iter().find(|(id, _)| *id == record_id);
    value["sign_in"] = json!(found.map(|(_, s)| s));
    envelope(value, now_ms);
    Ok(())
}

/// After an import: probe the newest login when it has no current evidence
/// (a new version always has none; a replay of a probed import does not probe
/// again) and answer the record's current state as `sign_in`. The import's
/// stored receipt stays metadata only.
pub(super) async fn after_import(state: &AppState, response: &mut Value) -> Result<(), AppError> {
    let Some(record_id) = response["record_id"]
        .as_str()
        .and_then(|id| id.parse::<Uuid>().ok())
    else {
        return Ok(());
    };
    let snapshot = current(state).await?;
    let Some(record) = snapshot.records.iter().find(|r| r.id == record_id) else {
        return Ok(());
    };
    let now_ms = now(state)?;
    let sign_in = match (index(&snapshot, record), &snapshot.registry) {
        (Some(index), Some(registry)) => {
            sign_in::validate_if_due(&state.store.pool, registry, index, now_ms).await?
        }
        _ => absent(record, now_ms),
    };
    response["sign_in"] = json!(sign_in);
    Ok(())
}
