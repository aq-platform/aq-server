//! Frozen reservation-only storage. Startup verifies rather than repairs.
use super::{Result, StoreError};
use sqlx::{Postgres, Row, Transaction};

#[path = "central37_data.rs"]
mod data;
#[path = "central37_schema.rs"]
mod schema;

pub(super) const MIGRATION: &str = include_str!("../../migrations/0037_central_reservations.sql");
pub(super) fn corrupt() -> StoreError {
    StoreError::Corrupt(
        "central reservation storage/guards or retained proofs are inconsistent".into(),
    )
}
pub(super) fn function_body(name: &str, version: u32) -> Result<&'static str> {
    let latest = include_str!("../../migrations/0049_supervisor_reservation_consumption.sql");
    // bold-stone-51: agent-sent supervisor mail extends the source proof.
    let agent = include_str!("../../migrations/0084_agent_supervisor_mail.sql");
    let scoped = include_str!("../../migrations/0109_supervisor_service.sql");
    // Spec 0012 §8: internal work tells a supervisor as the system component.
    let internal = include_str!("../../migrations/0119_internal_work.sql");
    // A handed-off turn that stopped without a reply is terminal.
    let stopped = include_str!("../../migrations/0136_stopped_handoff_consumption.sql");
    // A turn that stopped without a reply holds its mail until it is released.
    let released = include_str!("../../migrations/0137_release_stopped_turn.sql");
    // Rolling retention may delete the oldest supervisor mail.
    let rolling = include_str!("../../migrations/0201_supervisor_inbox.sql");
    const ROLLING_FORMAT: u32 = 201;
    let marker = format!("FUNCTION {name}(");
    let source = [
        (ROLLING_FORMAT, rolling),
        (137, released),
        (136, stopped),
        (119, internal),
        (109, scoped),
        (84, agent),
        (49, latest),
    ]
    .into_iter()
    .find(|(introduced, sql)| version >= *introduced && sql.contains(&marker))
    .map_or(MIGRATION, |(_, sql)| sql);
    aq_profiled_state::sql_function_body(source, name).ok_or_else(corrupt)
}

pub(super) async fn central37_storage_guard(
    tx: &mut Transaction<'_, Postgres>,
    version: u32,
) -> Result<()> {
    schema::validate(tx, version).await?;
    let prior_join_collapse_limit: String =
        sqlx::query_scalar("SELECT current_setting('join_collapse_limit')")
            .fetch_one(&mut **tx)
            .await?;
    // Preserve the proof joins' written order so each retained message is found
    // by ID before the receipt joins examine its body and metadata.
    sqlx::query("SELECT set_config('join_collapse_limit', '1', true)")
        .execute(&mut **tx)
        .await?;
    let validation = data::validate(tx, version).await;
    let restored = sqlx::query("SELECT set_config('join_collapse_limit', $1, true)")
        .bind(prior_join_collapse_limit)
        .execute(&mut **tx)
        .await;
    validation?;
    restored?;
    Ok(())
}

async fn functions(tx: &mut Transaction<'_, Postgres>, version: u32) -> Result<()> {
    for (name, args, returns, language, volatility) in [
        ("central_global_mailbox_key", "", "text", "sql", "s"),
        (
            "central_global_mail_source_valid",
            "uuid",
            "boolean",
            "sql",
            "s",
        ),
        ("guard_central_global_mail", "", "trigger", "plpgsql", "v"),
        (
            "guard_central_reservation_actor",
            "",
            "trigger",
            "plpgsql",
            "v",
        ),
        (
            "guard_central_reservation_state",
            "",
            "trigger",
            "plpgsql",
            "v",
        ),
        (
            "guard_central_reservation_immutable",
            "",
            "trigger",
            "plpgsql",
            "v",
        ),
        (
            "check_central_reservation_consistency",
            "",
            "trigger",
            "plpgsql",
            "v",
        ),
    ]
    .into_iter()
    .chain(
        (version >= 49)
            .then_some([
                (
                    "central_supervisor_turn_complete",
                    "uuid",
                    "boolean",
                    "sql",
                    "s",
                ),
                (
                    "consume_central_supervisor_turn",
                    "",
                    "trigger",
                    "plpgsql",
                    "v",
                ),
            ])
            .into_iter()
            .flatten(),
    ) {
        let row = sqlx::query("SELECT p.prosrc,l.lanname,p.provolatile::text,p.prokind::text,p.prosecdef,p.proretset,p.proisstrict,p.proparallel::text,p.proconfig,format_type(p.prorettype,NULL) AS returns FROM pg_proc p JOIN pg_language l ON l.oid=p.prolang WHERE p.oid=to_regprocedure($1)")
            .bind(format!("{name}({args})")).fetch_optional(&mut **tx).await?;
        let Some(row) = row else {
            return Err(corrupt());
        };
        if row.get::<String, _>("prosrc") != function_body(name, version)?
            || row.get::<String, _>("lanname") != language
            || row.get::<String, _>("provolatile") != volatility
            || row.get::<String, _>("prokind") != "f"
            || row.get::<bool, _>("prosecdef")
            || row.get::<bool, _>("proretset")
            || row.get::<bool, _>("proisstrict")
            || row.get::<String, _>("proparallel") != "u"
            || row.get::<Option<Vec<String>>, _>("proconfig").is_some()
            || row.get::<String, _>("returns") != returns
        {
            return Err(corrupt());
        }
    }
    Ok(())
}
