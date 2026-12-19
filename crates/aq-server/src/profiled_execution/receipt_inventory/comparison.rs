use super::wire::{Item, Kind, Request};
use crate::error::AppError;
use aq_admission::{Digest, LaunchBinding, SessionIdentity};
use aq_phase_terminal_protocol::{self as frozen, refresh_v1};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sqlx::{Row, postgres::PgRow};
use std::collections::HashSet;
use uuid::Uuid;

type Verdict = Result<Value, &'static str>;

// Database rows have sorted JSON keys. The pinned terminal profiles and Axum's
// Json response serialize the nominal structs in field order on the wire.
fn encode<T: serde::Serialize>(v: &T) -> Result<Vec<u8>, AppError> {
    serde_json::to_vec(v).map_err(|_| AppError::Internal)
}
fn evidence<T: serde::Serialize, A: serde::Serialize>(
    request: &T,
    ack: Option<&A>,
) -> Result<(Digest, Value), AppError> {
    let digest = Digest::of(&encode(request)?);
    let bytes = ack.map(encode).transpose()?;
    let view = json!({"request_digest":digest,"ack_digest":bytes.as_deref().map(Digest::of),
        "ack_body_b64":bytes.as_deref().map(|b|STANDARD.encode(b))});
    Ok((digest, view))
}

fn started_wire(request: &[u8], ack: Option<&[u8]>) -> Result<(Digest, Value), AppError> {
    macro_rules! profile {
        ($p:ident) => {
            if let Ok(q) = $p::decode_started_request(request) {
                let r = ack
                    .map(|b| $p::decode_started_receipt(b, &q))
                    .transpose()
                    .map_err(|_| AppError::Internal)?;
                return evidence(&q, r.as_ref());
            }
        };
    }
    profile!(frozen);
    profile!(refresh_v1);
    Err(AppError::Internal)
}

// A replay after a lost central write can mint a new server timestamp and
// revision. Show the exact acknowledged bytes for this same request only.
fn stopped_wire(request: &[u8], ack: &[u8]) -> Result<(Digest, Value), AppError> {
    macro_rules! profile {
        ($p:ident) => {
            if let Ok(q) = $p::decode_stopped_request(request) {
                let r = $p::decode_stopped_receipt(ack, &q).map_err(|_| AppError::Internal)?;
                return evidence(&q, Some(&r));
            }
        };
    }
    profile!(frozen);
    profile!(refresh_v1);
    Err(AppError::Internal)
}

/// The central digests receipt-inventory-v2 compares a sealed outbox against.
struct Central {
    started: Option<(Digest, Value)>,
    stopped: Option<(Digest, Value)>,
    /// The current report's body digest and whether it reports no changes.
    result: Option<(Digest, bool)>,
}

fn central(row: &PgRow) -> Result<Central, AppError> {
    let started = row
        .get::<Option<Vec<u8>>, _>("started_request")
        .as_deref()
        .map(|q| {
            started_wire(
                q,
                row.get::<Option<Vec<u8>>, _>("started_receipt").as_deref(),
            )
        })
        .transpose()?;
    let stopped = row
        .get::<Option<Vec<u8>>, _>("stopped_request")
        .as_deref()
        .map(|q| {
            let ack = row
                .get::<Option<Vec<u8>>, _>("stopped_receipt")
                .ok_or(AppError::Internal)?;
            stopped_wire(q, &ack)
        })
        .transpose()?;
    let result = row
        .get::<Option<Vec<u8>>, _>("report_bytes")
        .as_deref()
        .map(|b| {
            let r =
                aq_admission::result_record::decode_report(b).map_err(|_| AppError::Internal)?;
            Ok::<_, AppError>((
                Digest::of(&encode(&r)?),
                aq_delivery::git_grant::reports_no_changes(&r),
            ))
        })
        .transpose()?;
    Ok(Central {
        started,
        stopped,
        result,
    })
}

