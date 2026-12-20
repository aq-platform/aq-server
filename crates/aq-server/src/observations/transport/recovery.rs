use super::*;
use aq_observation_admission::CursorGap;

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecoveryRequest {
    pub operation_id: Uuid,
    pub reason: String,
    pub gap: CursorGap,
}

#[derive(Serialize)]
pub(crate) struct RecoveryReceipt {
    request: RecoveryRequest,
    actor_id: Uuid,
    recorded_at_ms: i64,
    first_missing_sequence: u64,
    last_missing_sequence: u64,
}

impl RecoveryReceipt {
    fn new(request: RecoveryRequest, actor_id: Uuid, recorded_at_ms: i64) -> Self {
        Self {
            first_missing_sequence: request.gap.server_through + 1,
            last_missing_sequence: request.gap.worker_acknowledged_through,
            request,
            actor_id,
            recorded_at_ms,
        }
    }
}

async fn lock_cursor(tx: &mut Transaction<'_, Postgres>, node: Uuid) -> Result<u64> {
    let cursor: i64 = sqlx::query_scalar(
        "SELECT through_sequence FROM observation_nodes WHERE node_id=$1 FOR UPDATE",
    )
    .bind(node)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(Error::Conflict)?;
    u64::try_from(cursor).map_err(|_| Error::Invalid)
}

