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
fn started_wire(request: &[u8], ack: Option<&[u8]>) -> Result<(Digest, Value), AppError> {
    macro_rules! profile {
        ($p:ident) => {
            if let Ok(q)=$p::decode_started_request(request){
                let digest=Digest::of(&encode(&q)?);
                let bytes=ack.map(|b| $p::decode_started_receipt(b,&q)
                    .map_err(|_|AppError::Internal).and_then(|r| encode(&r))).transpose()?;
                let view=json!({"request_digest":digest,"ack_digest":bytes.as_deref().map(Digest::of),
                    "ack_body_b64":bytes.as_deref().map(|b|STANDARD.encode(b))});
                return Ok((digest,view))
            }
        }
    }
    profile!(frozen);
    profile!(refresh_v1);
    Err(AppError::Internal)
}
fn stopped_digest(bytes: &[u8]) -> Result<Digest, AppError> {
    if let Ok(q) = frozen::decode_stopped_request(bytes) {
        return Ok(Digest::of(&encode(&q)?));
    }
    let q = refresh_v1::decode_stopped_request(bytes).map_err(|_| AppError::Internal)?;
    Ok(Digest::of(&encode(&q)?))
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
    if row.get::<i32, _>("slot") != item.slot as i32 || row.get::<bool, _>("slot_reassigned") {
        return Ok(Err("slot_reassigned"));
    }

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
    let stop = row
        .get::<Option<Vec<u8>>, _>("stopped_request")
        .as_deref()
        .map(stopped_digest)
        .transpose()?;
    let result = row
        .get::<Option<Vec<u8>>, _>("report_bytes")
        .as_deref()
        .map(|b| {
            let r =
                aq_admission::result_record::decode_report(b).map_err(|_| AppError::Internal)?;
            Ok::<_, AppError>(Digest::of(&encode(&r)?))
        })
        .transpose()?;
    let report_id = row.get::<Option<Uuid>, _>("report_id");
    if stop.as_ref().is_some_and(|d| d != &item.stopped_digest) {
        return Ok(Err("digest_mismatch"));
    }
    if let Some(digest) = &result {
        let Some(r) = &item.result else {
            return Ok(Err("digest_mismatch"));
        };
        if Some(r.report_id) != report_id
            || &r.body_digest != digest
            || r.pushed_ref != row.get::<Option<String>, _>("task_ref")
            || r.pushed_head != row.get::<Option<String>, _>("pushed_head")
        {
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
            Kind::Stopped if e.digest == item.stopped_digest => stop.as_ref(),
            Kind::Result
                if item
                    .result
                    .as_ref()
                    .is_some_and(|r| r.body_digest == e.digest) =>
            {
                result.as_ref()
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
        "started":started.map(|(_,view)|view),"release":{"state":release,"at_ms":null},"handoff":{"state":handoff,"report_id":report_id}}),
    ))
}
