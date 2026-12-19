//! Spec 0008 phase A: live sealed-history usage, the poll gate and swarm holds.
//!
//! Migration 0103's SQL functions are the only definition of a live row. The
//! database triggers, these Rust mirror checks, the poll gate and the swarm read
//! all call them. Before 0103 (frozen-format fixtures) every row counts, as it
//! did before spec 0008.
pub mod retained_artifacts;
pub mod source_exports;
use sqlx::PgConnection;
use uuid::Uuid;

pub mod offer_stage;

const LIVE_SCHEMA: &str =
    "SELECT to_regprocedure('sealed_history_usage(text,uuid,bigint,uuid)') IS NOT NULL";
const LEGACY_STAGING: &str = "SELECT (COALESCE((SELECT sum((manifest->>'manifest_bytes')::BIGINT+(manifest->>'bundle_bytes')::BIGINT) FROM source_transfers WHERE NOT staging_released),0)+COALESCE((SELECT sum(reserved_bytes) FROM source_bases),0)+COALESCE((SELECT sum(charged_bytes) FROM profiled_source_exports),0))::BIGINT";

/// The usage kinds Rust checks mirror (the SQL function knows more).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    IntelligenceDecisions,
    SourceExports,
    NativePreparation,
    V2Proposals,
    LaunchRegistrations,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::IntelligenceDecisions => "intelligence_decisions",
            Kind::SourceExports => "source_exports",
            Kind::NativePreparation => "native_preparation",
            Kind::V2Proposals => "v2_proposals",
            Kind::LaunchRegistrations => "launch_registrations",
        }
    }
    /// The all-rows query used before migration 0103; `$1`, when present, is the scope.
    fn legacy(self) -> Option<&'static str> {
        match self {
            Kind::IntelligenceDecisions => Some(
                "SELECT count(*),COALESCE(sum(pg_column_size(decision)),0)::BIGINT,count(*),COALESCE(sum(pg_column_size(decision)),0)::BIGINT FROM intelligence_decisions",
            ),
            Kind::SourceExports => Some(
                "SELECT count(*),COALESCE(sum(octet_length(request_bytes)+COALESCE(octet_length(verified_bytes),4194304)),0)::BIGINT,count(*) FILTER(WHERE project_id=$1),COALESCE(sum(octet_length(request_bytes)+COALESCE(octet_length(verified_bytes),4194304)) FILTER(WHERE project_id=$1),0)::BIGINT FROM profiled_source_exports",
            ),
            Kind::V2Proposals => Some(
                "SELECT count(*),0::BIGINT,count(*) FILTER(WHERE node_id=$1),0::BIGINT FROM profiled_v2_proposals",
            ),
            Kind::LaunchRegistrations => Some(
                "SELECT count(*),COALESCE(sum(logical_bytes)::BIGINT,0),count(*) FILTER(WHERE node_id=$1),COALESCE((sum(logical_bytes) FILTER(WHERE node_id=$1))::BIGINT,0) FROM profiled_launch_registrations",
            ),
            Kind::NativePreparation => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub total_rows: i64,
    pub total_bytes: i64,
    pub scope_rows: i64,
    pub scope_bytes: i64,
}

impl From<(i64, i64, i64, i64)> for Usage {
    fn from((total_rows, total_bytes, scope_rows, scope_bytes): (i64, i64, i64, i64)) -> Self {
        Self {
            total_rows,
            total_bytes,
            scope_rows,
            scope_bytes,
        }
    }
}

fn ms(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

/// Whether migration 0103's live definition is present.
pub async fn live_schema(conn: &mut PgConnection) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar::<_, bool>(LIVE_SCHEMA)
        .fetch_one(conn)
        .await
}

/// Live usage, or `None` before migration 0103.
pub async fn live_usage(
    conn: &mut PgConnection,
    kind: Kind,
    scope: Option<Uuid>,
    now_ms: u64,
) -> Result<Option<Usage>, sqlx::Error> {
    if !live_schema(&mut *conn).await? {
        return Ok(None);
    }
    let row: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT total_rows,total_bytes,scope_rows,scope_bytes FROM sealed_history_usage($1,$2,$3)",
    )
    .bind(kind.name())
    .bind(scope)
    .bind(ms(now_ms))
    .fetch_one(&mut *conn)
    .await?;
    Ok(Some(row.into()))
}

