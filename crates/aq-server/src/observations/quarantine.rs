//! Quarantine of batch records whose source the server cannot admit when the
//! batch arrives: the node has no enrollment for the source
//! ([`Class::MissingEnrollment`]), or the source was released and its final
//! drain is over ([`Class::ExpiredDrain`]). Ingest still refuses such a
//! source as unknown and its receipt still acknowledges the whole batch, but
//! the same transaction first keeps each of its records here ([`Kept`]), so
//! an acknowledgment never erases a record's only copy. Nothing in the
//! quarantine counts as observed or accounted.
//!
//! Three bounded operator commands work on this evidence:
//! - [`preflight`] predicts, read-only, what delivering a node's queued
//!   records would do, record by record, and leaves the cursor untouched.
//! - [`reconcile`] reports a node's sequence range: accepted, recovered,
//!   quarantined (with whether recovery can authenticate it), refused, or
//!   unresolved.
//! - [`recover`] admits quarantined records whose source [`authenticate`]
//!   proves from durable server evidence, through the ledger ingest uses,
//!   and records each admission with its evidence. The rest stay quarantined.
use super::*;
use crate::execution::authority::Rows;
use aq_observation_admission::RefusedSource;

/// Why ingest kept a record in quarantine.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Class {
    /// The node has no enrollment row for the record's source and generation.
    MissingEnrollment,
    /// The source was released at its attempt's end and its final drain ended
    /// before the batch arrived.
    ExpiredDrain,
}
impl Class {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MissingEnrollment => "missing_enrollment",
            Self::ExpiredDrain => "expired_drain",
        }
    }
    fn parse(name: &str) -> Result<Self> {
        match name {
            "missing_enrollment" => Ok(Self::MissingEnrollment),
            "expired_drain" => Ok(Self::ExpiredDrain),
            _ => Err(Error::Invalid),
        }
    }
}

/// The sources of one batch whose records ingest keeps, by (source, generation).
pub type Held = BTreeMap<(Uuid, u64), Class>;

/// Where ingest keeps a batch's held records: the receipt's node, message and time.
pub(super) struct Kept {
    pub node: Uuid,
    pub message: Uuid,
    pub at_ms: i64,
}
impl Kept {
    /// Inserts every record of a held source, byte for byte, and returns the
    /// bytes to charge to the node. Runs in the receipt's transaction.
    pub(super) async fn insert(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        batch: &ObservationBatch,
        held: &Held,
    ) -> Result<i64> {
        let mut bytes = 0i64;
        for event in &batch.events {
            let p = &event.body.provenance;
            let Some(class) = held.get(&(p.source_id, p.source_generation)) else {
                continue;
            };
            let record = value(event)?;
            bytes = bytes
                .checked_add(record.to_string().len() as i64)
                .ok_or(Error::Capacity)?;
            sqlx::query("INSERT INTO observation_quarantine(node_id,sequence,event_id,message_id,source_id,generation,attempt_id,class,record,quarantined_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)")
                .bind(self.node)
                .bind(integer(event.body.sequence)?)
                .bind(event.event_id)
                .bind(self.message)
                .bind(p.source_id)
                .bind(integer(p.source_generation)?)
                .bind(event.body.binding.attempt_id)
                .bind(class.as_str())
                .bind(record)
                .bind(self.at_ms)
                .execute(&mut **tx)
                .await?;
        }
        Ok(bytes)
    }
}

/// The durable evidence that authenticated a quarantined record's source.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Evidence {
    /// The node's stored enrollment of the source (an expired final drain, or
    /// an enrollment made after the record was quarantined).
    EnrolledAuthority,
    /// No enrollment row: the trusted catalog, applied to the record's own
    /// attempt selection and generation, derives exactly the record's source.
    CatalogDerivation,
}
impl Evidence {
    fn as_str(self) -> &'static str {
        match self {
            Self::EnrolledAuthority => "enrolled_authority",
            Self::CatalogDerivation => "catalog_derivation",
        }
    }
}

