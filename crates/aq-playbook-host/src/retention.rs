//! Rolling deletion of aq-server's finished playbook bridge rows
//! (architecture 0006: no lifetime caps; old records are deleted).
//!
//! `[playbooks.retention]`: each table keeps the newest `keep_finished`
//! finished rows of a namespace generation; one pass deletes at most
//! `delete_batch` older ones. Rows of work in progress never match: pending,
//! held or unknown rows, running operations, unanswered decisions, unexpired
//! scans, unsent notifications, open finding episodes. The aq-server drive
//! runs one statement after each quantum, in turn, outside the driver gate
//! that admits and ticks runs; a pass's failure never reads as the quantum's
//! capacity being exhausted (task 38ec75aa). [`Report`] keeps the last pass
//! of each table for `playbook.status`.
//!
//! Each statement binds `$1` namespace id, `$2` generation, `$3`
//! keep_finished, `$4` delete_batch and `$5` the server clock (ms).
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// `[playbooks.retention]`; defaults keep 10,000 finished rows per table and
/// delete at most 500 per pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Retention {
    pub keep_finished: u64,
    pub delete_batch: u64,
}
impl Default for Retention {
    fn default() -> Self {
        Self {
            keep_finished: 10_000,
            delete_batch: 500,
        }
    }
}
impl Retention {
    /// Both positive: keeping nothing would delete what idempotent replay
    /// reads, and a pass that deletes nothing never drains. No upper bound.
    pub fn valid(&self) -> bool {
        self.bounds().is_some()
    }
    /// `(keep_finished, delete_batch)` as SQL bigints.
    pub fn bounds(&self) -> Option<(i64, i64)> {
        let keep = i64::try_from(self.keep_finished).ok()?;
        let batch = i64::try_from(self.delete_batch).ok()?;
        (keep > 0 && batch > 0).then_some((keep, batch))
    }
}