/// Live usage, or every row before migration 0103.
pub async fn usage(
    conn: &mut PgConnection,
    kind: Kind,
    scope: Option<Uuid>,
    now_ms: u64,
) -> Result<Usage, sqlx::Error> {
    if let Some(u) = live_usage(&mut *conn, kind, scope, now_ms).await? {
        return Ok(u);
    }
    let sql = kind
        .legacy()
        .ok_or_else(|| sqlx::Error::Protocol(format!("{} has no pre-0103 query", kind.name())))?;
    let query = sqlx::query_as::<_, (i64, i64, i64, i64)>(sql);
    let query = if sql.contains("$1") {
        query.bind(scope)
    } else {
        query
    };
    Ok(query.fetch_one(&mut *conn).await?.into())
}

/// Staging bytes: unreleased transfers, source bases and (live) source exports.
pub async fn staging_used(conn: &mut PgConnection, now_ms: i64) -> Result<i64, sqlx::Error> {
    if live_schema(&mut *conn).await? {
        sqlx::query_scalar("SELECT sealed_staging_live_bytes($1)")
            .bind(now_ms)
            .fetch_one(&mut *conn)
            .await
    } else {
        sqlx::query_scalar(LEGACY_STAGING)
            .fetch_one(&mut *conn)
            .await
    }
}

/// The INSERT of a pending source export. From migration 0103 it writes
/// `created_at_ms` (`$6`), so the quota trigger sees the real time at insert and
/// the pending window is on; before, it ignores `$6`.
async fn export_insert_sql(conn: &mut PgConnection) -> Result<&'static str, sqlx::Error> {
    const BEFORE: &str = "INSERT INTO profiled_source_exports(operation_id,project_id,request_bytes,request_digest,reserved_bytes,charged_bytes,state) SELECT $1,$2,$3,$4,$5,$5,'pending' WHERE $6::bigint>0";
    const LIVE: &str = "INSERT INTO profiled_source_exports(operation_id,project_id,request_bytes,request_digest,reserved_bytes,charged_bytes,state,created_at_ms) SELECT $1,$2,$3,$4,$5,$5,'pending',$6::bigint";
    Ok(if live_schema(conn).await? {
        LIVE
    } else {
        BEFORE
    })
}

/// Reserves a pending source export, written with its creation time.
/// `ids` is (operation, project), `request` (bytes, digest), `reservation`
/// (reserved bytes, creation time in ms).
pub async fn insert_export(
    conn: &mut PgConnection,
    ids: (Uuid, Uuid),
    request: (&[u8], &str),
    reservation: (i64, i64),
) -> Result<(), sqlx::Error> {
    let sql = export_insert_sql(&mut *conn).await?;
    sqlx::query(sql)
        .bind(ids.0)
        .bind(ids.1)
        .bind(request.0)
        .bind(request.1)
        .bind(reservation.0)
        .bind(reservation.1)
        .execute(conn)
        .await?;
    Ok(())
}

/// The indexes migration 0103 adds on tables the settlement39 catalog attests
/// (`execution_attempts`, `profiled_authority_hot`, `source_transfers`), as the
/// catalog rows it expects from format 103 on. Any other index there still fails.
pub const ATTESTED_INDEXES: [(&str, &str); 4] = [
    (
        "sealed_attempt_held",
        "CREATE INDEX sealed_attempt_held ON public.execution_attempts USING btree (attempt_id) WHERE holds_task",
    ),
    (
        "sealed_attempt_unsettled",
        "CREATE INDEX sealed_attempt_unsettled ON public.execution_attempts USING btree (attempt_id) WHERE ((NOT holds_task) AND (kind = 'legacy_fixture'::text) AND (COALESCE((state ->> 'status'::text), 'unknown'::text) <> ALL (ARRAY['finished'::text, 'declined'::text, 'never_granted'::text])))",
    ),
    (
        "sealed_hot_unsettled",
        "CREATE INDEX sealed_hot_unsettled ON public.profiled_authority_hot USING btree (attempt_id) WHERE ((state ->> 'status'::text) <> ALL (ARRAY['finished'::text, 'declined'::text, 'never_granted'::text]))",
    ),
    (
        "sealed_transfer_unreleased",
        "CREATE INDEX sealed_transfer_unreleased ON public.source_transfers USING btree (transfer_id) WHERE (NOT staging_released)",
    ),
];

