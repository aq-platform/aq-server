//! Full composed39 attestation, including unchanged result38 origin predicates.
use super::{Result, StoreError, result38};
use sqlx::{Postgres, Row, Transaction};
fn corrupt() -> StoreError {
    StoreError::Corrupt("settlement39 schema, bounds or retained owner joins inconsistent".into())
}
pub(super) async fn validate(tx: &mut Transaction<'_, Postgres>) -> Result<()> {
    validate_composed(tx, 39).await
}
pub(super) async fn validate_phase_absence(tx: &mut Transaction<'_, Postgres>) -> Result<()> {
    validate_composed(tx, 40).await
}
pub(super) async fn validate_compute_reuse(
    tx: &mut Transaction<'_, Postgres>,
    supported: u32,
) -> Result<()> {
    validate_composed(tx, supported).await
}
async fn validate_composed(tx: &mut Transaction<'_, Postgres>, supported: u32) -> Result<()> {
    let mut expected = expected_catalog(supported)?;
    let mut actual: serde_json::Value =
        sqlx::query_scalar(include_str!("settlement39_catalog.sql"))
            .fetch_one(&mut **tx)
            .await?;
    if !aq_history_caps::catalog_matches(&mut expected, &mut actual, supported) {
        return Err(corrupt());
    }
    result38::validate_data(tx).await?;
    // Finite global reservation caps this read at341*128KiB. Bound metadata
    // BEFORE fetching retained JSON; never silently repair or hash only a prefix.
    let size:(i64,i64)=sqlx::query_as("SELECT count(*),COALESCE(sum(octet_length(request::text)+octet_length(receipt::text)+octet_length(evidence::text)),0)::BIGINT FROM (SELECT request,receipt,evidence FROM profiled_settlement_evaluations LIMIT 342) bounded").fetch_one(&mut **tx).await?;
    if size.0 > 341 || size.1 > 67108864 {
        return Err(corrupt());
    }
    let completions:i64=sqlx::query_scalar("SELECT count(*) FROM (SELECT operation_id FROM profiled_task_completions LIMIT 342) bounded").fetch_one(&mut **tx).await?;
    if completions > 341 {
        return Err(corrupt());
    }
    let valid: bool = sqlx::query_scalar(include_str!("settlement39_data.sql"))
        .fetch_one(&mut **tx)
        .await?;
    if !valid {
        return Err(corrupt());
    }
    let rows=sqlx::query("SELECT request,request_digest,receipt,receipt_digest,evidence FROM profiled_settlement_evaluations ORDER BY operation_id LIMIT 342").fetch_all(&mut **tx).await?;
    if rows.len() != size.0 as usize {
        return Err(corrupt());
    }
    for row in rows {
        for (body, digest) in [("request", "request_digest"), ("receipt", "receipt_digest")] {
            let value: serde_json::Value = row.get(body);
            let mut value = value;
            value.sort_all_objects();
            let bytes = serde_json::to_vec(&value).map_err(|_| corrupt())?;
            if aq_admission::Digest::of(&bytes).as_str() != row.get::<String, _>(digest) {
                return Err(corrupt());
            }
        }
        let request: crate::profiled_execution::settlement::EvaluateRequest =
            serde_json::from_value(row.get("request")).map_err(|_| corrupt())?;
        let receipt: crate::profiled_execution::settlement::EvaluationReceipt =
            serde_json::from_value(row.get("receipt")).map_err(|_| corrupt())?;
        if request.operation_id != receipt.operation_id || request.subject != receipt.subject {
            return Err(corrupt());
        }
    }
    Ok(())
}