/// If the worker missed a committed AdvanceBoot and has since restarted,
/// the active transport boot can predate the admitted registration. Require
/// the exact retained transition, including the end of the worker's spool.
async fn check_pending_boot(
    tx: &mut Transaction<'_, Postgres>,
    gap: &CursorGap,
    owner: &Owner,
) -> Result<()> {
    let row = sqlx::query(
        "SELECT request,receipt FROM observation_transport_receipts
         WHERE node_id=$1 AND owner_revision=$2 AND claimed_boot_id=$3",
    )
    .bind(gap.node_id)
    .bind(integer(owner.revision)?)
    .bind(owner.current_boot_id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(Error::Conflict)?;
    let request: Request = parse(row.get("request"))?;
    let receipt: Receipt = parse(row.get("receipt"))?;
    let contract::Operation::AdvanceBoot {
        expected_revision,
        next_sequence,
        ..
    } = &request.operation
    else {
        return Err(Error::Conflict);
    };
    let last = gap
        .retained
        .as_ref()
        .map_or(gap.worker_acknowledged_through, |r| r.last);
    if *expected_revision != gap.worker_owner_revision
        || last.checked_add(1) != Some(*next_sequence)
        || &receipt.resulting_owner != owner
        || receipt.validate_against(&request).is_err()
    {
        return Err(Error::Conflict);
    }
    Ok(())
}

/// Returns whether recovery also needs a current worker report for an
/// AdvanceBoot committed before the most recent worker restart.
async fn check_gap(
    tx: &mut Transaction<'_, Postgres>,
    gap: &CursorGap,
    boot: Uuid,
    cursor: u64,
) -> Result<bool> {
    let owner = load(tx, gap.node_id).await?.ok_or(Error::Conflict)?;
    if cursor != gap.server_through
        || cursor >= gap.worker_acknowledged_through
        || boot != gap.admitted_boot_id
        || owner.phase != contract::Phase::Active
        || owner.marker.owner_id != gap.owner_id
        || owner.marker.store_id != gap.store_id
        || owner.revision != gap.server_owner_revision
    {
        return Err(Error::Conflict);
    }
    let restarted = owner.revision != gap.worker_owner_revision && owner.current_boot_id != boot;
    if restarted {
        check_pending_boot(tx, gap, &owner).await?;
    }
    Ok(restarted)
}

async fn mark_gap(
    tx: &mut Transaction<'_, Postgres>,
    node: Uuid,
    boot: Uuid,
    acknowledged: i64,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO observation_cursor_gaps(node_id,boot_id,worker_acknowledged_through)
         VALUES($1,$2,$3) ON CONFLICT(node_id) DO UPDATE SET
         boot_id=EXCLUDED.boot_id, worker_acknowledged_through=EXCLUDED.worker_acknowledged_through
         WHERE observation_cursor_gaps.boot_id<>EXCLUDED.boot_id
            OR observation_cursor_gaps.worker_acknowledged_through<EXCLUDED.worker_acknowledged_through",
    )
    .bind(node)
    .bind(boot)
    .bind(acknowledged)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// An authenticated worker can mark its signal missing. Only the separate
/// owner recovery command can change the baseline.
pub(in crate::observations) async fn report(
    state: &AppState,
    context: &crate::worker_api::AuthenticatedNode,
    gap: &CursorGap,
) -> Result<()> {
    gap.validate().map_err(|_| Error::Invalid)?;
    let subject = NodeSubject::Authenticated(context);
    let node = subject.id();
    if node != gap.node_id {
        return Err(Error::Refused);
    }
    let mut tx = state.store.observation_pool.begin().await?;
    subject.lock(&mut tx).await?;
    let boot = boot(&mut tx, node).await?;
    let cursor = lock_cursor(&mut tx, node).await?;
    check_gap(&mut tx, gap, boot, cursor).await?;
    mark_gap(
        &mut tx,
        node,
        boot,
        integer(gap.worker_acknowledged_through)?,
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

/// The audit fact and baseline are committed together under the ingress cursor
/// lock. Keep the owner and its receipts so AdvanceBoot can replay as issued.
pub(in crate::observations) async fn recover(
    state: &AppState,
    actor: Uuid,
    request: RecoveryRequest,
) -> Result<RecoveryReceipt> {
    let gap = &request.gap;
    gap.validate().map_err(|_| Error::Invalid)?;
    if request.operation_id.is_nil()
        || request.reason.trim().is_empty()
        || request.reason.len() > 2048
    {
        return Err(Error::Invalid);
    }
    let node = gap.node_id;
    let mut tx = state.store.observation_pool.begin().await?;
    live_node(&mut tx, node).await?;
    let boot = boot(&mut tx, node).await?;
    let cursor = lock_cursor(&mut tx, node).await?;
    let previous: Option<(Uuid, i64, Value)> = sqlx::query_as(
        "SELECT actor_id,recorded_at_ms,request FROM observation_cursor_recoveries
         WHERE node_id=$1 AND operation_id=$2",
    )
    .bind(node)
    .bind(request.operation_id)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some((recorded_actor, recorded_at, saved)) = previous {
        if recorded_actor != actor || parse::<RecoveryRequest>(saved)? != request {
            return Err(Error::Conflict);
        }
        tx.commit().await?;
        return Ok(RecoveryReceipt::new(request, actor, recorded_at));
    }

    let restarted = check_gap(&mut tx, gap, boot, cursor).await?;
    let baseline = integer(gap.worker_acknowledged_through)?;
    let reported: Option<i64> = sqlx::query_scalar(
        "SELECT worker_acknowledged_through FROM observation_cursor_gaps
         WHERE node_id=$1 AND boot_id=$2",
    )
    .bind(node)
    .bind(boot)
    .fetch_optional(&mut *tx)
    .await?;
    if reported.is_some_and(|n| n > baseline) || (restarted && reported != Some(baseline)) {
        return Err(Error::Conflict);
    }
    let now = (state.clock)().timestamp_millis();
    sqlx::query(
        "INSERT INTO observation_cursor_recoveries(node_id,operation_id,actor_id,recorded_at_ms,request)
         VALUES($1,$2,$3,$4,$5)",
    )
    .bind(node)
    .bind(request.operation_id)
    .bind(actor)
    .bind(now)
    .bind(value(&request)?)
    .execute(&mut *tx)
    .await?;
    // A new baseline makes ingress possible. The next delivered batch proves
    // the worker resumed, including when an operator diagnosed an older worker.
    mark_gap(&mut tx, node, boot, baseline).await?;
    sqlx::query("UPDATE observation_nodes SET through_sequence=$2 WHERE node_id=$1")
        .bind(node)
        .bind(baseline)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(RecoveryReceipt::new(request, actor, now))
}