/// The partial index migration 0192 adds on `execution_attempts` for the
/// compute-occupancy read of one node's held attempts, as the catalog row
/// expected from format 192 on.
pub const NODE_HELD_INDEX: (&str, &str) = (
    "execution_node_held",
    "CREATE INDEX execution_node_held ON public.execution_attempts USING btree (node_id, attempt_id) WHERE holds_task",
);

/// One attested non-unique, valid index as a catalog row.
fn index_row((name, definition): &(&str, &str)) -> serde_json::Value {
    serde_json::json!({"kind": "index", "name": name, "body": {
    "definition": definition, "valid": true, "ready": true, "live": true,
    "primary": false, "unique": false, "immediate": true, "nulls_not_distinct": false}})
}

/// `ATTESTED_INDEXES` as catalog rows (`kind`, `name`, `body`).
pub fn attested_index_rows() -> Vec<serde_json::Value> {
    ATTESTED_INDEXES.iter().map(index_row).collect()
}

// Keep this boundary in sync with the owner-hold migration and aq-machine-control.
const OWNER_HOLDS_FORMAT: u32 = 268;
// Migration 0321: holds that name what ends them.
const SELF_CLEARING_FORMAT: u32 = 321;

/// The R6 hold-clearing trigger and its function at the supported format.
/// Migration 0268 makes owner gates survive ordinary claim release.
pub fn attested_trigger_rows(supported: u32) -> Vec<serde_json::Value> {
    let sql = if supported >= SELF_CLEARING_FORMAT {
        include_str!("../../aq-server/migrations/0321_self_clearing_task_holds.sql")
    } else if supported >= OWNER_HOLDS_FORMAT {
        include_str!("../../aq-server/migrations/0268_authoritative_owner_holds.sql")
    } else {
        include_str!("../../aq-server/migrations/0106_task_holds.sql")
    };
    const HEAD: &str = "task_holds_clear() RETURNS trigger LANGUAGE plpgsql AS $$";
    let body = (sql
        .split_once(HEAD)
        .and_then(|(_, rest)| rest.split_once("$$")))
    .map_or("", |(body, _)| body);
    vec![
        serde_json::json!({"kind": "trigger", "name": "execution_attempts.execution_attempts_clear_task_holds",
            "body": {"definition": "CREATE TRIGGER execution_attempts_clear_task_holds AFTER INSERT OR UPDATE OF holds_task ON public.execution_attempts FOR EACH ROW EXECUTE FUNCTION task_holds_clear()",
            "enabled": "O", "type": 21, "deferrable": false, "deferred": false}}),
        serde_json::json!({"kind": "function", "name": "task_holds_clear", "body": {"set": false, "args": "",
            "body": body, "kind": "f", "config": null, "strict": false, "returns": "trigger",
            "language": "plpgsql", "parallel": "u", "volatility": "v", "security_definer": false}}),
    ]
}

/// The stored compute release (migration 0185): its triggers on the attested
/// attempt and hot tables, and their function, whose body is the migration's own.
pub fn attested_compute_release_rows() -> Vec<serde_json::Value> {
    const SQL: &str =
        include_str!("../../aq-server/migrations/0185_node_allocation_and_compute_release.sql");
    const HEAD: &str = "execution_attempt_compute_refresh() RETURNS trigger LANGUAGE plpgsql AS $$";
    let body = (SQL
        .split_once(HEAD)
        .and_then(|(_, rest)| rest.split_once("$$")))
    .map_or("", |(body, _)| body);
    let trigger = |table: &str, name: &str, events: &str, kind: i64| {
        serde_json::json!({"kind": "trigger", "name": format!("{table}.{name}"),
            "body": {"definition": format!("CREATE TRIGGER {name} AFTER {events} ON public.{table} FOR EACH ROW EXECUTE FUNCTION execution_attempt_compute_refresh()"),
            "enabled": "O", "type": kind, "deferrable": false, "deferred": false}})
    };
    vec![
        trigger(
            "execution_attempts",
            "execution_attempt_compute_insert",
            "INSERT",
            5,
        ),
        trigger(
            "execution_attempts",
            "execution_attempt_compute_refresh",
            "UPDATE OF holds_task, node_id, kind",
            17,
        ),
        trigger(
            "profiled_authority_hot",
            "execution_attempt_compute_refresh",
            "INSERT OR DELETE OR UPDATE",
            29,
        ),
        serde_json::json!({"kind": "function", "name": "execution_attempt_compute_refresh", "body": {"set": false, "args": "",
            "body": body, "kind": "f", "config": null, "strict": false, "returns": "trigger",
            "language": "plpgsql", "parallel": "u", "volatility": "v", "security_definer": false}}),
    ]
}

