//! Production D7 [`Integration`] port over the D1 [`DeliveryService`].
//!
//! The adapter only maps calls: candidate creation, publication policy and
//! reconciliation stay inside D1 unchanged. The binding comes from the
//! project's revisioned repository binding (D2) plus the configured evidence
//! policy; review evidence comes from the review-decision service.
use super::*;
use crate::{
    delivery::{
        CandidateRequest, CandidateResult, CandidateState, CommitMetadata, DeliverRequest,
        DeliveryError, DeliveryOutcome, DeliveryService, ObservationRequest, OperationContext,
        ReconcileRequest, Resolution, RetryAdvice,
    },
    error::AppError,
    playbooks::config::IntegrationSettings,
};

// aq-git 0.2.0 cannot open pull requests and D1 refuses pull-request mode
// before any GitHub call, so production delivery binds no GitHub client.
use crate::delivery::UnconfiguredGitHub as NoGitHub;

pub struct DeliveryIntegration {
    state: crate::AppState,
    delivery: DeliveryService,
    settings: IntegrationSettings,
    reviews: Arc<crate::reviews::Service>,
    workspace: Uuid,
    project: Uuid,
    /// Namespace owner: the actor review decisions are inspected as.
    owner: Uuid,
}
impl DeliveryIntegration {
    pub(crate) fn new(
        state: &crate::AppState,
        delivery: DeliveryService,
        settings: &IntegrationSettings,
        config: &crate::playbooks::config::Loaded,
    ) -> Self {
        let namespace = &config.namespace;
        let reviews = Arc::new(crate::reviews::Service::new(
            state.clone(),
            config.keys.clone(),
        ));
        Self {
            state: state.clone(),
            delivery,
            settings: settings.clone(),
            reviews,
            workspace: namespace.workspace_id,
            project: namespace.project_id,
            owner: namespace.owner_user_id,
        }
    }
    fn own(&self, workspace: Uuid, project: Uuid) -> bool {
        workspace == self.workspace
            && (cfg!(feature = "scoped_playbooks") || project == self.project)
    }
}
fn context(operation: Uuid, repository: Uuid, generation: u64) -> OperationContext {
    OperationContext {
        operation_id: operation,
        repository_id: repository,
        binding_generation: generation,
    }
}

// Only deterministic input refusals are final; all other errors retain uncertainty.
fn delivery_refusal(error: DeliveryError) -> Result<String> {
    match error {
        DeliveryError::InvalidInput(_) => Ok("invalid_request".into()),
        DeliveryError::IdempotencyConflict => Ok("idempotency_conflict".into()),
        _ => Err(Error::Unknown),
    }
}

fn prepare_reply(candidate: CandidateResult) -> Result<PrepareReply> {
    match candidate.state {
        CandidateState::Ready => candidate
            .candidate
            .map(|candidate| PrepareReply::Prepared { candidate })
            .ok_or(Error::Unknown),
        CandidateState::Conflicted => Ok(PrepareReply::Conflict {
            step: candidate.conflict_step.map(|s| s as u64),
            paths: candidate
                .conflicting_paths
                .iter()
                .map(|p| {
                    hex::decode(&p.value)
                        .map(|b| String::from_utf8_lossy(&b).into_owned())
                        .unwrap_or_default()
                })
                .collect(),
            truncated: candidate.conflict_paths_truncated,
            count: candidate.conflict_path_count as u64,
        }),
    }
}

#[async_trait::async_trait]
impl Integration for DeliveryIntegration {
    async fn binding(&self, workspace: Uuid, project: Uuid) -> Result<Option<IntegrationBinding>> {
        if !self.own(workspace, project) {
            return Ok(None);
        }
        let record = match crate::project_bindings::current(&self.state, project).await {
            Ok(r) => r,
            Err(AppError::NotFound(_)) => return Ok(None),
            Err(_) => return Err(Error::Unknown),
        };
        let b = record.binding;
        let Some(publication) = b.publication else {
            return Ok(None);
        };
        if !b.enabled || (b.project_id, b.graph_workspace_id) != (project, workspace) {
            return Ok(None);
        }
        Ok(Some(IntegrationBinding {
            repository_id: b.repository_id,
            binding_generation: b.repository_binding_generation,
            publication,
            evidence: self.settings.evidence.clone(),
        }))
    }