/// Why a quarantined record's source cannot be authenticated. The record
/// stays quarantined.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Unprovable {
    /// The stored bytes are not a valid sealed record.
    RecordInvalid,
    /// The record's session is not on this node, or the derived source is
    /// owned by another node.
    NodeMismatch,
    /// Row retention retired the attempt.
    AttemptClosed,
    /// The attempt's retained authority does not confirm the record's
    /// binding (unknown attempt, never granted, other task or generation).
    AttemptUnbound,
    /// The enrolled source carries a standing refusal.
    RefusedSource,
    /// No enrollment, and the catalog derives no source for the attempt
    /// (no trusted catalog match for the retained launch and generation).
    NoCatalogDerivation,
    /// No enrollment, and the catalog's source for the record's attempt and
    /// generation is not the record's source.
    SourceNotDerived,
    /// The record's binding is not the source's.
    Binding,
    /// The record's native session key is not the source's.
    Provenance,
    /// The source's catalog entry does not list the record's parser.
    Parser,
    /// A control parser on a record that is not a gap.
    ControlShape,
    /// Another event already holds the record's sequence or event ID.
    EventConflict,
}
impl From<RefusalReason> for Unprovable {
    fn from(reason: RefusalReason) -> Self {
        match reason {
            RefusalReason::Provenance => Self::Provenance,
            RefusalReason::Parser => Self::Parser,
            RefusalReason::ControlShape => Self::ControlShape,
            RefusalReason::Refused => Self::RefusedSource,
            RefusalReason::Binding | RefusalReason::UnknownSource => Self::Binding,
        }
    }
}

/// Whether recovery would admit a quarantined record, and on what evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "recovery", rename_all = "snake_case")]
pub enum Recoverability {
    Recoverable { evidence: Evidence },
    Unprovable { reason: Unprovable },
}

/// A quarantined record's source, authenticated.
pub(super) struct Authenticated {
    pub source: OwnerSource,
    pub revoked: bool,
    pub evidence: Evidence,
    pub digest: Digest,
}
impl Authenticated {
    fn recoverability(proof: &std::result::Result<Self, Unprovable>) -> Recoverability {
        match proof {
            Ok(proof) => Recoverability::Recoverable {
                evidence: proof.evidence,
            },
            Err(reason) => Recoverability::Unprovable { reason: *reason },
        }
    }
}

/// Authenticates `record`'s source on `node` from durable server evidence
/// only, never from the record's own claims:
/// - the record is a valid sealed record of a session on `node`;
/// - the attempt is not retired, and its retained authority (granted,
///   terminal history allowed) confirms the record's binding;
/// - the source is the node's enrollment of the record's source and
///   generation without a standing refusal, or, with no enrollment, the
///   trusted catalog derives exactly that source for the record's own
///   attempt and generation on this node (the source ID is derived from the
///   attempt, generation and catalog entry, so a record cannot borrow
///   another attempt's or source's authority);
/// - the record passes the checks ingest applies to an enrolled source
///   (binding, session key, parser, control shape);
/// - no event holds its sequence or event ID yet.
///
/// A source superseded by a later generation is authenticated as revoked:
/// its usage is kept as evidence and never charged, as at ingest.
pub(super) async fn authenticate(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    node: Uuid,
    record: &ObservationRecord,
    rows: Rows,
) -> Result<std::result::Result<Authenticated, Unprovable>> {
    if record.validate().is_err() {
        return Ok(Err(Unprovable::RecordInvalid));
    }
    let binding = &record.body.binding;
    let p = &record.body.provenance;
    if node_of(binding).ok() != Some(node) {
        return Ok(Err(Unprovable::NodeMismatch));
    }
    let closed: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM retention_closed_attempts WHERE attempt_id=$1)",
    )
    .bind(binding.attempt_id)
    .fetch_one(&mut **tx)
    .await?;
    if closed {
        return Ok(Err(Unprovable::AttemptClosed));
    }
    let policy = AuthorityPolicy::TerminalHistorical;
    let view = match authority::load(state, tx, &binding.session, policy, rows).await {
        Err(authority::AuthorityError::Database(error)) => return Err(error.into()),
        view => view.ok(),
    };
    if view.is_none_or(|v| verify_binding(&v, binding).is_err()) {
        return Ok(Err(Unprovable::AttemptUnbound));
    }
    let generation = integer(p.source_generation)?;
    let key = sources::SourceKey {
        node,
        source: p.source_id,
        generation,
    };
    let (source, revoked, evidence) = match sources::for_ingest(tx, key, 0).await? {
        Some(row) => {
            if row.get::<bool, _>("refused") {
                return Ok(Err(Unprovable::RefusedSource));
            }
            let source: OwnerSource = parse(row.get("authority"))?;
            source.validate()?;
            if source.digest()?.as_str() != row.get::<String, _>("authority_digest") {
                return Err(Error::Invalid);
            }
            (source, row.get("revoked"), Evidence::EnrolledAuthority)
        }
        None => {
            let derived =
                catalog::derive_at(state, tx, binding.attempt_id, p.source_generation).await?;
            let Some(derived) = derived else {
                return Ok(Err(Unprovable::NoCatalogDerivation));
            };
            if derived.source_id != p.source_id || derived.generation != p.source_generation {
                return Ok(Err(Unprovable::SourceNotDerived));
            }
            if node_of(&derived.binding).ok() != Some(node) {
                return Ok(Err(Unprovable::NodeMismatch));
            }
            let superseded: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM observation_sources WHERE attempt_id=$1 AND generation>$2)",
            )
            .bind(binding.attempt_id)
            .bind(generation)
            .fetch_one(&mut **tx)
            .await?;
            (derived, superseded, Evidence::CatalogDerivation)
        }
    };
    let listed = source.policy.parsers.iter().any(|x| x.parser == p.parser);
    let refusal = aq_observation_admission::refusal(
        record,
        &source.binding,
        &source.native_session_key,
        listed,
    );
    if let Some(reason) = refusal {
        return Ok(Err(reason.into()));
    }
    let taken: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM observation_events WHERE (node_id=$1 AND sequence=$2) OR event_id=$3)",
    )
    .bind(node)
    .bind(integer(record.body.sequence)?)
    .bind(record.event_id)
    .fetch_one(&mut **tx)
    .await?;
    if taken {
        return Ok(Err(Unprovable::EventConflict));
    }
    let digest = source.digest()?;
    Ok(Ok(Authenticated {
        source,
        revoked,
        evidence,
        digest,
    }))
}