/// Whether the attested catalog equals the expected one. From format 103 the
/// expected rows include `ATTESTED_INDEXES`, from 106 the task holds trigger, from 185 the
/// compute release triggers and from 192 `NODE_HELD_INDEX`; both sides
/// are compared in (kind, name) order, so the database collation does not matter.
pub fn catalog_matches(
    expected: &mut serde_json::Value,
    actual: &mut serde_json::Value,
    supported: u32,
) -> bool {
    use serde_json::Value;
    let key = |r: &Value| (r["kind"].to_string(), r["name"].to_string());
    match (expected.as_array_mut(), actual.as_array_mut()) {
        (Some(expected), Some(actual)) => {
            if supported >= 103 {
                expected.extend(attested_index_rows());
            }
            if supported >= 106 {
                expected.extend(attested_trigger_rows(supported));
            }
            if supported >= 185 {
                expected.extend(attested_compute_release_rows());
            }
            if supported >= 192 {
                expected.push(index_row(&NODE_HELD_INDEX));
            }
            expected.sort_by_key(key);
            actual.sort_by_key(key);
            expected == actual
        }
        _ => false,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Node(Uuid),
    Project(Uuid),
    Global,
}

/// One live-row cap that holds new offers back. The rate limits (offers, worker
/// reports) were removed by migration 0124 (owner, 2026-11-13), so every hold is a
/// `history_cap_reached`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hold {
    /// A `sealed_history_limits()` kind, or `staging_exports`.
    pub kind: String,
    pub scope: Scope,
    pub bytes: bool,
    pub used: i64,
    pub limit: i64,
}

/// (max_staging_bytes, max_bundle_bytes), the Settings value `source-retention-limits`.
pub type Staging = (u64, u64);

/// Inputs captured when a poll or dashboard read measures live capacity.
#[derive(Clone, Copy)]
pub struct Snapshot {
    pub now_ms: u64,
    pub staging: Option<Staging>,
}
impl Snapshot {
    pub fn new(now_ms: u64, staging: Option<Staging>) -> Self {
        Self { now_ms, staging }
    }
}

fn capitalised(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

impl Hold {
    pub fn code_name(&self) -> &'static str {
        "history_cap_reached"
    }
    pub fn subject(&self) -> &'static str {
        match (self.kind.as_str(), self.bytes) {
            ("admission_artifacts", _) => "admission artifacts",
            ("intelligence_decisions", _) => "selection decisions",
            ("source_exports", _) => "source exports",
            ("staging_exports", _) => "staging bytes",
            ("native_preparation", true) => "preparation bytes",
            ("native_preparation", false) => "material leases",
            ("v2_proposals", _) => "preparation proposals",
            ("launch_registrations", _) => "launch registrations",
            ("phase_terminal", _) => "phase terminal reservations",
            ("presence_operations", _) => "inventory reports",
            _ => "sealed history",
        }
    }
    pub fn message(&self) -> String {
        let (used, limit) = (self.used, self.limit);
        let body = format!(
            "live {} cap reached: {used} of {limit}{}",
            self.subject(),
            if self.bytes { " bytes" } else { "" }
        );
        match self.scope {
            Scope::Node(_) => capitalised(&body),
            Scope::Project(p) => format!("Project {p}: {body}"),
            Scope::Global => format!("Server: {body}"),
        }
    }
    pub fn remedy(&self) -> &'static str {
        match self.kind.as_str() {
            "admission_artifacts" => {
                "AQ rechecks on worker polls as staged artifacts age out or task claims are released"
            }
            _ => "AQ rechecks usage when workers poll",
        }
    }
    pub fn log_line(&self) -> String {
        format!(
            "{} {} {:?}: {} of {}",
            self.code_name(),
            self.kind,
            self.scope,
            self.used,
            self.limit
        )
    }
}

type HoldRow = (String, String, Option<Uuid>, String, i64, i64);

