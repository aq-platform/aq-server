//! Schema-66 disposition storage and the two widened release guards.
use super::{Result, StoreError};
use sqlx::{Postgres, Transaction};
const EXTERNAL: &str = include_str!("../../migrations/0251_profiled_external_settlements.sql");
/// Format 356 lets a delivery hold release reclaim a released claim (Task aaa2b304).
const RECLAIM: &str = include_str!("../../migrations/0356_delivery_hold_settlements.sql");
const RECLAIM_FORMAT: u32 = 356;

fn corrupt() -> StoreError {
    StoreError::Corrupt("stopped disposition66 storage drift".into())
}
fn function_body(name: &str) -> Result<&'static str> {
    aq_profiled_state::sql_function_body(
        include_str!("../../migrations/0066_stopped_dispositions.sql"),
        name,
    )
    .ok_or_else(corrupt)
}
pub(super) fn guard_overrides(supported: u32) -> Result<Vec<(&'static str, &'static str)>> {
    let mut guards = super::auto56::guard_overrides(supported)?;
    for name in [
        "profiled_historical_snapshot_guard",
        "settlement_claim_guard",
    ] {
        guards.retain(|(existing, _)| *existing != name);
        let body = if supported >= RECLAIM_FORMAT && name == "profiled_historical_snapshot_guard" {
            aq_profiled_state::sql_function_body(RECLAIM, name).ok_or_else(corrupt)?
        } else if supported >= 251 {
            aq_profiled_state::sql_function_body(EXTERNAL, name).ok_or_else(corrupt)?
        } else {
            function_body(name)?
        };
        guards.push((name, body));
    }
    // Format 102 also admits a stop backed by its lost-attempt release (D2 ruling C).
    if supported >= 102 {
        let name = "profiled_stopped_projection_guard";
        let lost = include_str!("../../migrations/0102_lost_attempt_releases.sql");
        let body = aq_profiled_state::sql_function_body(lost, name).ok_or_else(corrupt)?;
        guards.retain(|(existing, _)| *existing != name);
        guards.push((name, body));
    }
    Ok(guards)
}
pub(super) async fn validate(tx: &mut Transaction<'_, Postgres>, supported: u32) -> Result<()> {
    // Format 133 widens the owner's disposition to a launch closed before it
    // started; format 356 to a stop its lost-attempt release proves.
    let closed = include_str!("../../migrations/0133_abandon_closed_launch.sql");
    let reboot = include_str!("../../migrations/0356_reboot_slot_release_stop.sql");
    for name in [
        "profiled_stopped_disposition_guard",
        "profiled_stopped_disposition_committed",
    ] {
        let body: Option<String> = sqlx::query_scalar("SELECT p.prosrc FROM pg_proc p JOIN pg_language l ON l.oid=p.prolang WHERE p.oid=to_regprocedure($1) AND NOT p.prosecdef AND p.proconfig IS NULL AND l.lanname='plpgsql' AND p.prorettype=to_regtype('trigger')")
            .bind(format!("{name}()")).fetch_optional(&mut **tx).await?;
        let released = (supported >= aq_machine_control::lost::reboot::REBOOT_STOP_FORMAT)
            .then(|| aq_profiled_state::sql_function_body(reboot, name))
            .flatten();
        let widened = released.or_else(|| {
            (supported >= 133)
                .then(|| aq_profiled_state::sql_function_body(closed, name))
                .flatten()
        });
        let expected = match widened {
            Some(body) => body,
            None => function_body(name)?,
        };
        if body.as_deref() != Some(expected) {
            return Err(corrupt());
        }
        let guarded: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_trigger WHERE tgrelid=to_regclass('profiled_stopped_dispositions') AND tgname=$1 AND NOT tgisinternal AND tgenabled='O' AND tgtype=$2 AND tgdeferrable=$3 AND tginitdeferred=$3 AND tgnargs=0 AND tgqual IS NULL AND tgfoid=to_regprocedure($4))")
            .bind(name).bind(if name.ends_with("committed") {5i16} else {31i16})
            .bind(name.ends_with("committed")).bind(format!("{name}()"))
            .fetch_one(&mut **tx).await?;
        if !guarded {
            return Err(corrupt());
        }
    }
    if supported >= 251 {
        validate_external(tx).await?;
    }
    Ok(())
}

async fn validate_external(tx: &mut Transaction<'_, Postgres>) -> Result<()> {
    let expected =
        aq_profiled_state::sql_function_body(EXTERNAL, "profiled_external_settlement_guard")
            .ok_or_else(corrupt)?;
    let guarded: bool = sqlx::query_scalar(
        "SELECT count(*)=3 FROM pg_trigger t JOIN pg_proc p ON p.oid=t.tgfoid
         WHERE t.tgrelid=to_regclass('profiled_external_settlements')
           AND NOT t.tgisinternal AND t.tgenabled='O' AND t.tgnargs=0 AND t.tgqual IS NULL
           AND (
             (t.tgname='profiled_external_settlement_guard' AND t.tgtype=7
              AND p.oid=to_regprocedure('profiled_external_settlement_guard()')
              AND p.prosrc=$1 AND NOT p.prosecdef AND p.proconfig IS NULL)
             OR (t.tgname='profiled_external_settlement_immutable' AND t.tgtype=27
                 AND p.oid=to_regprocedure('delivery_immutable()'))
             OR (t.tgname='profiled_external_settlement_committed' AND t.tgtype=5
                 AND t.tgdeferrable AND t.tginitdeferred
                 AND p.oid=to_regprocedure('profiled_stopped_disposition_committed()'))
           )",
    )
    .bind(expected)
    .fetch_one(&mut **tx)
    .await?;
    if !guarded {
        return Err(corrupt());
    }
    Ok(())
}
