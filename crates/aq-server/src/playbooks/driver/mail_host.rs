//! Dispatch and recover one engine intent through its owning bridge service.
use super::*;
use aq_playbook_domain::host_rejection::{DispatchPath, DispatchRefusal};
/// The host's answer to a command whose authority names no playbook grant.
fn grant_refused() -> DispatchResult {
    DispatchResult::Rejected {
        reason: "grant binding refused".into(),
    }
}
pub(super) struct MailHost {
    pub(super) service: Service,
    pub(super) runtime: RuntimeOwner,
    pub(super) handle: tokio::runtime::Handle,
    pub(super) mode: HostMode,
    #[cfg(feature = "test-support")]
    pub(super) lose_decision_reply: Arc<std::sync::atomic::AtomicBool>,
    #[cfg(feature = "test-support")]
    pub(super) lose_host_reply: Arc<Mutex<Option<String>>>,
}
impl DomainHost for MailHost {
    #[cfg(feature = "scoped_playbooks")]
    fn set_run_root(&mut self, root: &str) -> bool {
        let context = self.handle.block_on(async {
            let project = self.service.run_project(root).await?;
            self.service.inspection_namespace(Some(project)).await
        });
        match context {
            Ok(namespace) => {
                self.service.execution_root = Some(root.to_owned());
                self.service.execution_project = Some(namespace.project_id);
                self.service.execution_workspace = Some(namespace.workspace_id);
                true
            }
            Err(_) => {
                self.service.execution_root = None;
                self.service.execution_project = None;
                self.service.execution_workspace = None;
                false
            }
        }
    }
    fn plugin_lookup_failed(
        &self,
        intent: &Intent,
        failure: aq_playbook_host::PluginLookupFailure,
        at: i64,
    ) -> DispatchResult {
        use aq_playbook_host::PluginLookupFailure;
        let path = match failure {
            PluginLookupFailure::ArtifactPins => DispatchPath::PluginArtifactLookup,
            PluginLookupFailure::Run => DispatchPath::PluginRunLookup,
        };
        let result = failure.outcome();
        self.diagnose(intent, &result, path, at);
        result
    }
    fn transition_time(&self, _: i64) -> i64 {
        self.service.current_time()
    }
    fn dispatch_hold(&mut self, intent: &Intent, refusal: &Intent) -> DispatchResult {
        let cause = aq_playbook_domain::host_rejection::classify(refusal.reason.as_deref());
        self.dispatch_diagnosed(intent, Some(&cause.detail(&refusal.command.name)))
    }
    fn set_mode(&mut self, mode: HostMode) {
        self.mode = mode
    }
    #[cfg(feature = "scoped_playbooks")]
    fn retained_delivery_completion(
        &mut self,
        root: &str,
        intent: &Intent,
        completion: &aq_playbook_host::model::EventContract,
    ) -> Option<(String, serde_json::Value)> {
        let (id, revision) = grant_actor(&intent.authority).ok()?;
        let command = super::super::host_adapters::HostIntent::new(id, revision, intent);
        let answer = self
            .handle
            .block_on(self.service.retained_delivery_completion(
                &self.runtime,
                root,
                command,
                completion,
            ))
            .ok()?;
        Some((answer.outcome, answer.output))
    }
    fn reconcile_delivery(&mut self, intent: &Intent) -> Option<DispatchResult> {
        let command = intent.command.name.as_str();
        if command == "work.read" {
            return Some(match self.reconcile(intent) {
                DispatchResult::Rejected { reason }
                    if reason != aq_playbook_host::DELIVERY_ADMISSION_EXPIRED =>
                {
                    DispatchResult::Rejected {
                        reason: aq_playbook_host::DELIVERY_READ_REFUSED.into(),
                    }
                }
                answer => answer,
            });
        }
        if !matches!(command, "work.complete" | "work.return") {
            return Some(self.reconcile(intent));
        }
        let (id, revision) = grant_actor(&intent.authority).ok()?;
        let command = super::super::host_adapters::HostIntent::new(id, revision, intent);
        match (self.handle).block_on(self.service.work_decide(&self.runtime, command, true)) {
            Ok(answer) => Some(host_result(answer, intent)),
            Err(_) => Some(self.reconcile(intent)),
        }
    }
    fn dispatch_unavailable_plugin(&mut self, intent: &Intent) -> DispatchResult {
        let received_ms = self.service.current_time();
        let (result, path) = match grant_actor(&intent.authority) {
            Ok(grant) => (
                self.dispatch_adapter(intent, grant, false, received_ms, None),
                DispatchPath::UnavailablePlugin,
            ),
            Err(_) => (grant_refused(), DispatchPath::GrantBinding),
        };
        self.diagnose(intent, &result, path, received_ms);
        result
    }
}
impl Host for MailHost {
    fn authorize(&self, authority: &Authority, contract: &CommandContract) -> bool {
        if self.mode == HostMode::RetryPlugins && command_plugin(&contract.name).is_none() {
            return false;
        }
        let Ok((id, revision)) = grant_actor(authority) else {
            return false;
        };
        self.handle
            .block_on(self.service.authorize_contract(
                &self.runtime,
                ContractAuthorization {
                    grant: GrantRevision::new(id, revision),
                    contract,
                    authority,
                    live: self.mode == HostMode::Dispatch,
                },
            ))
            .is_ok()
    }
    /// The one place the engine hands this host a command: every answer
    /// that is not a completion or an admission gets one diagnostic line
    /// here, whichever branch gave it (task f2779dda).
    fn dispatch(&mut self, intent: &Intent) -> DispatchResult {
        self.dispatch_diagnosed(intent, None)
    }
    fn reconcile(&mut self, intent: &Intent) -> DispatchResult {
        if self.mode != HostMode::Reconcile {
            return DispatchResult::Unknown {
                reason: "explicit recovery mode required".into(),
            };
        }
        if intent.command.name == "operation.get" {
            return self.dispatch(intent);
        }
        let Ok((id, revision)) = grant_actor(&intent.authority) else {
            return DispatchResult::Unknown {
                reason: "grant binding refused".into(),
            };
        };
        if intent.command.name == "decision.request" {
            let retained = self.handle.block_on(
                self.service
                    .reconcile_decision(GrantRevision::new(id, revision), intent),
            );
            return retained_dispatch(
                retained,
                |result| decision_dispatch(Ok(result)),
                "no exact retained decision owner result",
            );
        }
        if self.host_command(intent) {
            let retained = self
                .handle
                .block_on(self.service.host_retained(id, revision, intent));
            return retained_dispatch(
                retained,
                |result| host_result(result, intent),
                "no retained host result; no new effect admitted",
            );
        }
        let retained = self
            .handle
            .block_on(self.service.reconcile(id, revision, intent));
        retained_dispatch(
            retained,
            message_result,
            "no verified retained owner result; no new write admitted",
        )
    }
    fn cancel(&mut self, intent: &Intent) -> CancellationResult {
        if self.mode != HostMode::Cancel {
            return CancellationResult::Unknown;
        }
        let Ok((id, revision)) = grant_actor(&intent.authority) else {
            return CancellationResult::Refused;
        };
        if self.service.profile.is_host2() && intent.command.name == "check.request" {
            // Catalog 2.0.0 check.request is cancellable: confirmed only by an
            // executor-reported cancelled stop, never by the request alone.
            return self
                .handle
                .block_on(
                    self.service
                        .check_cancel(&self.runtime, id, revision, intent),
                )
                .unwrap_or(CancellationResult::Unknown);
        }
        if self.host_command(intent) {
            // Other host effects are cancelled through operation.cancel, never
            // by the runner withdrawing an admitted effect.
            return CancellationResult::Refused;
        }
        if intent.command.name == "decision.request" {
            return self
                .handle
                .block_on(self.service.cancel_decision(
                    &self.runtime,
                    GrantRevision::new(id, revision),
                    intent,
                ))
                .unwrap_or(CancellationResult::Unknown);
        }
        self.handle
            .block_on(self.service.cancel(&self.runtime, id, revision, intent))
            .unwrap_or(CancellationResult::Unknown)
    }
}
impl MailHost {
    fn dispatch_diagnosed(&mut self, intent: &Intent, detail: Option<&str>) -> DispatchResult {
        // The engine stamps dispatch and answer with the one time the host read here.
        let received_ms = self.service.current_time();
        let (result, path) = self.answer(intent, received_ms, detail);
        self.diagnose(intent, &result, path, received_ms);
        result
    }
    /// Which branch answers `intent`, and its answer. A refused grant
    /// binding answers before any branch is called, with the answer each
    /// branch gave for it before.
    fn answer(
        &mut self,
        intent: &Intent,
        received_ms: i64,
        detail: Option<&str>,
    ) -> (DispatchResult, DispatchPath) {
        let Ok((id, revision)) = grant_actor(&intent.authority) else {
            return (grant_refused(), DispatchPath::GrantBinding);
        };
        if self.host_command(intent) {
            let result = self.dispatch_adapter(intent, (id, revision), true, received_ms, detail);
            return (result, DispatchPath::HostAdapter);
        }
        if intent.command.name == "decision.request" {
            let result = self.handle.block_on(self.service.request_decision(
                &self.runtime,
                GrantRevision::new(id, revision),
                intent,
            ));
            #[cfg(feature = "test-support")]
            if result.is_ok()
                && self
                    .lose_decision_reply
                    .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                let lost = DispatchResult::Unknown {
                    reason: "synthetic lost host reply after owner commit".into(),
                };
                return (lost, DispatchPath::DecisionOwner);
            }
            return (decision_dispatch(result), DispatchPath::DecisionOwner);
        }
        if intent.command.name == "operation.get" {
            let found = self.handle.block_on(self.service.operation_get(
                &self.runtime,
                GrantRevision::new(id, revision),
                intent,
            ));
            return (decision_dispatch(found), DispatchPath::OperationLookup);
        }
        let sent =
            self.handle.block_on(
                self.service
                    .send_message(&self.runtime, id, revision, intent),
            );
        (message_dispatch(sent), DispatchPath::Mailbox)
    }
    fn dispatch_adapter(
        &mut self,
        intent: &Intent,
        (id, revision): (Uuid, i64),
        plugin_available: bool,
        received_ms: i64,
        detail: Option<&str>,
    ) -> DispatchResult {
        let mut result = self.handle.block_on(async {
            if plugin_available {
                self.service
                    .dispatch_with_detail(&self.runtime, id, revision, intent, detail)
                    .await
            } else {
                self.service
                    .plugin_dispatch(
                        &self.runtime,
                        crate::playbooks::host_adapters::HostIntent::new(id, revision, intent),
                        false,
                    )
                    .await
            }
        });
        if let Err(error) = &result
            && *error != Error::Unknown
            && intent.command.name == "work.read"
            && self.service.profile.is_delivery()
        {
            let command = super::super::host_adapters::HostIntent::new(id, revision, intent);
            let receipt =
                self.service
                    .retain_read_refusal(&self.runtime, command, received_ms, error);
            match self.handle.block_on(receipt) {
                Ok(retained) => result = Ok(retained),
                Err(storage) => {
                    tracing::warn!(run = %intent.run, intent = %intent.id, %storage,
                        "could not retain the work.read refusal");
                    // If storage could not retain a transient refusal, let
                    // the engine keep its cause for delivery recovery.
                    if matches!(error, Error::Overloaded | Error::DeadlineExpired) {
                        return DispatchResult::Unknown {
                            reason: error.to_string(),
                        };
                    }
                }
            }
        }
        // D11 GATE-05 fixture: the AQ effect and its final row committed,
        // then the reply is lost before the runner records it.
        #[cfg(feature = "test-support")]
        if result.is_ok() && self.take_host_reply_fault(intent) {
            return DispatchResult::Unknown {
                reason: "synthetic lost host reply after owner commit".into(),
            };
        }
        match result {
            Ok(result) => host_result(result, intent),
            // Not a rejection yet, but recovery closes it if its deadline
            // passes unsettled (task c7a1e3f0).
            Err(Error::Unknown) => DispatchResult::Unknown {
                reason: aq_playbook_domain::host_rejection::HOST_OUTCOME_UNKNOWN.into(),
            },
            // A busy database or a passed deadline decides nothing about the
            // result: recovery resumes the settlement, gives the recorded
            // decision, or closes the command with this cause.
            Err(error @ (Error::Overloaded | Error::DeadlineExpired | Error::DeadlineElapsed))
                if self.service.profile.is_delivery()
                    && matches!(
                        intent.command.name.as_str(),
                        "work.complete" | "work.return"
                    ) =>
            {
                DispatchResult::Unknown {
                    reason: error.to_string(),
                }
            }
            Err(error) => DispatchResult::Rejected {
                reason: error.to_string(),
            },
        }
    }
    /// The engine's receipt of a refusal (`operation_rejected` or
    /// `operation_unknown`) carries no reason, public inspection redacts the
    /// host's, and a refusal before the effect row exists leaves no row. So
    /// the answer is logged here once, classified, with the command's run
    /// and intent, the branch that answered and both clocks: the deadline
    /// the engine set and the host's time when it took and answered the
    /// command. No input, output, reason text or session data.
    fn diagnose(&self, intent: &Intent, result: &DispatchResult, path: DispatchPath, at: i64) {
        let answered_ms = self.service.current_time();
        if let Some(refusal) = DispatchRefusal::of(intent, result, path, (at, answered_ms)) {
            refusal.emit();
        }
    }
    #[cfg(feature = "test-support")]
    fn take_host_reply_fault(&self, intent: &Intent) -> bool {
        let Ok(mut armed) = self.lose_host_reply.lock() else {
            return false;
        };
        if armed.as_deref() != Some(intent.command.name.as_str()) {
            return false;
        }
        *armed = None;
        true
    }
    /// Legacy review and mailbox profiles own their base adapters separately.
    fn host_command(&self, intent: &Intent) -> bool {
        let name = &intent.command.name;
        command_plugin(name).is_some()
            || (self.service.profile.is_host()
                && aq_playbook_host::served_command(self.service.registry(), name).is_some())
    }
}