fn expected_catalog(supported: u32) -> Result<serde_json::Value> {
    let mut expected: serde_json::Value =
        serde_json::from_str(include_str!("settlement39_catalog.json")).map_err(|_| corrupt())?;
    if expected.as_array().is_none_or(Vec::is_empty) {
        return Err(corrupt());
    }
    if supported >= 40 {
        replace_function(
            &mut expected,
            "settlement_claim_guard",
            super::never_granted40::function_body("settlement_claim_guard")?,
        )?;
    }
    if supported >= 41 {
        let name = "profiled_result_origin_valid";
        let body = super::compute41::contract_ids(supported, name)
            .map_or_else(|| super::compute41::function_body(name), Ok)?;
        replace_function(&mut expected, name, body)?;
    }
    // Format 50 widens both claim guards for replacement releases only.
    for (name, body) in super::replacement52::guard_overrides(supported)? {
        replace_function(&mut expected, name, body)?;
    }
    if supported >= 178 {
        // The completion clock trigger observes the guarded transition.
        // Attest both its exact definition and its function body.
        let clock: Vec<serde_json::Value> =
            serde_json::from_str(include_str!("settlement39_performance_catalog.json"))
                .map_err(|_| corrupt())?;
        expected.as_array_mut().ok_or_else(corrupt)?.extend(clock);
    }
    if supported >= 201 {
        // P2 rolling retention changes the guard on mailbox_operations too.
        // Migrations run in every build, so attestation follows the schema
        // version.
        let name = "guard_central_global_mail";
        replace_function(
            &mut expected,
            name,
            aq_profiled_state::sql_function_body(
                include_str!("../../migrations/0201_supervisor_inbox.sql"),
                name,
            )
            .ok_or_else(corrupt)?,
        )?;
    }
    if supported >= 223 {
        let name = "wake_supervisor_followthrough";
        let body = aq_profiled_state::sql_function_body(
            include_str!("../../migrations/0223_supervisor_followthrough.sql"),
            name,
        )
        .ok_or_else(corrupt)?;
        let expected = expected.as_array_mut().ok_or_else(corrupt)?;
        expected.push(serde_json::json!({"kind":"function","name":name,"body":{
            "body":body,"args":"","returns":"trigger","language":"plpgsql","volatility":"v",
            "kind":"f","security_definer":false,"set":false,"strict":false,"parallel":"u","config":null
        }}));
        for (table, trigger, events, kind) in [
            (
                "profiled_result_heads",
                "followthrough_result",
                "INSERT OR UPDATE",
                20,
            ),
            (
                "execution_attempts",
                "followthrough_release",
                "UPDATE OF holds_task",
                16,
            ),
        ] {
            expected.push(serde_json::json!({"kind":"trigger","name":format!("{table}.{trigger}"),"body":{
                "definition":format!("CREATE TRIGGER {trigger} AFTER {events} ON public.{table} FOR EACH STATEMENT EXECUTE FUNCTION {name}()"),
                "enabled":"O","type":kind,"deferrable":false,"deferred":false
            }}));
        }
    }
    if supported >= 251 {
        let indexes: Vec<serde_json::Value> =
            serde_json::from_str(include_str!("settlement39_work_observation_catalog.json"))
                .map_err(|_| corrupt())?;
        expected.as_array_mut().ok_or_else(corrupt)?.extend(indexes);
    }
    if supported >= 300 {
        let indexes: Vec<serde_json::Value> =
            serde_json::from_str(include_str!("settlement39_results_feed_catalog.json"))
                .map_err(|_| corrupt())?;
        expected.as_array_mut().ok_or_else(corrupt)?.extend(indexes);
    }
    const WORKER_BUILD_FORMAT: u32 = 342;
    if supported >= WORKER_BUILD_FORMAT {
        let name = "capture_attempt_worker_build";
        let body = aq_profiled_state::sql_function_body(
            include_str!("../../migrations/0342_attempt_worker_build.sql"),
            name,
        )
        .ok_or_else(corrupt)?;
        expected.as_array_mut().ok_or_else(corrupt)?.extend([
            serde_json::json!({"kind":"column","name":"execution_attempts.worker_build","body":{
                "type":"jsonb","notnull":false,"generated":"","identity":"","default":null
            }}),
            serde_json::json!({"kind":"function","name":name,"body":{
                "body":body,"args":"","returns":"trigger","language":"plpgsql","volatility":"v",
                "kind":"f","security_definer":false,"set":false,"strict":false,"parallel":"u","config":null
            }}),
            serde_json::json!({"kind":"trigger","name":"execution_attempts.attempt_worker_build_capture","body":{
                "definition":"CREATE TRIGGER attempt_worker_build_capture BEFORE INSERT OR UPDATE OF worker_build ON public.execution_attempts FOR EACH ROW EXECUTE FUNCTION capture_attempt_worker_build()",
                "enabled":"O","type":23,"deferrable":false,"deferred":false
            }}),
        ]);
    }
    const MANAGED_CHECKPOINT_FORMAT: u32 = 351;
    if supported >= MANAGED_CHECKPOINT_FORMAT {
        expected.as_array_mut().ok_or_else(corrupt)?.extend([
            serde_json::json!({"kind":"column","name":"source_transfers.checkpoint_sequence","body":{
                "type":"bigint","notnull":false,"generated":"","identity":"","default":null
            }}),
            serde_json::json!({"kind":"constraint","name":"source_transfers.source_transfers_checkpoint_sequence_check","body":{
                "kind":"c","validated":true,"deferrable":false,"deferred":false,
                "definition":"CHECK ((checkpoint_sequence > 0))"
            }}),
            serde_json::json!({"kind":"index","name":"source_transfers_checkpoint_sequence","body":{
                "definition":"CREATE UNIQUE INDEX source_transfers_checkpoint_sequence ON public.source_transfers USING btree (attempt_id, checkpoint_sequence) WHERE (checkpoint_sequence IS NOT NULL)",
                "valid":true,"ready":true,"live":true,"primary":false,"unique":true,"immediate":true,"nulls_not_distinct":false
            }}),
        ]);
    }
    Ok(expected)
}

fn replace_function(catalog: &mut serde_json::Value, name: &str, body: &str) -> Result<()> {
    let row = catalog
        .as_array_mut()
        .ok_or_else(corrupt)?
        .iter_mut()
        .find(|row| row["kind"] == "function" && row["name"] == name)
        .ok_or_else(corrupt)?;
    row["body"]["body"] = body.into();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_overrides_follow_frozen_migration_boundaries() {
        for name in [
            "settlement_claim_guard",
            "profiled_result_origin_valid",
            "guard_central_global_mail",
        ] {
            let mut expected = None;
            for (version, sql) in super::super::MIGRATIONS {
                if let Some(body) = aq_profiled_state::sql_function_body(sql, name) {
                    expected = Some(body);
                }
                if *version < 39 {
                    continue;
                }
                let catalog = expected_catalog(*version as u32).unwrap();
                let row = catalog
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|row| row["kind"] == "function" && row["name"] == name)
                    .unwrap();
                assert_eq!(
                    row["body"]["body"].as_str(),
                    expected,
                    "{name} at {version}"
                );
            }
        }
    }

    #[test]
    fn missing_catalog_function_is_corrupt() {
        let mut catalog = serde_json::json!([{"kind":"table","name":"missing"}]);
        let before = catalog.clone();
        assert!(matches!(
            replace_function(&mut catalog, "missing", "body"),
            Err(StoreError::Corrupt(_))
        ));
        assert_eq!(catalog, before);
    }
}