/// Upper bound of records one recovery admits, and of one report's range.
pub const MAX_RECOVERY: u32 = 256;
pub const MAX_RANGE: u64 = 4096;

/// A quarantined record one recovery admitted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recovered {
    pub sequence: u64,
    pub event_id: Uuid,
    pub source_id: Uuid,
    pub generation: u64,
    pub evidence: Evidence,
}
/// A quarantined record one recovery left in quarantine, and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StillHeld {
    pub sequence: u64,
    pub event_id: Uuid,
    pub source_id: Uuid,
    pub generation: u64,
    pub class: Class,
    pub reason: Unprovable,
}
/// One recovery run's outcome. `remaining` counts the node's quarantined
/// records not recovered after it, including those this run left.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recovery {
    pub node_id: Uuid,
    pub operation_id: Uuid,
    pub recovered: Vec<Recovered>,
    pub held: Vec<StillHeld>,
    pub remaining: u64,
    /// Last sequence examined on this page, including records left held.
    pub scanned_through: Option<u64>,
}

struct Pending {
    sequence: u64,
    message: Uuid,
    class: Class,
    record: std::result::Result<ObservationRecord, Value>,
}

async fn pending(
    tx: &mut Transaction<'_, Postgres>,
    node: Uuid,
    after_sequence: u64,
    limit: u32,
) -> Result<Vec<Pending>> {
    let rows = sqlx::query(
        "SELECT q.sequence,q.message_id,q.class,q.record FROM observation_quarantine q WHERE q.node_id=$1 AND q.sequence>$2 \
         AND NOT EXISTS(SELECT 1 FROM observation_quarantine_recoveries v WHERE v.node_id=q.node_id AND v.sequence=q.sequence) \
         ORDER BY q.sequence LIMIT $3",
    )
    .bind(node)
    .bind(integer(after_sequence)?)
    .bind(i64::from(limit))
    .fetch_all(&mut **tx)
    .await?;
    rows.iter()
        .map(|row| {
            let record: Value = row.get("record");
            Ok(Pending {
                sequence: row.get::<i64, _>("sequence") as u64,
                message: row.get("message_id"),
                class: Class::parse(row.get("class"))?,
                record: serde_json::from_value(record.clone()).map_err(|_| record),
            })
        })
        .collect()
}

