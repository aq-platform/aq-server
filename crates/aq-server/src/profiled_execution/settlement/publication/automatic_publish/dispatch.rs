use super::*;

/// Re-applications of the retained result on a target that moved since its base.
/// Each one follows a definitive `target_moved` refusal (nothing pushed); past the
/// bound the result is recorded unpublished as before.
const MAX_REBASES: usize = 3;
/// What a publish call settled.
enum Sent {
    Recorded(Recorded),
    /// Refused because the target moved to this head; nothing was pushed.
    Moved(ObjectId, Recorded),
    /// Another operation holds the destination; nothing was frozen or sent.
    Blocked,
}
impl<'a> Prepared<'a> {
    pub(super) async fn publish(
        self,
        state: &AppState,
        delivery: &DeliveryService,
    ) -> Result<Step> {
        let publication = self.publication;
        let report_id = publication.target.report_id;
        // Acceptance is re-checked under the common locks immediately before any
        // publish request, and the fence then keeps cancellation and abandonment
        // from interleaving with the publication.
        match fence(
            state,
            report_id,
            publication.source_op,
            &self.evidence(Some("publishing"), None, None),
        )
        .await?
        {
            Fence::Fenced => {}
            Fence::Recorded => return Ok(Step::Recorded),
            Fence::NotAccepted => {
                tracing::info!(%report_id, "acceptance no longer holds (cancelled, revoked, superseded or released); not published");
                return Ok(Step::NotAccepted);
            }
        }
        let mut prepared = self;
        let mut rebases = 0;
        loop {
            let recorded = match &prepared.candidate {
                Candidate::Conflicted(conflicted) => Recorded::Unpublished(conflicted.clone()),
                Candidate::Ready(candidate) => {
                    // Git submodules M9: recheck the expected old pin, the
                    // child receipt and metadata on the final candidate
                    // before its publish is frozen. A replay of a frozen
                    // publish only reconciles what was already sent.
                    let frozen = delivery
                        .frozen_inputs(prepared.target.publish_op)
                        .await
                        .map_err(|_| unavailable())?
                        .is_some();
                    let spec = &publication.result.spec;
                    let repository = Repository {
                        id: spec.source.repository_id,
                        generation: spec.source.repository_binding_generation,
                    };
                    let pins = if frozen {
                        Ok(())
                    } else {
                        crate::profiled_execution::git_grant::workspaces::submodules::pin_update::final_candidate(
                            state,
                            spec.task.task_id,
                            repository,
                            &prepared.base.hex,
                            &candidate.hex,
                        )
                        .await
                    };
                    if let Err(detail) = pins {
                        tracing::warn!(%report_id, %detail, "final candidate pin check refused; held");
                        return prepared.hold(state).await;
                    }
                    match prepared.dispatch(delivery, candidate).await? {
                        None => return prepared.hold(state).await,
                        Some(Sent::Blocked) => return prepared.wait(state, delivery).await,
                        Some(Sent::Recorded(recorded)) => recorded,
                        // The target moved outside this publication (for example a push to
                        // main outside AQ): re-apply the retained result on the observed
                        // head instead of discarding a successful result (11ea08ad).
                        Some(Sent::Moved(observed, _)) if rebases < MAX_REBASES => {
                            rebases += 1;
                            tracing::info!(%report_id, observed = %observed.hex, rebases, "publication target moved; re-applying the retained result on it");
                            let target = prepared.target.rebased(&observed);
                            let recorded = prepared.recorded.clone();
                            let next = publication.prepare_on(
                                state,
                                delivery,
                                target,
                                (recorded, observed),
                            );
                            match next.await? {
                                Some(next) => {
                                    prepared = next;
                                    continue;
                                }
                                None => return prepared.hold(state).await,
                            }
                        }
                        Some(Sent::Moved(_, refused)) => refused,
                    }
                }
            };
            return prepared.record(state, recorded).await;
        }
    }
    /// Nothing was pushed by this owner: release its fence, so the result stays
    /// held (retained) for a later replay, which rebuilds the same chain.
    async fn hold(&self, state: &AppState) -> Result<Step> {
        let publication = self.publication;
        let attempt = publication.result.report.binding.attempt_id;
        release_fence(state, attempt, publication.source_op).await?;
        Ok(Step::Held)
    }
    /// Held because another publication owns the destination: remembered as a
    /// waiter, which the server resumes through this same path once the
    /// destination is released (see `waiters`).
    async fn wait(&self, state: &AppState, delivery: &DeliveryService) -> Result<Step> {
        let step = self.hold(state).await?;
        let publication = self.publication;
        let report_id = self.target.report_id;
        let waiter = (report_id, publication.result.report.binding.attempt_id);
        let repository = publication.result.spec.source.repository_id;
        let destination = (repository, self.target.policy.target.as_str());
        let owner = waiters::wait(state, delivery, waiter, destination).await?;
        tracing::info!(%report_id, owner = ?owner, target = %self.target.policy.target, "publication destination is held by another operation; waiting for its release");
        Ok(step)
    }
    async fn dispatch(
        &self,
        delivery: &DeliveryService,
        candidate_oid: &ObjectId,
    ) -> Result<Option<Sent>> {
        let target = &self.target;
        let report_id = target.report_id;
        let publish_op = target.publish_op;
        let outcome = match delivery
            .deliver(
                &target.policy,
                DeliverRequest {
                    context: target.context(publish_op),
                    candidate_id: target.candidate_op,
                    expected_old: self.base.clone(),
                },
                &NoGitHub,
            )
            .await
        {
            Ok(o) => o,
            // A reply that fails validation after dispatch, or a lost receipt
            // write, proves nothing about the remote: the fence stays.
            Err(
                e @ (DeliveryError::Protocol
                | DeliveryError::Database(_)
                | DeliveryError::Json(_)
                | DeliveryError::Transport
                | DeliveryError::Indeterminate),
            ) => {
                let reason = json!({"reason":"publish_reply_unknown","error":e.to_string(),"operation_id":publish_op,"next":"operation.reconcile under a new operation ID; never a re-push"});
                return Ok(Some(Sent::Recorded(Recorded::Indeterminate(reason))));
            }
            Err(e) => {
                // Refused before any intent or dispatch: release the fence.
                tracing::warn!(%report_id, error = %e, "publication refused before dispatch; held");
                return Ok(None);
            }
        };
        let moved = moved_target(&outcome).cloned();
        match PublicationStatus::from_outcome(candidate_oid, outcome).map_err(|_| conflict())? {
            PublicationStatus::Recorded(recorded) => {
                return Ok(Some(match moved {
                    Some(observed) => Sent::Moved(observed, recorded),
                    None => Sent::Recorded(recorded),
                }));
            }
            PublicationStatus::DestinationBlocked => return Ok(Some(Sent::Blocked)),
            PublicationStatus::RecoveryBlocked(message) => {
                tracing::warn!(%report_id, message = %message, "aq-git recovery_blocked; held");
            }
            PublicationStatus::Failed(error) => {
                tracing::warn!(%report_id, code = %error, "publication failed before dispatch; held");
            }
        }
        Ok(None)
    }
}