/// `(table, statement)` in the order the drive takes them.
pub const TABLES: [(&str, &str); 9] = [
    // Settled events: accepted and fanned out. Producers dedupe on their own
    // source (graph and settlement rows are acknowledged with the engine
    // acceptance, decisions when copied, host-bridge events with their effect).
    (
        "playbook_outbox",
        "DELETE FROM playbook_outbox WHERE (namespace_id,generation,producer,event_id) IN (SELECT namespace_id,generation,producer,event_id FROM (SELECT namespace_id,generation,producer,event_id,plugin_retain_until_ms FROM playbook_outbox WHERE namespace_id=$1 AND generation=$2 AND status='engine_accepted' AND fanout_complete ORDER BY sequence DESC OFFSET $3) candidates WHERE plugin_retain_until_ms IS NULL OR plugin_retain_until_ms<=$5 LIMIT $4) AND $5::bigint>0",
    ),
    // Accepted admissions, once their grant can no longer admit: a repeat of
    // a deleted request id is then refused (expired or revoked grant).
    (
        "playbook_admissions",
        "DELETE FROM playbook_admissions WHERE (namespace_id,generation,request_id) IN (SELECT a.namespace_id,a.generation,a.request_id FROM (SELECT namespace_id,generation,request_id,grant_id,grant_revision FROM playbook_admissions WHERE namespace_id=$1 AND generation=$2 AND status='engine_accepted' ORDER BY created_at_ms DESC,request_id DESC OFFSET $3) a JOIN playbook_grants g ON g.grant_id=a.grant_id WHERE g.revoked_at_ms IS NOT NULL OR g.expires_at_ms<=$5 OR g.revision<>a.grant_revision LIMIT $4)",
    ),
    // Recorded effects of finished runs (the run and its root are in the
    // engine's history, migration 0128): until then the engine may still ask
    // for the result (reconcile after a lost acknowledgement). Also never one
    // whose operation is still running, nor an accepted review decision
    // (handle and subject) not yet final and copied.
    //
    // A pass skips the newest keep_finished finished effects in the index
    // (migration 0344), takes the next delete_batch, newest first, and
    // deletes those of them that nothing above keeps. It reads about
    // keep_finished index entries and checks at most delete_batch effects,
    // however many are kept or wait to be deleted. It used to check every
    // finished effect of the generation before the OFFSET, so on a delivery
    // backlog a pass ran past the bridge's 2 s statement timeout, deleted
    // nothing and the next one was slower (task 38ec75aa). A kept effect among
    // the newest keep_finished counts towards them.
    (
        "playbook_effects",
        "DELETE FROM playbook_effects WHERE (namespace_id,generation,intent_id) IN (\
         SELECT e.namespace_id,e.generation,e.intent_id FROM (\
         SELECT f.namespace_id,f.generation,f.intent_id,f.run_id,f.status,f.command_name,f.receipt FROM playbook_effects f \
         WHERE f.namespace_id=$1 AND f.generation=$2 AND f.status<>'pending' \
         AND (f.created_at_ms,f.intent_id)<=(SELECT c.created_at_ms,c.intent_id FROM playbook_effects c \
          WHERE c.namespace_id=$1 AND c.generation=$2 AND c.status<>'pending' \
          ORDER BY c.created_at_ms DESC,c.intent_id DESC OFFSET $3 LIMIT 1) \
         ORDER BY f.created_at_ms DESC,f.intent_id DESC LIMIT $4) e \
         WHERE playbook_run_finished($1,$2,e.run_id) \
         AND NOT EXISTS(SELECT 1 FROM playbook_host_operations o WHERE o.namespace_id=e.namespace_id \
          AND o.generation=e.generation AND o.intent_id=e.intent_id AND o.status='running') \
         AND (e.status<>'accepted' OR e.command_name<>'decision.request' OR e.receipt->'subject' IS NULL \
          OR (EXISTS(SELECT 1 FROM human_decision_finality f WHERE f.decision_id=(e.receipt->>'handle')::uuid) \
          AND NOT EXISTS(SELECT 1 FROM review_owner_outbox r \
           WHERE r.decision_id=(e.receipt->>'handle')::uuid AND NOT r.acknowledged)))) \
         AND $5::bigint>0",
    ),
    (
        "playbook_cancellations",
        "DELETE FROM playbook_cancellations WHERE (namespace_id,generation,cancellation_key) IN (SELECT namespace_id,generation,cancellation_key FROM playbook_cancellations WHERE namespace_id=$1 AND generation=$2 AND disposition IN ('confirmed','too_late','refused') ORDER BY created_at_ms DESC,cancellation_key DESC OFFSET $3 LIMIT $4) AND $5::bigint>0",
    ),
    (
        "playbook_host_operations",
        // A completed operation is evidence candidate.publish reads: kept
        // while the run that requested it is not finished. A publication a
        // retained result's immutable fences name (migrations 0189 and 0212)
        // is kept for good: deleting it violated their foreign keys, so every
        // pass of this table failed with playbook_storage_unknown and nothing
        // was deleted (task 5d1e2f30).
        //
        // A pass skips the newest keep_finished finished operations in the
        // index (migration 0314), takes the next delete_batch, newest first,
        // and deletes those of them that nothing above keeps. It reads about
        // keep_finished index entries and checks at most delete_batch
        // operations, however many are kept or wait to be deleted. It used to
        // check every operation and effect of the generation first: 3.7 s at
        // 60,000 operations, past the bridge's 2 s statement timeout, so a
        // pass deleted nothing and the next one was slower (task 90800000).
        // A kept operation among the newest keep_finished counts towards them.
        "DELETE FROM playbook_host_operations WHERE operation_id IN (SELECT o.operation_id FROM (\
         SELECT f.operation_id,f.namespace_id,f.generation,f.intent_id FROM playbook_host_operations f WHERE f.namespace_id=$1 AND f.generation=$2 AND f.status<>'running' \
         AND (COALESCE(f.completed_at_ms,-1),f.operation_id)<=(SELECT COALESCE(c.completed_at_ms,-1),c.operation_id FROM playbook_host_operations c WHERE c.namespace_id=$1 AND c.generation=$2 AND c.status<>'running' ORDER BY COALESCE(c.completed_at_ms,-1) DESC,c.operation_id DESC OFFSET $3 LIMIT 1) \
         ORDER BY COALESCE(f.completed_at_ms,-1) DESC,f.operation_id DESC LIMIT $4) o \
         WHERE NOT EXISTS(SELECT 1 FROM playbook_effects e WHERE e.namespace_id=o.namespace_id AND e.generation=o.generation AND e.intent_id=o.intent_id AND NOT playbook_run_finished($1,$2,e.run_id)) \
         AND NOT EXISTS(SELECT 1 FROM retained_publication_dispatches r WHERE r.operation_id=o.operation_id) \
         AND NOT EXISTS(SELECT 1 FROM retained_publication_recovery_requests r WHERE r.publication_operation_id=o.operation_id) \
         AND NOT EXISTS(SELECT 1 FROM retained_publication_recoveries r WHERE r.publication_operation_id=o.operation_id) \
         AND NOT EXISTS(SELECT 1 FROM retained_publication_redispatch_requests r WHERE r.publication_operation_id=o.operation_id) \
         AND NOT EXISTS(SELECT 1 FROM retained_publication_redispatches r WHERE r.operation_id=o.operation_id OR r.previous_operation_id=o.operation_id)) \
         AND $5::bigint>0",
    ),
    // Health scans once reconciled or expired (an expired scan cannot be).
    (
        "playbook_health_observations",
        "DELETE FROM playbook_health_observations WHERE (namespace_id,generation,observation) IN (SELECT namespace_id,generation,observation FROM playbook_health_observations WHERE namespace_id=$1 AND generation=$2 AND (result IS NOT NULL OR expires_at_ms<=$5) ORDER BY expires_at_ms DESC,observation DESC OFFSET $3 LIMIT $4)",
    ),
    (
        "playbook_finding_notifications",
        "DELETE FROM playbook_finding_notifications WHERE (namespace_id,generation,notification_id) IN (SELECT namespace_id,generation,notification_id FROM playbook_finding_notifications WHERE namespace_id=$1 AND generation=$2 AND submitted ORDER BY sequence DESC OFFSET $3 LIMIT $4) AND $5::bigint>0",
    ),
    (
        "playbook_plugin_notifications",
        "DELETE FROM playbook_plugin_notifications WHERE identity IN (SELECT identity FROM playbook_plugin_notifications WHERE namespace_id=$1 AND generation=$2 AND submitted AND created_at_ms<($5::bigint-86400000) ORDER BY created_at_ms DESC OFFSET $3 LIMIT $4)",
    ),
    // Cleared finding episodes (the finding is gone). An open episode is
    // work in progress and never matches. A finding that comes back after
    // its cleared episode was deleted starts a new episode at revision 1, so
    // none is deleted while an unexpired scan of its partition is still to
    // be reconciled: that scan's baseline holds the old revisions.
    (
        "playbook_finding_episodes",
        "DELETE FROM playbook_finding_episodes WHERE (namespace_id,generation,partition,finding_key) IN (SELECT namespace_id,generation,partition,finding_key FROM playbook_finding_episodes WHERE namespace_id=$1 AND generation=$2 AND NOT present ORDER BY last_notified_ms DESC,partition DESC,finding_key DESC OFFSET $3 LIMIT $4) AND NOT EXISTS(SELECT 1 FROM playbook_health_observations s WHERE s.namespace_id=$1 AND s.generation=$2 AND s.partition=playbook_finding_episodes.partition AND s.result IS NULL AND s.expires_at_ms>$5)",
    ),
];