async fn sql_holds(
    conn: &mut PgConnection,
    nodes: &[Uuid],
    projects: &[Uuid],
    now_ms: u64,
) -> Result<Vec<Hold>, sqlx::Error> {
    let rows: Vec<HoldRow> = sqlx::query_as(
        "SELECT hold_kind,hold_scope,hold_scope_id,hold_unit,hold_used,hold_limit FROM sealed_history_holds($1,$2,$3)",
    )
    .bind(nodes)
    .bind(projects)
    .bind(ms(now_ms))
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(kind, scope, id, unit, used, limit)| Hold {
            scope: match (scope.as_str(), id) {
                ("node", Some(n)) => Scope::Node(n),
                ("project", Some(p)) => Scope::Project(p),
                _ => Scope::Global,
            },
            kind,
            bytes: unit == "bytes",
            used,
            limit,
        })
        .collect())
}

/// Holds for the listed nodes (server limits once) and projects, from one call
/// that computes each kind's live usage once. Empty before migration 0103.
pub async fn holds(
    conn: &mut PgConnection,
    nodes: &[Uuid],
    projects: &[Uuid],
    snapshot: Snapshot,
) -> Result<Vec<Hold>, sqlx::Error> {
    let Snapshot { now_ms, staging } = snapshot;
    if !live_schema(&mut *conn).await? {
        return Ok(Vec::new());
    }
    let mut holds = sql_holds(&mut *conn, nodes, projects, now_ms).await?;
    if let (Some((max, bundle)), false) = (staging, nodes.is_empty()) {
        let used = staging_used(&mut *conn, ms(now_ms)).await?;
        let limit = ms(max);
        if used.saturating_add(ms(bundle)) > limit {
            holds.push(Hold {
                kind: "staging_exports".into(),
                scope: Scope::Global,
                bytes: true,
                used,
                limit,
            });
        }
    }
    Ok(holds)
}

/// Node and server limits for a poll of `node`. Empty before migration 0103.
pub async fn node_holds(
    conn: &mut PgConnection,
    node: Uuid,
    now_ms: u64,
    staging: Option<Staging>,
) -> Result<Vec<Hold>, sqlx::Error> {
    holds(conn, &[node], &[], Snapshot::new(now_ms, staging)).await
}

/// What one poll learns from the holds. A node or server hold stops the poll; a
/// project hold only drops that project from this poll's candidates.
#[derive(Debug, Default)]
pub struct PollGate {
    pub stop: Option<Hold>,
    pub admission_held: bool,
    held: Vec<Uuid>,
}

impl PollGate {
    pub fn is_held(&self, project: Uuid) -> bool {
        self.held.contains(&project)
    }
}

pub async fn poll_gate(
    conn: &mut PgConnection,
    node: Uuid,
    projects: &[Uuid],
    snapshot: Snapshot,
) -> Result<PollGate, sqlx::Error> {
    let mut gate = PollGate::default();
    for hold in holds(conn, &[node], projects, snapshot).await? {
        gate.admission_held |= hold.kind == "admission_artifacts";
        match hold.scope {
            Scope::Project(p) => gate.held.push(p),
            _ => gate.stop = gate.stop.or(Some(hold)),
        }
    }
    Ok(gate)
}

/// Project limits. Empty before migration 0103.
pub async fn project_holds(
    conn: &mut PgConnection,
    project: Uuid,
    now_ms: u64,
) -> Result<Vec<Hold>, sqlx::Error> {
    holds(conn, &[], &[project], Snapshot::new(now_ms, None)).await
}

/// Every hold the swarm read shows: each listed node's and the server's holds
/// (once), then each listed project's holds, in one grouped call.
pub use holds as swarm_holds;

#[cfg(test)]
mod tests {
    #[test]
    fn the_task_holds_trigger_function_body_is_read_from_its_migration() {
        let rows = attested_trigger_rows(106);
        let body = rows[1]["body"]["body"].as_str().unwrap();
        assert!(
            body.starts_with("\nBEGIN\n") && body.ends_with("END "),
            "{body:?}"
        );
        assert!(body.contains("cleared_by = 'claim_released'"));
    }

