//! Install, activate and inspect artifacts and their owned bindings.
use super::*;
fn valid_binding(value: &str) -> bool {
    (1..=128).contains(&value.len()) && !value.contains('\0')
}
fn declares_event(
    artifact: &aq_playbook_host::model::Artifact,
    event: &aq_playbook_host::model::EventContract,
) -> bool {
    artifact
        .content
        .registry
        .events
        .get(&event.name)
        .is_some_and(|candidate| {
            #[cfg(feature = "scoped_playbooks")]
            {
                aq_playbook_host::project_scopes::event(candidate.clone())
                    == aq_playbook_host::project_scopes::event(event.clone())
            }
            #[cfg(not(feature = "scoped_playbooks"))]
            {
                candidate == event
            }
        })
}
impl Driver {
    #[cfg(not(feature = "scoped_playbooks"))]
    pub(crate) async fn publish_family(
        &self,
        artifacts: &[aq_playbook_host::model::Artifact],
        removed: &[String],
        grant: Uuid,
        revision: i64,
    ) -> Result<()> {
        let _guard = self.binding_gate.lock().await;
        let authority = self
            .service
            .active_authority(&self.runtime, grant, revision)
            .await?;
        let set = aq_playbook_host::BindingSet {
            artifacts: artifacts.to_vec(),
            removed: removed.to_vec(),
            authority,
            now_ms: self.service.current_time(),
        };
        self.owner
            .call(
                Request::PublishBindings { set: Box::new(set) },
                self.deadline,
            )
            .await
            .map_err(host_error)?;
        for artifact in artifacts {
            self.installed(artifact).await;
            self.service
                .binding_activated(&artifact.content.playbook.id, &artifact.digest)
                .await?;
        }
        for binding in removed {
            self.service.binding_deactivated(binding).await?;
        }
        Ok(())
    }