    async fn paused(&self, project: Uuid) -> Result<bool> {
        crate::project_bindings::pause::current_pause(&self.state.store.pool, project)
            .await
            .map(|paused| paused.is_some())
            .map_err(|_| Error::Unknown)
    }

    async fn prepare(&self, call: &PrepareCall) -> Result<PrepareReply> {
        let request = CandidateRequest {
            context: context(call.operation, call.repository_id, call.binding_generation),
            base: call.base.clone(),
            source_receipts: call.sources.clone(),
            // Frozen with the intent: deterministic per operation.
            commit: CommitMetadata {
                name: self.settings.commit_name.clone(),
                email: self.settings.commit_email.clone(),
                message: format!("AQ candidate {}", call.operation),
            },
            pin_update: None,
        };
        let receipt = match self.delivery.create_candidate(request).await {
            Ok(r) => r,
            // Other errors leave the intent pending for the same operation.
            Err(error) => {
                return Ok(PrepareReply::Refused {
                    reason: delivery_refusal(error)?,
                });
            }
        };
        match receipt.outcome {
            Ok(candidate) => prepare_reply(candidate),
            Err(e) if e.retry == RetryAdvice::SafeSameOperation => Err(Error::Unknown),
            Err(e) => Ok(PrepareReply::Refused { reason: e.code }),
        }
    }

    async fn publish(&self, call: &PublishCall) -> Result<PublishReply> {
        let request = DeliverRequest {
            context: context(call.operation, call.repository_id, call.binding_generation),
            candidate_id: call.candidate_operation,
            expected_old: call.expected_old.clone(),
        };
        let outcome = match self
            .delivery
            .deliver(&call.publication, request, &NoGitHub)
            .await
        {
            Ok(o) => o,
            // Other errors are ambiguous: reconcile, never re-publish.
            Err(error) => {
                return Ok(PublishReply::Refused {
                    reason: delivery_refusal(error)?,
                });
            }
        };
        Ok(match outcome {
            DeliveryOutcome::Published { old, new, .. } => PublishReply::Published { old, new },
            DeliveryOutcome::ObservedPresent {
                observed_target, ..
            } => PublishReply::ObservedPresent {
                observed: observed_target,
            },
            DeliveryOutcome::Refused(r) => PublishReply::Refused {
                reason: serde_json::to_value(r.reason)?
                    .as_str()
                    .unwrap_or("publish_failed")
                    .into(),
            },
            DeliveryOutcome::Ambiguous { .. } => PublishReply::Ambiguous,
            DeliveryOutcome::DestinationBlocked => PublishReply::Refused {
                reason: "destination_blocked".into(),
            },
            DeliveryOutcome::RecoveryBlocked(_) => PublishReply::Refused {
                reason: "recovery_blocked".into(),
            },
            DeliveryOutcome::Failed { error, .. } => PublishReply::Refused { reason: error.code },
        })
    }

    async fn reconcile(&self, call: &ReconcileCall) -> Result<ReconcileReply> {
        // The target's generation is read from aq-git, never guessed. One
        // observation per reconcile operation (deterministic id).
        let show = self
            .delivery
            .operation_show(ObservationRequest {
                context: context(
                    Uuid::new_v5(&call.operation, b"aq.integration.operation-show"),
                    call.repository_id,
                    call.binding_generation,
                ),
                target_id: call.target_operation,
            })
            .await;
        let Ok(Ok(target)) = show.map(|r| r.outcome) else {
            return Ok(ReconcileReply::Unresolved);
        };
        let reconciled = self
            .delivery
            .reconcile(ReconcileRequest {
                context: context(call.operation, call.repository_id, call.binding_generation),
                target_operation_id: call.target_operation,
                expected_generation: target.generation,
            })
            .await;
        Ok(match reconciled.map(|r| r.outcome) {
            Ok(Ok(r)) => match r.resolution {
                Some(Resolution::AlreadyPresent {
                    observed_target, ..
                }) => ReconcileReply::Present {
                    observed: observed_target,
                },
                Some(Resolution::Resolved { disposition, .. }) => {
                    ReconcileReply::Resolved { disposition }
                }
                None => ReconcileReply::Unresolved,
            },
            _ => ReconcileReply::Unresolved,
        })
    }

