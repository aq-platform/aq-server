//! A retained integration's task ref that central aq-git no longer has (its
//! state was replaced or lost the ref) is made again from the attempt's
//! retained checkpoint: the exact commit its source transfer retained, after
//! AQ's acknowledgement and aq-git's import journal and retention agree on
//! that commit and the manifest digest. Nothing else creates or moves the ref.
use super::*;
use aq_delivery::commands::{GitTarget, SocketGit, task_branch};

/// What central aq-git and the retained source transfer allow for a task ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TaskRef {
    /// The task ref is in central aq-git.
    Present,
    /// The ref was absent and is now at `head`, the checkpoint `transfer` retained.
    Restored { transfer: Uuid, head: String },
    /// The ref is absent and `transfer` can recreate it, but central Git could not be
    /// read or updated now (`verified`: aq-git confirmed the retained artifact).
    Pending {
        transfer: Option<Uuid>,
        verified: bool,
    },
    /// The ref is absent and no retained artifact can recreate it: the attempt has no
    /// acknowledged retained checkpoint, or aq-git no longer holds the exact one.
    Unrecoverable { transfer: Option<Uuid> },
}

/// One read of central aq-git: its result, a definite "no such record", or no answer.
enum Read {
    Found(Value),
    Missing,
    Unavailable,
}

async fn read(rt: &Runtime, target: &GitTarget, operation: &str, params: Value) -> Read {
    let request_id = json!(Uuid::new_v4());
    let request = json!({
        "protocol_version":1,"request_id":request_id,"operation":operation,
        "repository_id":target.repository_id,"expected_binding_generation":target.binding_generation,
        "params":params,"deadline_ms":5000,
    });
    let reply = tokio::time::timeout(Duration::from_secs(10), git_reply(rt, &request)).await;
    let Ok(Ok(mut reply)) = reply else {
        return Read::Unavailable;
    };
    if reply["protocol_version"] == 1 && reply["request_id"] == request_id && reply["ok"] == false {
        return match reply["error"]["code"].as_str() {
            Some("operation_not_found" | "retention_not_found") => Read::Missing,
            _ => Read::Unavailable,
        };
    }
    if !successful_reply(&reply, &request_id) || reply.get("operation_id").is_some() {
        return Read::Unavailable;
    }
    Read::Found(reply["result"].take())
}

/// The retained checkpoint transfer of `attempt` to recreate its task ref from:
/// the one its current result pins first, else its newest retained checkpoint.
async fn retained_transfer(state: &AppState, attempt: Uuid) -> Result<Option<(Uuid, Uuid)>> {
    sqlx::query_as(
        "SELECT t.transfer_id,t.node_id FROM source_transfers t
         LEFT JOIN profiled_result_heads h ON h.attempt_id=t.attempt_id
         LEFT JOIN profiled_result_reports r ON r.report_id=h.report_id
         WHERE t.attempt_id=$1 AND t.state='retained' AND t.receipt IS NOT NULL
         ORDER BY COALESCE(convert_from(r.report_bytes,'UTF8')::jsonb->'source_receipt_ids'
             ? t.import_operation_id::text,false) DESC,
           t.checkpoint_sequence DESC NULLS LAST,t.updated_at DESC,t.transfer_id
         LIMIT 1",
    )
    .bind(attempt)
    .fetch_optional(&state.store.pool)
    .await
    .map_err(internal)
}

/// AQ's own record of the transfer: retained, with a receipt for exactly its manifest's
/// checkpoint in `target`, and the import acknowledgement that receipt was made from.
async fn recorded(
    state: &AppState,
    (transfer, node): (Uuid, Uuid),
    target: &GitTarget,
) -> Result<Option<(Transfer, CentralRetentionReceipt)>> {
    use aq_delivery::source_transport::{matches_import_receipt, receiver_id};
    let mut tx = state.store.pool.begin().await.map_err(internal)?;
    let t = match super::transfer(&mut tx, node, transfer).await {
        Ok(t) => t,
        Err(AppError::Conflict(_) | AppError::NotFound(_)) => return Ok(None),
        Err(e) => return Err(e),
    };
    let acknowledgement: Option<Value> =
        sqlx::query_scalar("SELECT central_receipt FROM source_transfers WHERE transfer_id=$1")
            .bind(transfer)
            .fetch_one(&mut *tx)
            .await
            .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    let (Some(receipt), Some(acknowledgement)) = (t.receipt.clone(), acknowledgement) else {
        return Ok(None);
    };
    let m = &t.manifest;
    let generation = aq_delivery::binding_refs::current(
        &state.store.pool,
        m.source.repository_id,
        m.source.binding_generation,
    )
    .await
    .map_err(internal)?;
    let exact = t.state == "retained"
        && m.validate().is_ok()
        && receipt.validate().is_ok()
        && m.role == aq_worker_protocol::SourceRole::Checkpoint
        && receipt.receipt_id == t.op
        && receipt.transfer_id == m.transfer_id
        && receipt.retention_handle == m.artifact_id
        && receipt.source == m.checkpoint
        && (receipt.repository_id, receipt.binding_generation)
            == (m.source.repository_id, m.source.binding_generation)
        && (m.source.repository_id, generation)
            == (target.repository_id, target.binding_generation)
        && matches_import_receipt(&acknowledgement, &receipt).unwrap_or(false)
        && receiver_id(&acknowledgement).is_some_and(|id| !id.is_nil());
    Ok(exact.then_some((t, receipt)))
}