pub(super) fn inspect(
    request: &Request,
    item: &Item,
    row: Option<&PgRow>,
) -> Result<Verdict, AppError> {
    let Some(row) = row else {
        return Ok(Err("unknown_attempt"));
    };
    let binding: LaunchBinding =
        serde_json::from_value(row.get("launch_binding")).map_err(|_| AppError::Internal)?;
    let SessionIdentity::Remote {
        node_id,
        boot_id,
        attempt_id,
        assignment_generation,
        ..
    } = binding.session
    else {
        return Ok(Err("node_scope_mismatch"));
    };
    if node_id != request.node_id
        || row.get::<Option<String>, _>("machine_key").as_deref() != Some(&request.machine_id)
    {
        return Ok(Err("node_scope_mismatch"));
    }
    if attempt_id != item.attempt_id || binding.attempt_id != item.attempt_id {
        return Ok(Err("unknown_attempt"));
    }
    if binding.assignment_generation != item.generation || assignment_generation != item.generation
    {
        return Ok(Err("generation_mismatch"));
    }
    if boot_id != request.boot_id {
        return Ok(Err("boot_mismatch"));
    }
    // A stopped attempt whose compute is released no longer owns its slot, so
    // a newer occupant there says nothing about its receipts. Compare it by its
    // own attempt, generation and boot; the occupant is never read or changed.
    let archived = row.get::<Option<Vec<u8>>, _>("stopped_request").is_some()
        && row.get::<Option<bool>, _>("compute_released") == Some(true);
    if row.get::<i32, _>("slot") != item.slot as i32
        || (row.get::<bool, _>("slot_reassigned") && !archived)
    {
        return Ok(Err("slot_reassigned"));
    }

    let Central {
        started,
        stopped,
        result,
    } = central(row)?;
    let stop = stopped.as_ref().map(|(digest, _)| digest);
    let report_id = row.get::<Option<Uuid>, _>("report_id");
    if stop.is_some_and(|d| d != &item.stopped_digest) {
        return Ok(Err("digest_mismatch"));
    }
    if let Some((digest, unchanged)) = &result {
        let Some(r) = &item.result else {
            return Ok(Err("digest_mismatch"));
        };
        // confirm_headers deliberately omits the push when a no-change
        // attempt sends its prepared HEAD. Compare the exact grant pair
        // only in that case. This never creates delivery evidence.
        let prepared = *unchanged
            && r.pushed_ref.is_some()
            && r.pushed_ref == row.get::<Option<String>, _>("prepared_ref")
            && r.pushed_head == row.get::<Option<String>, _>("prepared_head");
        let recorded = r.pushed_ref == row.get::<Option<String>, _>("task_ref")
            && r.pushed_head == row.get::<Option<String>, _>("pushed_head");
        if Some(r.report_id) != report_id || &r.body_digest != digest || !(recorded || prepared) {
            return Ok(Err("digest_mismatch"));
        }
    }
    let missing_stop = stop.is_none();
    let missing_result = item.result.is_some() && result.is_none();
    let mut missing_seq = Vec::new();
    let mut sequences = HashSet::new();
    let mut kinds = HashSet::new();
    for e in &item.outbox {
        if !sequences.insert(e.local_seq) || !kinds.insert(e.kind) {
            return Ok(Err("ambiguous_match"));
        }
        let central = match e.kind {
            Kind::Started => started.as_ref().map(|(digest, _)| digest),
            Kind::Stopped if e.digest == item.stopped_digest => stop,
            Kind::Result
                if item
                    .result
                    .as_ref()
                    .is_some_and(|r| r.body_digest == e.digest) =>
            {
                result.as_ref().map(|(digest, _)| digest)
            }
            Kind::Event => return Ok(Err("outbox_entry_unknown")),
            _ => return Ok(Err("digest_mismatch")),
        };
        match central {
            Some(digest) if *digest != e.digest => return Ok(Err("digest_mismatch")),
            None if e.kind == Kind::Started => return Ok(Err("digest_mismatch")),
            None => missing_seq.push(e.local_seq),
            _ => {}
        }
    }
    let release = match row.get::<Option<bool>, _>("compute_released") {
        Some(true) => "released",
        Some(false) => "held",
        None => "none",
    };
    let handoff = match (report_id, row.get::<bool, _>("delivery_facts_recorded")) {
        (None, _) => "none",
        (Some(_), true) => "delivered",
        (Some(_), false) => "pending",
    };
    Ok(Ok(
        json!({"status":if missing_stop || missing_result || !missing_seq.is_empty() {"missing"}else{"complete"},
        "refusal":null,"missing":{"stopped":missing_stop,"result":missing_result,"outbox_local_seqs":missing_seq},
        "started":started.map(|(_,view)|view),"stopped":stopped.map(|(_,view)|view),
        "release":{"state":release,"at_ms":null},"handoff":{"state":handoff,"report_id":report_id}}),
    ))
}