/// Examines up to `limit` of `node`'s pending records after `after_sequence`,
/// oldest first. Admits those whose source [`authenticate`] proves through
/// the ledger ingest uses (call dedup, corrections, revocation and pricing
/// apply unchanged), charged to the node under its Settings limits and to
/// the quarantining packet's retention, each with a recovery row naming
/// `operation_id` and its evidence. Records it cannot authenticate stay
/// quarantined and are listed with the reason. The node's sequence cursor is
/// never read or moved. Repeating it admits nothing twice.
pub async fn recover(
    state: &AppState,
    node: Uuid,
    operation_id: Uuid,
    after_sequence: u64,
    limit: u32,
) -> Result<Recovery> {
    if operation_id.is_nil() || !(1..=MAX_RECOVERY).contains(&limit) {
        return Err(Error::Invalid);
    }
    let mut tx = state.store.observation_pool.begin().await?;
    // The lock order of ingest: node, attempts, node ledger, projections.
    live_node(&mut tx, node).await?;
    let now = (state.clock)().timestamp_millis();
    if now <= 0 {
        return Err(Error::Invalid);
    }
    let mut proven = Vec::new();
    let mut held = Vec::new();
    let pending = pending(&mut tx, node, after_sequence, limit).await?;
    let scanned_through = pending.last().map(|item| item.sequence);
    for item in pending {
        let still = |ids: (Uuid, Uuid, u64), reason| StillHeld {
            sequence: item.sequence,
            event_id: ids.0,
            source_id: ids.1,
            generation: ids.2,
            class: item.class,
            reason,
        };
        let Ok(record) = item.record else {
            held.push(still(
                (Uuid::nil(), Uuid::nil(), 0),
                Unprovable::RecordInvalid,
            ));
            continue;
        };
        match authenticate(state, &mut tx, node, &record, Rows::Lock).await? {
            Ok(proof) => proven.push((item.message, record, proof)),
            Err(reason) => {
                let p = &record.body.provenance;
                held.push(still(
                    (record.event_id, p.source_id, p.source_generation),
                    reason,
                ));
            }
        }
    }
    let row = sqlx::query(
        "SELECT retained_bytes,event_count FROM observation_nodes WHERE node_id=$1 FOR UPDATE",
    )
    .bind(node)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(Error::Refused)?;
    let mut recovered = Vec::new();
    let mut retained_total = 0i64;
    let mut charges = Vec::new();
    // Preserve sequence order across packets so corrections see earlier facts.
    for group in proven.chunk_by(|a, b| a.0 == b.0) {
        let events: Vec<&ObservationRecord> = group.iter().map(|(_, r, _)| r).collect();
        let mut sources = BatchSources::new();
        for (_, record, proof) in group {
            let p = &record.body.provenance;
            sources.insert(
                (p.source_id, p.source_generation),
                (proof.source.clone(), proof.revoked),
            );
        }
        let input = BatchInput {
            sources,
            book: catalog::rate_book(state),
            node,
            recorded_at: now,
        };
        let (projections, retained) =
            aq_observation_ledger::record(&mut tx, &events, input).await?;
        let retained = retained
            .checked_add(4096 * projections.projection_count() as i64)
            .ok_or(Error::Capacity)?;
        projections.persist(&mut tx, now, &events).await?;
        let packet: Option<Vec<Uuid>> = sqlx::query_scalar("UPDATE observation_packet_retention SET charged_bytes=charged_bytes+$3 WHERE node_id=$1 AND message_id=$2 RETURNING attempt_ids")
            .bind(node)
            .bind(group[0].0)
            .bind(retained)
            .fetch_optional(&mut *tx)
            .await?;
        // Charged after admission, as ingest does: events to their attempts'
        // shares, and the packet's bytes to its attempt when it has exactly
        // one (what row retention returns when it deletes the packet).
        let charged = match packet.as_deref() {
            Some([attempt]) => Some((*attempt, retained)),
            _ => None,
        };
        charges.push((events, charged));
        retained_total = retained_total
            .checked_add(retained)
            .ok_or(Error::Capacity)?;
        for (_, record, proof) in group {
            let authority = (proof.evidence == Evidence::CatalogDerivation)
                .then(|| value(&proof.source))
                .transpose()?;
            sqlx::query("INSERT INTO observation_quarantine_recoveries(node_id,sequence,event_id,operation_id,evidence,authority,authority_digest,recovered_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7,$8)")
                .bind(node)
                .bind(integer(record.body.sequence)?)
                .bind(record.event_id)
                .bind(operation_id)
                .bind(proof.evidence.as_str())
                .bind(authority)
                .bind(proof.digest.as_str())
                .bind(now)
                .execute(&mut *tx)
                .await?;
            recovered.push(Recovered {
                sequence: record.body.sequence,
                event_id: record.event_id,
                source_id: record.body.provenance.source_id,
                generation: record.body.provenance.source_generation,
                evidence: proof.evidence,
            });
        }
    }
    let added = recovered.len() as i64;
    let used = quota::Held {
        events: row.get("event_count"),
        bytes: row.get("retained_bytes"),
    };
    let admitted: Vec<&ObservationRecord> = proven.iter().map(|(_, r, _)| r).collect();
    quota::admit(&mut tx, node, used, &admitted, retained_total, now).await?;
    for (events, charged) in &charges {
        let charged = charged.as_ref().map(|(attempt, bytes)| (attempt, *bytes));
        quota::charge(&mut tx, node, events, charged).await?;
    }
    sqlx::query("UPDATE observation_nodes SET retained_bytes=retained_bytes+$2,event_count=event_count+$3 WHERE node_id=$1")
        .bind(node)
        .bind(retained_total)
        .bind(added)
        .execute(&mut *tx)
        .await?;
    let remaining: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM observation_quarantine q WHERE q.node_id=$1 \
         AND NOT EXISTS(SELECT 1 FROM observation_quarantine_recoveries v WHERE v.node_id=q.node_id AND v.sequence=q.sequence)",
    )
    .bind(node)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Recovery {
        node_id: node,
        operation_id,
        recovered,
        held,
        remaining: remaining as u64,
        scanned_through,
    })
}