/// aq-git's import journal names the manifest digest AQ recorded, and its retention of the
/// transfer still holds exactly the checkpoint commit, unreleased. `None`: no answer now.
async fn retained_centrally(
    rt: &Runtime,
    target: &GitTarget,
    t: &Transfer,
    receipt: &CentralRetentionReceipt,
) -> Option<bool> {
    let journal = match read(
        rt,
        target,
        "operation.show",
        json!({"target_operation_id":t.op}),
    )
    .await
    {
        Read::Found(journal) => journal,
        Read::Missing => return Some(false),
        Read::Unavailable => return None,
    };
    if reconciliation::completed_import(t, receipt, journal).is_err() {
        return Some(false);
    }
    let retention = match read(
        rt,
        target,
        "retention.inspect",
        json!({"handle_id":t.manifest.artifact_id,"limit":1}),
    )
    .await
    {
        Read::Found(retention) => retention,
        Read::Missing => return Some(false),
        Read::Unavailable => return None,
    };
    let record = RetentionRecord(&retention);
    Some(record.matches_checkpoint(&t.manifest) && record.unreleased())
}

/// Whether `task`'s ref is in central aq-git in `target` and, when it is not, whether the
/// retained checkpoint of `attempt` (the attempt the replacement resumes) can recreate it.
/// With `restore`, a verified checkpoint recreates the absent ref at its exact commit; without
/// it nothing is written.
pub(crate) async fn recover(
    state: &AppState,
    (task, attempt): (Uuid, Option<Uuid>),
    target: &GitTarget,
    restore: bool,
) -> Result<TaskRef> {
    let unverified = |transfer| TaskRef::Pending {
        transfer,
        verified: false,
    };
    let Some(rt) = state.source_retention.as_ref() else {
        return Ok(unverified(None));
    };
    let git = SocketGit::new(&rt.config.git_socket);
    let reference = task_branch(task);
    match git.show_ref(target, &reference).await {
        Ok(Some(_)) => return Ok(TaskRef::Present),
        Ok(None) => {}
        Err(_) => return Ok(unverified(None)),
    }
    let Some(attempt) = attempt else {
        return Ok(TaskRef::Unrecoverable { transfer: None });
    };
    let Some(row) = retained_transfer(state, attempt).await? else {
        return Ok(TaskRef::Unrecoverable { transfer: None });
    };
    let transfer = Some(row.0);
    let Some((t, receipt)) = recorded(state, row, target).await? else {
        return Ok(TaskRef::Unrecoverable { transfer });
    };
    match retained_centrally(rt, target, &t, &receipt).await {
        Some(true) => {}
        Some(false) => return Ok(TaskRef::Unrecoverable { transfer }),
        None => return Ok(unverified(transfer)),
    }
    let verified = TaskRef::Pending {
        transfer,
        verified: true,
    };
    let socket = state
        .config
        .delivery
        .as_ref()
        .and_then(|d| d.git_http_socket.as_deref());
    let (Some(socket), true) = (socket, restore) else {
        return Ok(verified);
    };
    let head = receipt.source.hex.clone();
    let Ok((limits, _)) = aq_role_settings::delivery_limits(&state.store.pool).await else {
        return Ok(verified);
    };
    // A plain push under the attempt's own grant range: the operation only correlates it.
    let operation = Uuid::new_v5(&row.0, format!("task-ref-restore/{head}").as_bytes());
    let pushed = aq_delivery::git_grant::restore_task_ref(
        socket,
        target,
        (&reference, &t.manifest.source.base.hex, &head),
        operation,
        limits.max_push_bytes,
    )
    .await;
    // A lost reply is settled by the ref itself, as for every central push.
    match git.show_ref(target, &reference).await {
        Ok(Some(now)) if now == head => {
            tracing::info!(%task, %attempt, transfer = %row.0, %head,
                "restored the missing task ref from its retained checkpoint");
            Ok(TaskRef::Restored {
                transfer: row.0,
                head,
            })
        }
        Ok(Some(now)) => {
            tracing::warn!(%task, transfer = %row.0, %head, %now,
                "the task ref reappeared at another commit while restoring it");
            Ok(TaskRef::Present)
        }
        _ => {
            tracing::warn!(%task, transfer = %row.0, %head, report = ?pushed,
                "the retained checkpoint did not recreate the task ref");
            Ok(verified)
        }
    }
}