/// The server's side of the comparison, as `attempt.source_handoff.show` reports it.
pub(super) fn expected(row: &PgRow) -> Result<Value, AppError> {
    let c = central(row)?;
    Ok(json!({
        "started_digest": c.started.as_ref().map(|(d, _)| d),
        "stopped_digest": c.stopped.as_ref().map(|(d, _)| d),
        "result": c.result.as_ref().map(|(digest, unchanged)| json!({
            "report_id": row.get::<Option<Uuid>, _>("report_id"),
            "body_digest": digest, "no_changes": unchanged,
            "task_ref": row.get::<Option<String>, _>("task_ref"),
            "pushed_head": row.get::<Option<String>, _>("pushed_head"),
            "prepared_ref": row.get::<Option<String>, _>("prepared_ref"),
            "prepared_head": row.get::<Option<String>, _>("prepared_head"),
        })),
    }))
}

/// Both sides of a `digest_mismatch` refusal and the fields that differ. The
/// worker's sealed digests are evidence only; they never replace a central receipt.
pub(super) fn mismatch(item: &Item, row: &PgRow) -> Result<Value, AppError> {
    let expected = expected(row)?;
    let c = central(row)?;
    let mut differs = Vec::new();
    if c.stopped
        .as_ref()
        .is_some_and(|(d, _)| *d != item.stopped_digest)
    {
        differs.push("stopped_digest".to_owned());
    }
    match (&c.result, &item.result) {
        (Some(_), None) => differs.push("result_missing_from_worker".to_owned()),
        (Some((digest, _)), Some(r)) => {
            if Some(r.report_id) != row.get::<Option<Uuid>, _>("report_id") {
                differs.push("result_report_id".to_owned());
            }
            if r.body_digest != *digest {
                differs.push("result_body_digest".to_owned());
            }
            let recorded = r.pushed_ref == row.get::<Option<String>, _>("task_ref")
                && r.pushed_head == row.get::<Option<String>, _>("pushed_head");
            let prepared = r.pushed_ref == row.get::<Option<String>, _>("prepared_ref")
                && r.pushed_head == row.get::<Option<String>, _>("prepared_head");
            if !recorded && !prepared {
                differs.push("result_pushed_ref".to_owned());
            }
        }
        _ => {}
    }
    for e in &item.outbox {
        let central = match e.kind {
            Kind::Started => c.started.as_ref().map(|(d, _)| d),
            Kind::Stopped => c.stopped.as_ref().map(|(d, _)| d),
            Kind::Result => c.result.as_ref().map(|(d, _)| d),
            Kind::Event => None,
        };
        let sealed_pair = match e.kind {
            Kind::Stopped => e.digest == item.stopped_digest,
            Kind::Result => item
                .result
                .as_ref()
                .is_some_and(|r| r.body_digest == e.digest),
            _ => true,
        };
        if !sealed_pair
            || central.is_some_and(|d| *d != e.digest)
            || (central.is_none() && e.kind == Kind::Started)
        {
            differs.push(format!("outbox:{}:{}", e.local_seq, kind_name(e.kind)));
        }
    }
    let observed = json!({
        "stopped_digest": item.stopped_digest,
        "result": item.result.as_ref().map(|r| json!({
            "report_id": r.report_id, "body_digest": r.body_digest,
            "pushed_ref": r.pushed_ref, "pushed_head": r.pushed_head,
        })),
        "outbox": item.outbox.iter().map(|e| json!({
            "local_seq": e.local_seq, "kind": kind_name(e.kind), "digest": e.digest,
        })).collect::<Vec<_>>(),
    });
    Ok(json!({"expected": expected, "observed": observed, "differs": differs}))
}

fn kind_name(kind: Kind) -> &'static str {
    match kind {
        Kind::Started => "started",
        Kind::Stopped => "stopped",
        Kind::Result => "result",
        Kind::Event => "event",
    }
}