/// A sequence's state in the server's durable evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// An admitted record: in the ledger, as delivered.
    Accepted,
    /// A quarantined record a recovery admitted into the ledger.
    Recovered,
    /// A record kept in quarantine, not observed or accounted.
    Quarantined,
    /// Acknowledged and refused: its packet lists refused sources and the
    /// record is neither in the ledger nor in quarantine.
    Refused,
    /// No durable evidence decides it: not acknowledged yet, or its
    /// acknowledged history was collected or never kept.
    Unresolved,
}

/// One sequence of a node, as [`reconcile`] reports it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub sequence: u64,
    pub status: Status,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<Class>,
    /// Recovery's evidence (recovered), or its prediction (quarantined).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<Recoverability>,
    /// The refusals of the packet that acknowledged a refused sequence.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refused_sources: Vec<RefusedSource>,
    /// Why an unresolved sequence is: `not_acknowledged`,
    /// `history_collected` or `acknowledged_without_evidence`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}
impl Entry {
    fn bare(sequence: u64, status: Status) -> Self {
        Self {
            sequence,
            status,
            event_id: None,
            source_id: None,
            generation: None,
            attempt_id: None,
            class: None,
            recovery: None,
            refused_sources: Vec::new(),
            detail: None,
        }
    }
}

/// A node's per-sequence reconciliation over `from..=through`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reconciliation {
    pub node_id: Uuid,
    /// The node's acknowledged cursor when the report was read.
    pub acknowledged_through: u64,
    pub from: u64,
    pub through: u64,
    pub entries: Vec<Entry>,
    pub totals: BTreeMap<Status, u64>,
}

/// A read-only transaction: nothing it runs can move a cursor or write a row.
async fn read_only(state: &AppState) -> Result<Transaction<'static, Postgres>> {
    let mut tx = state.store.observation_pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

async fn acknowledged_through(tx: &mut Transaction<'_, Postgres>, node: Uuid) -> Result<u64> {
    let through: Option<i64> =
        sqlx::query_scalar("SELECT through_sequence FROM observation_nodes WHERE node_id=$1")
            .bind(node)
            .fetch_optional(&mut **tx)
            .await?;
    Ok(through.unwrap_or(0) as u64)
}

