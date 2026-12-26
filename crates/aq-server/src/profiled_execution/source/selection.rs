use super::*;
pub(super) struct Selected {
    selection: SourceSelection,
    observed: u64,
    retention_handle: Uuid,
    evidence: BTreeMap<&'static str, Value>,
    recovery: Option<super::recovery::Recovery>,
}
impl Selected {
    pub(super) fn new(policy: &ProjectPolicyRecord, fixed: Option<Fixed>, observed: u64) -> Self {
        let mut evidence = BTreeMap::new();
        let selection = fixed.as_ref().map_or_else(
            || policy.source.clone(),
            |fixed| {
                fixed
                    .selection
                    .clone()
                    .unwrap_or_else(|| SourceSelection::Immutable {
                        object: ObjectId {
                            format: ObjectFormat::Sha1,
                            hex: fixed.hex.clone(),
                        },
                    })
            },
        );
        // The export transfer (or handoff candidate) is the retained byte owner.
        // The checkpoint handle originally used may have since been released.
        let retention_handle = fixed
            .as_ref()
            .map_or(policy.retention_handle, |f| f.retention_handle);
        if let Some((key, value)) = fixed.as_ref().and_then(|f| f.evidence.clone()) {
            evidence.insert(key, value);
        }
        Self {
            selection,
            observed,
            retention_handle,
            evidence,
            recovery: fixed.and_then(|f| f.recovery),
        }
    }
    pub(super) async fn resolve(
        &mut self,
        reader: Observer<'_>,
        enrolled: bool,
        offer: Option<&TaskContext>,
    ) -> Result<ObjectId, AppError> {
        if let Some(synced) = self.synced()? {
            return self.apply_sync(reader, &synced);
        }
        let reference = match &self.selection {
            SourceSelection::Immutable { object } => return Ok(object.clone()),
            SourceSelection::NamedRef { reference } => reference.as_str().to_owned(),
        };
        // Spec 0016 §4: a named ref follows the head central aq-git last synced
        // from the remote and retained, synced now when older than Settings allow.
        let local = reader
            .project
            .project
            .binding
            .publication
            .as_ref()
            .is_some_and(|p| {
                p.mode == aq_delivery::PublicationMode::FastForward && p.target == reference
            });
        if enrolled || local {
            let synced = sync_current(reader, &reference, offer, local && !enrolled).await?;
            return self.apply_sync(reader, &synced);
        }
        // D1: use the published source head and candidate handle if AQ published
        // this named ref. Without one, obtain a fresh repository observation.
        if !enrolled {
            let repository = reader.repository();
            reader.waiting_for("published source head");
            let head = crate::profiled_execution::settlement::publication::current_head(
                &reader.state.store.pool,
                reader.project.project.binding.project_id,
                repository.id,
                repository.generation,
                &reference,
            )
            .await
            .map_err(|error| match error {
                AppError::Conflict(_) => Failure(SourceFailure::InvalidObservation),
                other => other,
            })?;
            if let Some(head) = head {
                self.retention_handle = head.retention_handle;
                self.evidence.insert(
                    "publication_head",
                    serde_json::to_value(&head).map_err(|_| AppError::Internal)?,
                );
                return Ok(sha1(head.oid));
            }
        }
        self.observe_ref(reader, &reference).await
    }
    async fn observe_ref(
        &mut self,
        reader: Observer<'_>,
        reference: &str,
    ) -> Result<ObjectId, AppError> {
        let repository = reader.repository();
        reader.waiting_for("repo.observation");
        let response = read(
            reader.state,
            repository,
            "repo.observation",
            json!({"refs":[reference],"max_age_ms":30000}),
        )
        .await?;
        let received = reader.now()?;
        if received < self.observed {
            return Err(Failure(SourceFailure::ObservationExpired));
        }
        let object = resolve_ref(&response, reference, repository.generation, received)?;
        self.observed = self.observed.min(
            response["started_at_ms"]
                .as_u64()
                .ok_or(Failure(SourceFailure::InvalidObservation))?,
        );
        self.evidence.insert("reference_observation", response);
        Ok(object)
    }
    pub(super) async fn inspect(
        &mut self,
        reader: Observer<'_>,
        object: &ObjectId,
    ) -> Result<(), AppError> {
        if let Some(recovery) = self.recovery {
            let inspected =
                super::recovery::inspect(reader, recovery, self.retention_handle, &object.hex)
                    .await?;
            self.retention_handle = inspected.handle;
            self.evidence.insert("commit_inspection", inspected.commit);
            self.evidence
                .insert("retention_inspection", inspected.retention);
            if let Some(recovered) = inspected.recovered {
                self.evidence.insert("retention_recovery", recovered);
            }
            return Ok(());
        }
        let repository = reader.repository();
        reader.waiting_for("inspect");
        let inspected = read(
            reader.state,
            repository,
            "inspect",
            json!({"oid":{"algorithm":"sha1","hex":object.hex}}),
        )
        .await?;
        if !aq_delivery::source_checks::commit_matches(&inspected, &object.hex) {
            return Err(Failure(SourceFailure::CommitMismatch));
        }
        self.evidence.insert("commit_inspection", inspected);
        reader.waiting_for("retention.inspect");
        let retained = read(
            reader.state,
            repository,
            "retention.inspect",
            json!({"handle_id":self.retention_handle,"limit":1}),
        )
        .await?;
        if !aq_delivery::source_checks::retention_holds(
            &retained,
            self.retention_handle,
            repository,
            &object.hex,
        ) {
            return Err(Failure(SourceFailure::RetainedObjectMismatch));
        }
        self.evidence.insert("retention_inspection", retained);
        Ok(())
    }
    pub(super) fn synced(&self) -> Result<Option<MainSync>, AppError> {
        self.evidence
            .get("main_sync")
            .map(|sync| serde_json::from_value(sync.clone()))
            .transpose()
            .map_err(|_| Failure(SourceFailure::InvalidObservation))
    }