    pub async fn install(&self, artifact: aq_playbook_host::model::Artifact) -> Result<()> {
        let registered = artifact.clone();
        self.owner
            .call(
                Request::Install {
                    artifact: Box::new(artifact),
                },
                self.deadline,
            )
            .await
            .map_err(host_error)?;
        self.installed(&registered).await;
        Ok(())
    }
    /// What an install the engine committed means for the server: its
    /// definition view and the event consumers it declares.
    pub(super) async fn installed(&self, artifact: &aq_playbook_host::model::Artifact) {
        let event = crate::playbooks::review_domain::graph_operation_event();
        let consumer = declares_event(artifact, &event);
        let completed = crate::playbooks::review_domain::task_completed_event();
        let settlement_consumer = declares_event(artifact, &completed);
        let schedule_consumer = self.service.profile
            == crate::playbooks::review_domain::CatalogProfile::Monitoring6
            && self
                .service
                .registry()
                .events
                .get("aq.signal.reported")
                .is_some_and(|event| declares_event(artifact, event));
        // G11 X30/X32 read model only: a registry failure leaves the run's
        // definition view null and never refuses an owner-committed install.
        if self.service.register_definition(artifact).await.is_err() {
            tracing::warn!(
                "playbook definition registry write failed; definition view unavailable"
            );
        }
        if schedule_consumer {
            self.schedule_consumer
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        if consumer {
            self.graph_consumer
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        if settlement_consumer {
            self.settlement_consumer
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    pub async fn activate(
        &self,
        binding: String,
        artifact: String,
        grant: Uuid,
        revision: i64,
    ) -> Result<serde_json::Value> {
        self.switch(binding, artifact, Vec::new(), (grant, revision))
            .await
    }
    /// D9 binding rollback to an artifact the engine disposed of: install
    /// `artifacts` again and activate `artifact` in one owner step.
    pub(crate) async fn restore_activate(
        &self,
        binding: String,
        artifact: String,
        artifacts: Vec<aq_playbook_host::model::Artifact>,
        grant: (Uuid, i64),
    ) -> Result<serde_json::Value> {
        self.switch(binding, artifact, artifacts, grant).await
    }
    async fn switch(
        &self,
        binding: String,
        artifact: String,
        artifacts: Vec<aq_playbook_host::model::Artifact>,
        (grant, revision): (Uuid, i64),
    ) -> Result<serde_json::Value> {
        let _guard = self.binding_gate.lock().await;
        let authority = self
            .service
            .active_authority(&self.runtime, grant, revision)
            .await?;
        let now_ms = self.service.current_time();
        let request = if artifacts.is_empty() {
            Request::ActivateAt {
                binding: binding.clone(),
                artifact,
                authority,
                now_ms,
            }
        } else {
            Request::RestoreActivate {
                artifacts: artifacts.clone(),
                binding: binding.clone(),
                artifact,
                authority,
                now_ms: Some(now_ms),
            }
        };
        self.owner
            .call(request, self.deadline)
            .await
            .map_err(|error| match error {
                aq_playbook_host::Error::Invalid => Error::Invalid,
                other => host_error(other),
            })?;
        for installed in &artifacts {
            self.installed(installed).await;
        }
        let current = Request::Binding {
            binding: binding.clone(),
        };
        let active = (self.owner.call(current, self.deadline).await).map_err(|_| Error::Unknown)?;
        // The server's record of the engine's binding (every activation
        // path ends here), from the engine's own answer.
        if let Some(artifact) = active["artifact"].as_str() {
            self.service.binding_activated(&binding, artifact).await?;
        }
        Ok(active)
    }
    /// Recovery=false permits one exact retained first admission only under current
    /// grant. Recovery=true is lookup-only and cannot create a missing engine run.
    pub async fn inspect_binding(&self, binding: String) -> Result<serde_json::Value> {
        if !valid_binding(&binding) {
            return Err(Error::Invalid);
        }
        self.owner
            .call(Request::Binding { binding }, self.deadline)
            .await
            .map_err(|_| Error::Unknown)
    }
    pub async fn inspect_run(&self, run: String) -> Result<serde_json::Value> {
        if run.is_empty() || run.len() > 256 {
            return Err(Error::Invalid);
        }
        self.owner
            .call(
                Request::Inspect {
                    query: aq_playbook_host::runner::InspectionQuery {
                        kind: aq_playbook_host::runner::InspectionKind::Runs,
                        run: Some(run),
                        after: None,
                        limit: 1,
                    },
                },
                self.deadline,
            )
            .await
            .map_err(|_| Error::Unknown)
    }
    pub async fn cancel_run(&self, run: String) -> Result<()> {
        if run.is_empty() || run.len() > 512 {
            return Err(Error::Invalid);
        }
        let cancel = Request::Cancel {
            run: run.clone(),
            now_ms: self.service.current_time(),
        };
        match self.owner.call(cancel, self.deadline).await {
            Ok(_) => Ok(()),
            // A finished run has left the engine State (it is history), so the
            // engine no longer finds it. Cancelling it stays the no-op it is
            // for a terminal run.
            Err(aq_playbook_host::Error::Engine(_)) if self.finished(run).await? => Ok(()),
            Err(error) => Err(host_error(error)),
        }
    }
    async fn finished(&self, run: String) -> Result<bool> {
        let page = self.inspect_run(run.clone()).await?;
        let Some(status) = page["items"][0]["status"].as_str() else {
            // Rolled out of history too: finished if AQ admitted it.
            return self.service.admitted_run(&run).await;
        };
        Ok(matches!(status, "completed" | "failed" | "cancelled"))
    }
    /// Startup reconciliation preserves the current activation and its
    /// unfinished interval cursors when the configured binding is unchanged.
    pub async fn ensure_binding(
        &self,
        binding: String,
        artifact: String,
        grant: Uuid,
        scope: &crate::playbooks::domain::GrantScope,
        schedules: &[aq_playbook_host::model::schedules::BindingSchedule],
    ) -> Result<()> {
        let _guard = self.binding_gate.lock().await;
        let authority = self.service.grant_authority(grant, 1, scope)?;
        let may_activate = match self.service.active_authority(&self.runtime, grant, 1).await {
            Ok(current) if current == authority => true,
            Ok(_) => return Err(Error::Conflict),
            Err(Error::Forbidden) => false,
            Err(error) => return Err(error),
        };
        let interval_event = if schedules.is_empty() {
            None
        } else {
            Some(self.service.interval_event()?.ok_or(Error::Invalid)?)
        };
        let active = self
            .owner
            .call(
                Request::ConfigureBinding {
                    binding: binding.clone(),
                    artifact: artifact.clone(),
                    authority,
                    may_activate,
                    schedules: schedules.to_vec(),
                    interval_event,
                    now_ms: self.service.current_time(),
                },
                self.deadline,
            )
            .await
            .map_err(host_error)?;
        match active.as_bool() {
            Some(true) => self.service.binding_activated(&binding, &artifact).await,
            Some(false) => self.service.binding_deactivated(&binding).await,
            None => Err(Error::Unknown),
        }
    }

    pub async fn deactivate_binding(&self, binding: String, revision: u64) -> Result<()> {
        if !valid_binding(&binding) || revision == 0 {
            return Err(Error::Invalid);
        }
        let _guard = self.binding_gate.lock().await;
        let result = self
            .owner
            .call(
                Request::DeactivateBinding {
                    binding: binding.clone(),
                    revision,
                    now_ms: self.service.current_time(),
                },
                self.deadline,
            )
            .await
            .map_err(host_error)?;
        match result.as_bool() {
            Some(true) => self.service.binding_deactivated(&binding).await,
            Some(false) => Err(Error::Conflict),
            None => Err(Error::Unknown),
        }
    }

    #[cfg(not(feature = "scoped_playbooks"))]
    pub(crate) async fn active_artifacts(
        &self,
        bindings: &[String],
    ) -> Result<std::collections::BTreeMap<String, aq_playbook_host::model::Artifact>> {
        self.owner
            .active_artifacts(bindings, self.deadline)
            .await
            .map_err(host_error)
    }

    /// D9: the binding's active artifact digest; `None` if never activated.
    pub(crate) async fn binding_artifact(&self, binding: String) -> Result<Option<String>> {
        match self
            .owner
            .call(Request::Binding { binding }, self.deadline)
            .await
        {
            Ok(value) => {
                let a: aq_playbook_host::runner::Activation = serde_json::from_value(value)?;
                Ok(Some(a.artifact))
            }
            Err(aq_playbook_host::Error::Invalid) => Ok(None),
            Err(_) => Err(Error::Unknown),
        }
    }
    /// D9: the installed artifact with this digest; `None` when the engine
    /// does not have it (never installed, or disposed of).
    pub(crate) async fn installed_artifact(
        &self,
        digest: String,
    ) -> Result<Option<aq_playbook_host::model::Artifact>> {
        if !valid_binding(&digest) {
            return Err(Error::Invalid);
        }
        let value = self
            .owner
            .call(Request::InstalledArtifact { digest }, self.deadline)
            .await
            .map_err(host_error)?;
        Ok(serde_json::from_value(value)?)
    }
    /// The binding's full current activation; `None` if never activated.
    pub(crate) async fn binding_activation(
        &self,
        binding: String,
    ) -> Result<Option<aq_playbook_host::runner::Activation>> {
        if !valid_binding(&binding) {
            return Err(Error::Invalid);
        }
        match self
            .owner
            .call(Request::Binding { binding }, self.deadline)
            .await
        {
            Ok(value) => Ok(Some(serde_json::from_value(value)?)),
            Err(aq_playbook_host::Error::Invalid) => Ok(None),
            Err(_) => Err(Error::Unknown),
        }
    }
}