/// Reports `node`'s sequences `from..=through` (at most [`MAX_RANGE`]) from
/// durable server evidence, read-only, in one snapshot. A quarantined
/// sequence carries what recovery would do with it.
pub async fn reconcile(
    state: &AppState,
    node: Uuid,
    from: u64,
    through: u64,
) -> Result<Reconciliation> {
    if from == 0 || through < from || through - from >= MAX_RANGE {
        return Err(Error::Invalid);
    }
    let mut tx = read_only(state).await?;
    let acknowledged = acknowledged_through(&mut tx, node).await?;
    let entries = entries(state, &mut tx, node, (from, through), acknowledged).await?;
    tx.rollback().await?;
    let mut totals = BTreeMap::new();
    for entry in &entries {
        *totals.entry(entry.status).or_insert(0) += 1;
    }
    Ok(Reconciliation {
        node_id: node,
        acknowledged_through: acknowledged,
        from,
        through,
        entries,
        totals,
    })
}

async fn entries(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    node: Uuid,
    (from, through): (u64, u64),
    acknowledged: u64,
) -> Result<Vec<Entry>> {
    let range = (integer(from)?, integer(through)?);
    let events = sqlx::query(
        "SELECT sequence,event_id,attempt_id,(record->'body'->'provenance'->>'source_id')::uuid AS source_id,\
         (record->'body'->'provenance'->>'source_generation')::bigint AS generation \
         FROM observation_events WHERE node_id=$1 AND sequence BETWEEN $2 AND $3",
    )
    .bind(node)
    .bind(range.0)
    .bind(range.1)
    .fetch_all(&mut **tx)
    .await?;
    let mut accepted = BTreeMap::new();
    for row in &events {
        let mut entry = Entry::bare(row.get::<i64, _>("sequence") as u64, Status::Accepted);
        entry.event_id = Some(row.get("event_id"));
        entry.attempt_id = Some(row.get("attempt_id"));
        entry.source_id = row.get("source_id");
        entry.generation = row.get::<Option<i64>, _>("generation").map(|g| g as u64);
        accepted.insert(entry.sequence, entry);
    }
    // A preflight before the release reads a database without the quarantine.
    let migrated: bool =
        sqlx::query_scalar("SELECT to_regclass('observation_quarantine') IS NOT NULL")
            .fetch_one(&mut **tx)
            .await?;
    let quarantined = if !migrated {
        Vec::new()
    } else {
        sqlx::query(
        "SELECT q.sequence,q.event_id,q.source_id,q.generation,q.attempt_id,q.class,q.record,v.evidence \
         FROM observation_quarantine q LEFT JOIN observation_quarantine_recoveries v USING(node_id,sequence) \
         WHERE q.node_id=$1 AND q.sequence BETWEEN $2 AND $3",
    )
    .bind(node)
    .bind(range.0)
    .bind(range.1)
    .fetch_all(&mut **tx)
    .await?
    };
    let mut kept = BTreeMap::new();
    for row in &quarantined {
        let sequence = row.get::<i64, _>("sequence") as u64;
        let evidence: Option<String> = row.get("evidence");
        let mut entry = Entry::bare(sequence, Status::Quarantined);
        entry.event_id = Some(row.get("event_id"));
        entry.source_id = Some(row.get("source_id"));
        entry.generation = Some(row.get::<i64, _>("generation") as u64);
        entry.attempt_id = Some(row.get("attempt_id"));
        entry.class = Some(Class::parse(row.get("class"))?);
        entry.recovery = Some(match evidence.as_deref() {
            Some("enrolled_authority") => {
                entry.status = Status::Recovered;
                Recoverability::Recoverable {
                    evidence: Evidence::EnrolledAuthority,
                }
            }
            Some(_) => {
                entry.status = Status::Recovered;
                Recoverability::Recoverable {
                    evidence: Evidence::CatalogDerivation,
                }
            }
            None => match serde_json::from_value::<ObservationRecord>(row.get("record")) {
                Ok(record) => {
                    let proof = authenticate(state, tx, node, &record, Rows::Snapshot).await?;
                    Authenticated::recoverability(&proof)
                }
                Err(_) => Recoverability::Unprovable {
                    reason: Unprovable::RecordInvalid,
                },
            },
        });
        kept.insert(sequence, entry);
    }
    let packets = sqlx::query(
        "SELECT r.first_sequence,r.last_sequence,p.refused FROM observation_packet_retention r \
         JOIN observation_packets p USING(node_id,message_id) \
         WHERE r.node_id=$1 AND r.last_sequence>=$2 AND r.first_sequence<=$3 ORDER BY r.first_sequence",
    )
    .bind(node)
    .bind(range.0)
    .bind(range.1)
    .fetch_all(&mut **tx)
    .await?;
    let mut covering = Vec::new();
    for row in &packets {
        let refused: Option<Value> = row.get("refused");
        let refused: Vec<RefusedSource> = refused.map(parse).transpose()?.unwrap_or_default();
        covering.push((
            row.get::<i64, _>("first_sequence") as u64,
            row.get::<i64, _>("last_sequence") as u64,
            refused,
        ));
    }
    let mut out = Vec::new();
    for sequence in from..=through {
        // A recovered record is in the ledger too; its quarantine row says how.
        if let Some(entry) = kept.remove(&sequence) {
            out.push(entry);
        } else if let Some(entry) = accepted.remove(&sequence) {
            out.push(entry);
        } else if sequence > acknowledged {
            let mut entry = Entry::bare(sequence, Status::Unresolved);
            entry.detail = Some("not_acknowledged".into());
            out.push(entry);
        } else {
            let packet = covering
                .iter()
                .find(|(first, last, _)| (*first..=*last).contains(&sequence));
            out.push(match packet {
                Some((_, _, refused)) if !refused.is_empty() => {
                    let mut entry = Entry::bare(sequence, Status::Refused);
                    entry.refused_sources = refused.clone();
                    entry
                }
                Some(_) => {
                    let mut entry = Entry::bare(sequence, Status::Unresolved);
                    entry.detail = Some("acknowledged_without_evidence".into());
                    entry
                }
                None => {
                    let mut entry = Entry::bare(sequence, Status::Unresolved);
                    entry.detail = Some("history_collected".into());
                    entry
                }
            });
        }
    }
    Ok(out)
}