/// One table's passes, for an operator (`playbook.status`): the last pass's
/// start, duration, rows deleted and failure, and the totals since start.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct TablePasses {
    /// When the last pass started (server clock, ms).
    pub last_at_ms: i64,
    pub last_duration_ms: u64,
    pub last_deleted: u64,
    /// Why the last pass failed (the table and the storage's identity of the
    /// failure, never row contents); `None` when it succeeded.
    pub last_error: Option<String>,
    pub passes: u64,
    pub failures: u64,
    pub deleted: u64,
    /// The longest pass since start.
    pub max_duration_ms: u64,
}
/// The rolling deletion as the drive ran it: one entry per table it has
/// passed over, and the table of the last pass.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Report {
    pub last_table: Option<&'static str>,
    pub tables: BTreeMap<&'static str, TablePasses>,
}
impl Report {
    /// Records one pass of `table`, started at `at_ms`, that took `duration`
    /// and deleted rows or failed.
    pub fn record(
        &mut self,
        table: &'static str,
        at_ms: i64,
        duration: std::time::Duration,
        outcome: Result<u64, String>,
    ) {
        let ms = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
        let passes = self.tables.entry(table).or_default();
        passes.last_at_ms = at_ms;
        passes.last_duration_ms = ms;
        passes.passes = passes.passes.saturating_add(1);
        passes.max_duration_ms = passes.max_duration_ms.max(ms);
        match outcome {
            Ok(deleted) => {
                passes.last_deleted = deleted;
                passes.last_error = None;
                passes.deleted = passes.deleted.saturating_add(deleted);
            }
            Err(error) => {
                passes.last_deleted = 0;
                passes.last_error = Some(error);
                passes.failures = passes.failures.saturating_add(1);
            }
        }
        self.last_table = Some(table);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_report_keeps_each_tables_last_pass_and_its_totals() {
        let mut report = Report::default();
        let ms = std::time::Duration::from_millis;
        report.record("playbook_effects", 10, ms(2_000), Err("timeout".into()));
        report.record("playbook_outbox", 11, ms(3), Ok(7));
        report.record("playbook_effects", 12, ms(40), Ok(500));
        assert_eq!(report.last_table, Some("playbook_effects"));
        let effects = &report.tables["playbook_effects"];
        assert_eq!(
            effects,
            &TablePasses {
                last_at_ms: 12,
                last_duration_ms: 40,
                last_deleted: 500,
                last_error: None,
                passes: 2,
                failures: 1,
                deleted: 500,
                max_duration_ms: 2_000,
            }
        );
        assert_eq!(report.tables["playbook_outbox"].deleted, 7);
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["tables"]["playbook_effects"]["last_duration_ms"], 40);
    }
    /// Task 38ec75aa: the effect pass must not check every finished effect
    /// before it skips the newest keep_finished. It finds where they end in
    /// the retention index and checks one batch after them; the per-row
    /// checks (`playbook_run_finished` and the exclusions) apply to that
    /// batch only. The plan bound is
    /// `it_playbook::playbook_bridge::effect_retention`.
    #[test]
    fn the_effect_pass_checks_one_batch_after_the_newest_keep_finished() {
        let (_, sql) = TABLES
            .iter()
            .find(|(table, _)| *table == "playbook_effects")
            .unwrap();
        let batch = sql.find("LIMIT $4) e").expect("a bounded batch");
        let finished = sql.find("playbook_run_finished").unwrap();
        assert!(batch < finished, "{sql}");
        assert!(sql.contains("OFFSET $3 LIMIT 1"), "{sql}");
        for kept in [
            "o.status='running'",
            "human_decision_finality",
            "NOT r.acknowledged",
            "e.status<>'accepted'",
        ] {
            let at = sql.find(kept).unwrap_or_else(|| panic!("{kept}"));
            assert!(at > batch, "{kept} must apply to the batch");
        }
    }
    #[test]
    fn retention_defaults_to_10000_and_500_and_refuses_zero() {
        let parsed: Retention = serde_json::from_str("{}").unwrap();
        assert_eq!(parsed, Retention::default());
        assert_eq!(parsed.bounds(), Some((10_000, 500)));
        let set: Retention =
            serde_json::from_str(r#"{"keep_finished":3,"delete_batch":1}"#).unwrap();
        assert_eq!(set.bounds(), Some((3, 1)));
        // No upper bound below what SQL can bind.
        let large = Retention {
            keep_finished: i64::MAX as u64,
            delete_batch: i64::MAX as u64,
        };
        assert!(large.valid());
        for (keep, batch) in [(0, 500), (10_000, 0), (u64::MAX, 1), (1, u64::MAX)] {
            let r = Retention {
                keep_finished: keep,
                delete_batch: batch,
            };
            assert!(!r.valid(), "{keep} {batch}");
        }
        assert!(serde_json::from_str::<Retention>(r#"{"keep":1}"#).is_err());
    }
    /// Task 5d1e2f30: the retained publication fences reference host
    /// operations without `ON DELETE CASCADE` and are immutable, so the
    /// statement must never pick an operation they name. The schema-wide
    /// check is `it_playbook::playbook_bridge::retention_never_deletes_a_referenced_row`.
    #[test]
    fn host_operations_keep_every_publication_a_retained_result_names() {
        let (_, sql) = TABLES
            .iter()
            .find(|(table, _)| *table == "playbook_host_operations")
            .unwrap();
        for (table, column) in [
            ("retained_publication_dispatches", "operation_id"),
            (
                "retained_publication_recovery_requests",
                "publication_operation_id",
            ),
            (
                "retained_publication_recoveries",
                "publication_operation_id",
            ),
            (
                "retained_publication_redispatch_requests",
                "publication_operation_id",
            ),
            ("retained_publication_redispatches", "operation_id"),
            ("retained_publication_redispatches", "previous_operation_id"),
        ] {
            let guard = format!("FROM {table} r WHERE ");
            let at = sql.find(&guard).unwrap_or_else(|| panic!("{table}"));
            let clause = &sql[at..at + sql[at..].find(')').unwrap()];
            assert!(
                clause.contains(&format!("r.{column}=o.operation_id")),
                "{table}.{column}"
            );
        }
    }
    #[test]
    fn every_statement_binds_the_same_five_parameters_and_never_touches_work_in_progress() {
        for (table, sql) in TABLES {
            assert!(sql.starts_with(&format!("DELETE FROM {table} ")), "{table}");
            for p in ["$1", "$2", "$3", "$4", "$5"] {
                assert!(sql.contains(p), "{table} {p}");
            }
            assert!(!sql.contains("$6"), "{table}");
            for live in ["'pending')", "'unknown'"] {
                assert!(!sql.contains(live), "{table} {live}");
            }
        }
    }
}
