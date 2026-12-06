//! Baselines supplied by the trusted owner, never by observation ingestion.
use super::*;
use aq_accounting::reconcile::Baseline;

/// Retain an owner-verified fresh-zero or retained-history baseline. The caller
/// must verify the artifact and its counters against the exact counter key
/// before calling this function. A launch or a worker claim is not evidence.
/// Repeated registration is idempotent; changing established evidence fails.
pub async fn register_verified_baseline(
    tx: &mut Transaction<'_, Postgres>,
    baseline: &Baseline,
) -> Result<()> {
    artifact(&baseline.reference).map_err(|_| Error::Invalid)?;
    let body = value(baseline)?;
    sqlx::query("INSERT INTO observation_counter_baselines(counter_key,baseline) VALUES($1,$2) ON CONFLICT DO NOTHING")
        .bind(baseline.counter_key.as_str()).bind(&body).execute(&mut **tx).await?;
    let stored: Value = sqlx::query_scalar(
        "SELECT baseline FROM observation_counter_baselines WHERE counter_key=$1",
    )
    .bind(baseline.counter_key.as_str())
    .fetch_one(&mut **tx)
    .await?;
    if stored != body {
        return Err(Error::Invalid);
    }
    Ok(())
}