/// What delivering one queued record would do, as [`preflight`] predicts it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Predicted {
    /// Already acknowledged; the server's evidence for its sequence.
    Acknowledged { status: Status },
    /// Admitted under its enrolled source.
    Accept,
    /// The batch route would first enroll the catalog's source for the
    /// record's still-active attempt, then admit it.
    AcceptAfterEnrollment,
    /// Refused with its source, and not kept.
    Refuse { reason: RefusalReason },
    /// Refused as unknown and kept in quarantine; what recovery would do.
    Quarantine {
        class: Class,
        #[serde(flatten)]
        recovery: Recoverability,
    },
    /// Not deliverable as queued: the records do not continue the node's
    /// acknowledged sequence without a gap, so the server would refuse the
    /// whole batch and keep its cursor.
    SequenceGap,
}

/// One queued record's predicted outcome.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PredictedEntry {
    pub sequence: u64,
    pub event_id: Uuid,
    pub source_id: Uuid,
    pub generation: u64,
    pub attempt_id: Uuid,
    #[serde(flatten)]
    pub predicted: Predicted,
}

/// A read-only prediction for a node's queued records.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Preflight {
    pub node_id: Uuid,
    /// The node's acknowledged cursor, which the preflight did not move.
    pub acknowledged_through: u64,
    /// The server time expiry was judged at.
    pub evaluated_at_ms: i64,
    pub entries: Vec<PredictedEntry>,
    pub totals: BTreeMap<String, u64>,
}

/// Upper bound of queued records one preflight reads.
pub const MAX_PREFLIGHT: usize = 4096;