    #[test]
    fn owner_hold_attestation_follows_the_migration_and_rejects_drift() {
        let old = attested_trigger_rows(OWNER_HOLDS_FORMAT - 1);
        let current = attested_trigger_rows(OWNER_HOLDS_FORMAT);
        assert_eq!(old[0], current[0], "the trigger definition is unchanged");
        assert_ne!(old[1], current[1], "the hold-clearing body changed");
        let clearing = attested_trigger_rows(SELF_CLEARING_FORMAT);
        assert_ne!(current[1], clearing[1], "0321 clears by ends_on");
        assert!(
            clearing[1]["body"]["body"]
                .as_str()
                .unwrap()
                .contains("ends_on")
        );
        assert!(
            current[1]["body"]["body"]
                .as_str()
                .unwrap()
                .contains("task_owner_hold_reason(NEW.task_id)")
        );
        for version in [
            106,
            OWNER_HOLDS_FORMAT - 1,
            OWNER_HOLDS_FORMAT,
            OWNER_HOLDS_FORMAT + 1,
            SELF_CLEARING_FORMAT,
        ] {
            let rows = attested_trigger_rows(version);
            let mut actual = attested_index_rows();
            actual.extend(rows);
            if version >= 185 {
                actual.extend(attested_compute_release_rows());
            }
            if version >= 192 {
                actual.push(index_row(&NODE_HELD_INDEX));
            }
            let actual = serde_json::Value::Array(actual);
            assert!(catalog_matches(
                &mut serde_json::json!([]),
                &mut actual.clone(),
                version
            ));
            let mut stale = actual.clone();
            stale
                .as_array_mut()
                .unwrap()
                .retain(|r| r["name"] != "task_holds_clear");
            stale
                .as_array_mut()
                .unwrap()
                .push(if version >= OWNER_HOLDS_FORMAT {
                    old[1].clone()
                } else {
                    current[1].clone()
                });
            assert!(!catalog_matches(
                &mut serde_json::json!([]),
                &mut stale,
                version
            ));
            for field in ["body", "security_definer"] {
                let mut drift = actual.clone();
                let function = drift
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|r| r["name"] == "task_holds_clear")
                    .unwrap();
                function["body"][field] = serde_json::json!("changed");
                assert!(!catalog_matches(
                    &mut serde_json::json!([]),
                    &mut drift,
                    version
                ));
            }
        }
    }
    use super::*;

    fn hold(kind: &str, scope: Scope, bytes: bool, usage: (i64, i64)) -> Hold {
        let (used, limit) = usage;
        Hold {
            kind: kind.into(),
            scope,
            bytes,
            used,
            limit,
        }
    }

    /// The offer and report rate limits were removed (owner, 2026-11-13): every hold is
    /// a live cap, and none speaks of a rate.
    #[test]
    fn every_hold_is_a_live_cap_and_none_names_a_rate() {
        for kind in [
            "offers",
            "project_offers",
            "presence_rate",
            "presence_operations",
        ] {
            let h = hold(kind, Scope::Node(Uuid::nil()), false, (31, 30));
            assert_eq!(h.code_name(), "history_cap_reached");
            assert!(!h.message().contains("rate"), "{}", h.message());
            assert_eq!(h.remedy(), "AQ rechecks usage when workers poll");
        }
        assert_eq!(
            hold(
                "presence_operations",
                Scope::Node(Uuid::nil()),
                false,
                (4096, 4096)
            )
            .message(),
            "Live inventory reports cap reached: 4096 of 4096"
        );
    }

    #[test]
    fn project_cap_message() {
        let h = hold(
            "admission_artifacts",
            Scope::Project(Uuid::from_u128(1)),
            false,
            (449, 512),
        );
        assert_eq!(
            h.message(),
            "Project 00000000-0000-0000-0000-000000000001: live admission artifacts cap reached: 449 of 512"
        );
        assert_eq!(
            h.remedy(),
            "AQ rechecks on worker polls as staged artifacts age out or task claims are released"
        );
        assert_eq!(h.code_name(), "history_cap_reached");
    }

    #[test]
    fn server_bytes_message() {
        let h = hold(
            "native_preparation",
            Scope::Global,
            true,
            (4_194_000, 4_194_304),
        );
        assert_eq!(
            h.message(),
            "Server: live preparation bytes cap reached: 4194000 of 4194304 bytes"
        );
        let leases = hold(
            "native_preparation",
            Scope::Node(Uuid::nil()),
            false,
            (256, 256),
        );
        assert_eq!(
            leases.message(),
            "Live material leases cap reached: 256 of 256"
        );
    }

    #[test]
    fn kinds_have_names_and_only_preparation_lacks_a_legacy_query() {
        for kind in [
            Kind::IntelligenceDecisions,
            Kind::SourceExports,
            Kind::V2Proposals,
            Kind::LaunchRegistrations,
        ] {
            assert!(kind.legacy().is_some(), "{kind:?}");
        }
        assert!(Kind::NativePreparation.legacy().is_none());
        assert_eq!(Kind::SourceExports.name(), "source_exports");
    }
}