    async fn review(
        &self,
        workspace: Uuid,
        project: Uuid,
        decision: Uuid,
    ) -> Result<Option<ReviewEvidence>> {
        if !self.own(workspace, project) {
            return Ok(None);
        }
        let view = match self.reviews.inspect(self.owner, decision).await {
            Ok(v) => v,
            Err(AppError::Forbidden(_) | AppError::NotFound(_)) => return Ok(None),
            Err(_) => return Err(Error::Unknown),
        };
        let finality = &view["receipt"]["finality"];
        let answered = finality["kind"] == "human_answer";
        let approved = answered && finality["choice"] == "approve";
        let issuer_authorized = answered
            && view["request"]["eligible_owners"]
                .as_array()
                .is_some_and(|o| o.contains(&finality["owner_user_id"]));
        // Review subjects are artifact refs ({id, version}); they only match a
        // candidate whose id and numeric revision they name.
        let subject = &view["request"]["subject"];
        let revision = subject["version"]
            .as_str()
            .and_then(|v| v.parse::<i64>().ok())
            .map_or(subject["version"].clone(), Value::from);
        Ok(Some(ReviewEvidence {
            subject: json!({"id": subject["id"], "revision": revision}),
            approved,
            issuer_authorized,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aq_worker_protocol::ObjectId;

    #[test]
    fn delivery_refusals_preserve_ambiguous_errors() {
        assert_eq!(
            delivery_refusal(DeliveryError::InvalidInput("invalid")).unwrap(),
            "invalid_request"
        );
        assert_eq!(
            delivery_refusal(DeliveryError::IdempotencyConflict).unwrap(),
            "idempotency_conflict"
        );
        for error in [
            DeliveryError::Transport,
            DeliveryError::Protocol,
            DeliveryError::Indeterminate,
            DeliveryError::DestinationBlocked,
            DeliveryError::Database(sqlx::Error::RowNotFound),
        ] {
            assert!(matches!(delivery_refusal(error), Err(Error::Unknown)));
        }
    }

    #[test]
    fn candidate_reply_preserves_missing_candidates_and_conflict_paths() {
        let oid: ObjectId =
            serde_json::from_value(json!({"algorithm": "sha1", "hex": "a".repeat(40)})).unwrap();
        let mut candidate = CandidateResult {
            candidate_id: Uuid::nil(),
            state: CandidateState::Ready,
            candidate: None,
            clean_prefix: oid.clone(),
            retention_handle: Uuid::nil(),
            conflict_step: Some(2),
            conflicting_paths: vec![],
            conflict_paths_truncated: true,
            conflict_path_count: 7,
            pin_update: None,
        };
        assert!(matches!(
            prepare_reply(candidate.clone()),
            Err(Error::Unknown)
        ));
        candidate.candidate = Some(oid.clone());
        assert_eq!(
            prepare_reply(candidate.clone()).unwrap(),
            PrepareReply::Prepared { candidate: oid }
        );
        candidate.state = CandidateState::Conflicted;
        candidate.conflicting_paths = ["src/file.rs".as_bytes(), &[255], b""]
            .into_iter()
            .map(|bytes| crate::delivery::ConflictPath {
                encoding: "hex".into(),
                value: hex::encode(bytes),
            })
            .collect();
        candidate.conflicting_paths[2].value = "invalid hex".into();
        assert_eq!(
            prepare_reply(candidate).unwrap(),
            PrepareReply::Conflict {
                step: Some(2),
                paths: vec!["src/file.rs".into(), "\u{fffd}".into(), "".into()],
                truncated: true,
                count: 7,
            }
        );
    }
}