/// Predicts, read-only, what delivering `records` (a node's queued records,
/// in any order, at most [`MAX_PREFLIGHT`]) to the batch route now would do
/// with each, in batches of the protocol's maximum size, as ingest decides
/// it: the same authority, enrollment, release, refusal and quarantine
/// checks on one snapshot, with each source refusal carried into later
/// batches as a standing refusal. A quarantined record also carries what
/// recovery would do with it. The transaction is READ ONLY and rolled back:
/// the node's cursor, enrollments and refusals are untouched. Expiry is
/// judged at the server's current time, which the result names.
pub async fn preflight(
    state: &AppState,
    node: Uuid,
    records: &[ObservationRecord],
) -> Result<Preflight> {
    if records.is_empty() || records.len() > MAX_PREFLIGHT {
        return Err(Error::Invalid);
    }
    for record in records {
        record.validate().map_err(|_| Error::Invalid)?;
    }
    let mut records: Vec<&ObservationRecord> = records.iter().collect();
    records.sort_by_key(|r| r.body.sequence);
    let now = (state.clock)().timestamp_millis();
    let mut tx = read_only(state).await?;
    let acknowledged = acknowledged_through(&mut tx, node).await?;
    let mut out = Vec::new();
    let (done, queued): (Vec<_>, Vec<_>) = records
        .into_iter()
        .partition(|r| r.body.sequence <= acknowledged);
    for group in done.chunk_by(|a, b| b.body.sequence - a.body.sequence <= 1) {
        let range = (group[0].body.sequence, group[group.len() - 1].body.sequence);
        let known: BTreeMap<_, _> = entries(state, &mut tx, node, range, acknowledged)
            .await?
            .into_iter()
            .map(|entry| (entry.sequence, entry.status))
            .collect();
        for record in group {
            let status = known
                .get(&record.body.sequence)
                .copied()
                .unwrap_or(Status::Unresolved);
            out.push(predicted(record, Predicted::Acknowledged { status }));
        }
    }
    let contiguous = queued
        .iter()
        .enumerate()
        .all(|(i, r)| Some(r.body.sequence) == acknowledged.checked_add(1 + i as u64));
    if !contiguous {
        out.extend(queued.iter().map(|r| predicted(r, Predicted::SequenceGap)));
    } else {
        let mut standing = BTreeSet::new();
        for chunk in queued.chunks(aq_accounting::wire::MAX_EVENTS) {
            let batch = ObservationBatch {
                node_id: node,
                boot_id: match &chunk[0].body.binding.session {
                    SessionIdentity::Remote { boot_id, .. } => *boot_id,
                    _ => Uuid::nil(),
                },
                first_sequence: chunk[0].body.sequence,
                last_sequence: chunk[chunk.len() - 1].body.sequence,
                events: chunk.iter().map(|r| (*r).clone()).collect(),
            };
            let mut unbound = unbound_attempts(state, &mut tx, &batch, Rows::Snapshot).await?;
            fenced_attempts(&mut tx, &batch, &mut unbound).await?;
            let (_, refusals, held) = batch_sources(&mut tx, &batch, &unbound, now).await?;
            let reasons: BTreeMap<_, _> = refusals
                .list()
                .into_iter()
                .map(|r| ((r.source_id, r.generation), r.reason))
                .collect();
            for record in chunk {
                let p = &record.body.provenance;
                let key = (p.source_id, p.source_generation);
                let outcome = if standing.contains(&key) {
                    Predicted::Refuse {
                        reason: RefusalReason::Refused,
                    }
                } else if let Some(class) = held.get(&key) {
                    let proof = authenticate(state, &mut tx, node, record, Rows::Snapshot).await?;
                    let active = match &proof {
                        Ok(proof) if proof.evidence == Evidence::CatalogDerivation => {
                            let policy = AuthorityPolicy::TerminalActive;
                            let session = &record.body.binding.session;
                            authority::load(state, &mut tx, session, policy, Rows::Snapshot)
                                .await
                                .is_ok()
                        }
                        _ => false,
                    };
                    if active && *class == Class::MissingEnrollment {
                        Predicted::AcceptAfterEnrollment
                    } else {
                        Predicted::Quarantine {
                            class: *class,
                            recovery: Authenticated::recoverability(&proof),
                        }
                    }
                } else if let Some(reason) = reasons.get(&key) {
                    Predicted::Refuse { reason: *reason }
                } else {
                    Predicted::Accept
                };
                out.push(predicted(record, outcome));
            }
            // A refusal recorded against an enrolled source stands for later batches.
            for (source, generation, _, _) in refusals.recorded(&batch) {
                standing.insert((source, generation));
            }
        }
    }
    tx.rollback().await?;
    let mut totals = BTreeMap::new();
    for entry in &out {
        let name = serde_json::to_value(&entry.predicted)
            .ok()
            .and_then(|v| v.get("outcome").and_then(Value::as_str).map(str::to_owned))
            .unwrap_or_default();
        *totals.entry(name).or_insert(0) += 1;
    }
    Ok(Preflight {
        node_id: node,
        acknowledged_through: acknowledged,
        evaluated_at_ms: now,
        entries: out,
        totals,
    })
}

fn predicted(record: &ObservationRecord, predicted: Predicted) -> PredictedEntry {
    let p = &record.body.provenance;
    PredictedEntry {
        sequence: record.body.sequence,
        event_id: record.event_id,
        source_id: p.source_id,
        generation: p.source_generation,
        attempt_id: record.body.binding.attempt_id,
        predicted,
    }
}