    pub(super) fn observation(
        self,
        reader: Observer<'_>,
        object: ObjectId,
    ) -> Result<Observation, AppError> {
        let Self {
            observed,
            selection,
            retention_handle,
            evidence,
            recovery: _,
        } = self;
        let Observer {
            state: _,
            project,
            policy,
            ..
        } = reader;
        let binding = &project.project.binding;
        let now = reader.now()?;
        let expires = observed
            .checked_add(30000)
            .ok_or(Failure(SourceFailure::InvalidObservation))?;
        if !(observed..expires).contains(&now) {
            return Err(Failure(SourceFailure::ObservationExpired));
        }
        let admission = SourceAdmission {
            schema_version: 1,
            project_id: binding.project_id,
            project_revision: project.project.revision,
            repository_id: binding.repository_id,
            repository_binding_generation: binding.repository_binding_generation,
            policy: policy
                .artifact()
                .map_err(|_| Failure(SourceFailure::PolicyChanged))?,
            selection,
            resolved_object: object,
            observed_at_ms: observed,
            expires_at_ms: expires,
        };
        admission
            .validate()
            .map_err(|_| Failure(SourceFailure::InvalidObservation))?;
        let mut body = json!({"schema_version":1,"admission":admission,"retention_handle":retention_handle,"evidence":evidence});
        body.sort_all_objects();
        let bytes = serde_json::to_vec(&body).map_err(|_| AppError::Internal)?;
        if bytes.len() > 1_048_576 {
            return Err(Failure(SourceFailure::InvalidObservation));
        }
        let artifact =
            aq_delivery::source_checks::observation::artifact(&bytes).ok_or(AppError::Internal)?;
        Ok(Observation {
            admission,
            retention_handle,
            artifact,
            bytes,
        })
    }
    fn apply_sync(
        &mut self,
        reader: Observer<'_>,
        synced: &MainSync,
    ) -> Result<ObjectId, AppError> {
        self.observed = reader.now()?;
        if synced.repository_id != reader.repository().id
            || synced.binding_generation != reader.repository().generation
            || synced.project_id != reader.project.project.binding.project_id
            || !synced.validate()
            || synced.synced_at_ms > self.observed
        {
            return Err(Failure(SourceFailure::InvalidObservation));
        }
        self.retention_handle = synced.retention_handle;
        self.evidence.remove("reference_observation");
        self.evidence.remove("publication_head");
        self.evidence.insert(
            "main_sync",
            serde_json::to_value(synced).map_err(|_| AppError::Internal)?,
        );
        Ok(sha1(synced.head.clone()))
    }
    pub(super) async fn verify_ancestry(
        &mut self,
        reader: Observer<'_>,
        offer: Option<&TaskContext>,
        object: ObjectId,
    ) -> Result<ObjectId, AppError> {
        let Some(offer) = offer.filter(|_| !self.evidence.contains_key("main_sync")) else {
            return Ok(object);
        };
        let state = reader.state;
        let binding = &reader.project.project.binding;
        use aq_delivery::main_sync::Scope;
        let task = offer.revision.task_id;
        let project_id = binding.project_id;
        let repository = aq_delivery::commands::GitTarget {
            repository_id: binding.repository_id,
            binding_generation: binding.repository_binding_generation,
        };
        let moving = match &self.selection {
            SourceSelection::NamedRef { reference }
                if reference.as_str().starts_with("refs/heads/") =>
            {
                Some(Scope::new(
                    project_id,
                    repository.repository_id,
                    repository.binding_generation,
                    reference.as_str(),
                ))
            }
            _ => None,
        };
        let follower = reader.follower()?;
        reader.waiting_for("prerequisite ancestry");
        let verified = async {
            let check_landing =
                !cfg!(feature = "research_loops") || !self.evidence.contains_key("research_base");
            offer_ancestry(state, repository, offer, check_landing)
                .await?
                .verify_or_refresh(&follower, &object.hex, moving.as_ref())
                .await
        }
        .await;
        match verified {
            Ok(None) => Ok(object),
            Ok(Some(synced)) => self.apply_sync(reader, &synced),
            Err(wait) => Err(ancestry_wait(state, project_id, task, wait).await),
        }
    }
}

