//! The D1 automatic publish for D3's default completion policy, for attempts
//! without a Git grant (projects not enrolled in delivery; spec 0016 section 7).
use super::{SourceHead, current_head};
use crate::{
    AppState,
    delivery::{DeliverRequest, DeliveryError, DeliveryService, PublicationMode},
    profiled_execution::{
        results,
        settlement::{
            automatic::{AutoDisposition, AutoSettlement, settle_after_record},
            owner::*,
        },
    },
};
use aq_worker_protocol::{ObjectAlgorithm, ObjectId};
use serde_json::{Value, json};
use std::{collections::HashSet, sync::Mutex};
use uuid::Uuid;

const HELD: &str = "delivery_evidence_missing";

// aq-git 0.2.0 cannot create a pull-request head branch and no GitHub
// credentials are configured (D0/D2): pull-request policies hold explicitly
// before any call, so no GitHub client is bound.
use crate::delivery::UnconfiguredGitHub as NoGitHub;

/// One in-process owner per report: a duplicate result POST never races a
/// running publication into a second evidence write.
static IN_FLIGHT: Mutex<Option<HashSet<Uuid>>> = Mutex::new(None);
struct Flight(Uuid);
impl Flight {
    fn take(report: Uuid) -> Option<Self> {
        let inserted = IN_FLIGHT
            .lock()
            .ok()?
            .get_or_insert_with(HashSet::new)
            .insert(report);
        // Dropping a Flight acquires IN_FLIGHT and removes the report. Only
        // construct one for the request that actually inserted the entry.
        if inserted { Some(Self(report)) } else { None }
    }
}
impl Drop for Flight {
    fn drop(&mut self) {
        if let Ok(mut set) = IN_FLIGHT.lock()
            && let Some(set) = set.as_mut()
        {
            set.remove(&self.0);
        }
    }
}

/// True when D3 holds this settlement only on missing delivery evidence.
pub fn awaits_delivery(s: &AutoSettlement) -> bool {
    s.disposition == AutoDisposition::Held && s.reason.as_deref() == Some(HELD)
}

/// Publish a held result and let D3 re-evaluate it. Idempotent per report.
/// The caller runs this detached from any client request, so a dropped
/// request can never cancel a publication between dispatch and receipt.
pub async fn deliver_then_settle(
    state: &AppState,
    delivery: &DeliveryService,
    report_id: Uuid,
) -> Result<Option<AutoSettlement>> {
    let Some(_flight) = Flight::take(report_id) else {
        return Ok(None);
    };
    let Some(settled) = settle_after_record(state, report_id).await? else {
        waiters::forget(state, report_id).await?;
        return Ok(None);
    };
    if !awaits_delivery(&settled) {
        // Settled, cancelled or no longer accepted: a destination waiter ends.
        waiters::forget(state, report_id).await?;
        return Ok(Some(settled));
    }
    // Boxed: the publication future is large, and callers await this inline.
    match Box::pin(publish(state, delivery, report_id)).await? {
        // A destination waiter stays remembered (see `waiters`).
        Step::Held => Ok(Some(settled)),
        // Evidence was recorded, or acceptance no longer holds (for example a
        // cancellation landed): D3 re-evaluates either way. The waiter ends
        // only after that settlement, so a failed one is still resumed.
        Step::Recorded | Step::NotAccepted => {
            let settled = settle_after_record(state, report_id).await?;
            waiters::forget(state, report_id).await?;
            Ok(settled)
        }
    }
}

enum Step {
    Recorded,
    /// Nothing recorded; the result stays held for a later replay.
    Held,
    /// D3's acceptance no longer holds; nothing was sent to aq-git's publish.
    NotAccepted,
}

mod admission;
pub mod ancestry;
mod candidate;
mod dispatch;
mod evidence;
mod waiters;
use crate::delivery::{
    publication_evidence::{
        Candidate, PublicationStatus, PublicationTarget, Recorded, SavedCheckpoint, moved_target,
    },
    source_checks::Repository,
};
use admission::{Fence, fence, release_fence};
use candidate::Publication;
use evidence::Prepared;
pub use waiters::{Resumed, resume_waiters};

/// Publish only the retained source selected for this result.
async fn publish(state: &AppState, delivery: &DeliveryService, report_id: Uuid) -> Result<Step> {
    let Some(publication) = Publication::load(state, report_id).await? else {
        return Ok(Step::Held);
    };
    // The direct-publish path has no reviewable PR. Either mode blocks
    // landing here until the exact retained report is released.
    let mut admission = state.store.pool.begin().await.map_err(db)?;
    let task = aq_delivery::admission_holds::Task {
        project: publication.result.spec.lifecycle.project_id,
        task: publication.result.spec.task.task_id,
    };
    task.lock(&mut admission).await.map_err(db)?;
    let revision = aq_delivery::admission_holds::Revision {
        result_id: Some(report_id),
        ..Default::default()
    };
    if task
        .gate(&mut admission, &revision, true)
        .await
        .map_err(db)?
        .0
    {
        waiters::wait(
            state,
            delivery,
            (report_id, publication.result.report.binding.attempt_id),
            (
                publication.result.spec.source.repository_id,
                &publication.target.policy.target,
            ),
        )
        .await?;
        return Ok(Step::Held);
    }
    let Some(prepared) = publication.prepare(state, delivery).await? else {
        return Ok(Step::Held);
    };
    let step = prepared.publish(state, delivery).await?;
    admission.commit().await.map_err(db)?;
    Ok(step)
}