#[cfg(feature = "research_loops")]
pub(super) async fn research_base(
    reader: Observer<'_>,
    task: Uuid,
) -> Result<Option<Fixed>, AppError> {
    use aq_delivery::commands::{GitTarget, SocketGit};
    use aq_research::base;
    let binding = &reader.project.project.binding;
    let pool = &reader.state.store.pool;
    let repo = GitTarget {
        repository_id: binding.repository_id,
        binding_generation: binding.repository_binding_generation,
    };
    let Some(base) = base::load(pool, binding.project_id, &repo, task)
        .await
        .map_err(crate::error::db)?
    else {
        return Ok(None);
    };
    reader.admit().await?;
    let hex = base.head.ok_or_else(refused)?;
    let runtime = reader.state.source_retention.as_ref().ok_or_else(refused)?;
    let git = SocketGit::new(&runtime.config.git_socket).waiting(std::time::Duration::from_millis(
        runtime.config.git_deadline_ms,
    ));
    let retention_handle = base::retain(&git, &repo, &hex).await.map_err(|error| {
        tracing::warn!(%task, code = %error.code, "research base could not be retained");
        refused()
    })?;
    Ok(Some(Fixed {
        selection: None,
        hex,
        retention_handle,
        evidence: Some(("research_base", json!(base.origin))),
        recovery: None,
    }))
}

/// The merges an offer's base must contain: those of the task's completed
/// blockers. A Context that omitted relationships cannot list every blocker,
/// so Graph's relationship pages list them, checked against its aggregate.
pub(super) async fn offer_ancestry(
    state: &AppState,
    repository: aq_delivery::commands::GitTarget,
    offer: &TaskContext,
    check_landing: bool,
) -> std::result::Result<aq_delivery::main_sync::OfferAncestry, DeliveryAncestryWait> {
    use aq_delivery::main_sync::OfferAncestry;
    let (pool, task) = (&state.store.pool, offer.revision.task_id);
    if !offer.truncated {
        return OfferAncestry::load_with_landing_check(
            pool,
            repository,
            task,
            &offer.context,
            check_landing,
        )
        .await;
    }
    let graph = state.agent_access.as_deref();
    let listed = match graph {
        Some(graph) => {
            graph
                .scheduling_completed_blockers(&offer.revision, state.clock.as_ref())
                .await
        }
        None => return Err(DeliveryAncestryWait::GraphContextIncomplete),
    };
    let blockers = listed.map_err(|error| {
        tracing::warn!(%task, ?error, "listing the task's blockers from Graph failed");
        DeliveryAncestryWait::GraphContextIncomplete
    })?;
    OfferAncestry::of_completed_with_landing_check(pool, repository, task, blockers, check_landing)
        .await
}
fn sha1(hex: String) -> ObjectId {
    ObjectId {
        format: ObjectFormat::Sha1,
        hex,
    }
}
async fn sync_current(
    reader: Observer<'_>,
    reference: &str,
    offer: Option<&TaskContext>,
    refresh: bool,
) -> Result<aq_delivery::main_sync::MainSync, AppError> {
    let state = reader.state;
    let binding = &reader.project.project.binding;
    let scope = aq_delivery::main_sync::Scope::new(
        binding.project_id,
        binding.repository_id,
        binding.repository_binding_generation,
        reference,
    );
    let pool = &state.store.pool;
    let follower = reader.follower()?;
    // A supervisor's repo.sync can advance central Git without changing the
    // follower's cache. Local worker admission must retain the remote now.
    let refreshed = if refresh {
        reader.waiting_for("delivery limits");
        let limits = aq_delivery::main_sync::limits(pool)
            .await
            .map_err(git_error)?;
        Some(follower.refresh(&scope, &limits).await.map_err(git_error)?)
    } else {
        None
    };
    if let Some(offer) = offer {
        reader.waiting_for("retained main and prerequisite ancestry");
        let task = offer.revision.task_id;
        let required = offer_ancestry(state, (&scope).into(), offer, true).await;
        let synced = match required {
            Ok(required) => follower.dependent_on(&scope, &required).await,
            Err(wait) => Err(wait),
        };
        match synced {
            Ok(synced) => Ok(synced),
            Err(wait) => Err(ancestry_wait(state, binding.project_id, task, wait).await),
        }
    } else {
        match refreshed {
            Some(synced) => Ok(synced),
            None => {
                reader.waiting_for("retained main");
                follower.current(&scope).await.map_err(git_error)
            }
        }
    }
}
