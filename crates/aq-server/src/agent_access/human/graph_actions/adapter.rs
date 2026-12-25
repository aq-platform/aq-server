use super::*;
impl<P: GraphPayload> GraphAction<P> {
    fn verify_machine_subject(request: &ActionRequest, payload: &P) -> ApiResult<()> {
        if request.operation_id != payload.operation_id() || version(payload.expected()).is_none() {
            return Err(ApiError::invalid());
        }
        let subject = existing::subject(request, P::ENTITY, P::ENTITY, payload.expected());
        if P::ENTITY == "project" {
            if subject? != payload.project_id() {
                return Err(ApiError::invalid());
            }
        } else if subject.is_err() {
            return Err(ApiError::invalid());
        }
        Ok(())
    }
    fn task_scope_error(error: ApiError) -> ApiError {
        if P::KIND == "task.dependency.add"
            && matches!(
                error.status(),
                StatusCode::NOT_FOUND | StatusCode::FORBIDDEN
            )
        {
            ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "blocker_not_in_project",
                "This action adds a local dependency. For a blocker in another project, use task.dependency.cross_project.add.",
            )
        } else {
            error
        }
    }
    async fn verify_task_scope(&self, state: &AppState, user: &User, payload: &P) -> ApiResult<()> {
        let needs_fences =
            self.machine() || matches!(P::KIND, "task.graph.create" | "task.dependency.add");
        if !needs_fences || !self.guards.is_empty() {
            return Ok(());
        }
        let record = self
            .project(state, user, payload.project_id())
            .await
            .map_err(ApiError::from)?;
        let rt = runtime(state).map_err(ApiError::from)?;
        for id in payload.tasks() {
            let node = current(rt, record.binding.graph_workspace_id, id, "task")
                .await
                .map_err(|error| Self::task_scope_error(ApiError::from(error)))?;
            let project = node["metadata"].get("aq:project_id");
            // Legacy owner-created tasks can lack project metadata; machine
            // references and graph creation still require an explicit project.
            if (P::KIND != "task.dependency.add" || self.machine() || project.is_some())
                && project != Some(&json!(payload.project_id()))
            {
                return Err(Self::task_scope_error(ApiError::for_status(
                    StatusCode::FORBIDDEN,
                )));
            }
        }
        Ok(())
    }
}
#[async_trait]
impl<P: GraphPayload> ActionKind for GraphAction<P> {
    type Payload = P;
    const KIND: &'static str = P::KIND;
    const GRANT: &'static str = P::GRANT;
    const TARGET: aq_command_registry::TargetRule = P::TARGET;
    async fn authorize(
        &self,
        state: &AppState,
        user: &User,
        request: &ActionRequest,
        payload: &P,
    ) -> ApiResult<Scope> {
        let has_reason = request
            .reason
            .as_deref()
            .is_some_and(|r| !r.trim().is_empty());
        let reason_ok =
            !(P::reason_required() || payload.reopen_unretained().is_some()) || has_reason;
        if !payload.valid() || !reason_ok {
            return Err(ApiError::invalid());
        }
        if self.machine() {
            Self::verify_machine_subject(request, payload)?;
        } else {
            OwnerRead {
                state,
                runtime: &self.runtime,
                user,
            }
            .admit(
                request,
                Claim {
                    operation: payload.operation_id(),
                    project: payload.project_id(),
                    entity: P::ENTITY,
                    expected: payload.expected(),
                    // Dependency references use the shared scope check below so
                    // owner and machine callers receive the same specific refusal.
                    tasks: &if P::KIND == "task.dependency.add" {
                        vec![]
                    } else {
                        payload.tasks()
                    },
                },
            )
            .await?;
        }
        crate::role_settings::named_api(state, &payload.roles()).await?;
        if let Some(RouteChange::Set(route)) = payload.route_change()
            && !crate::routing::class_assigned(state, route.class)
                .await
                .map_err(ApiError::from)?
        {
            return Err(ApiError::invalid());
        }
        self.verify_task_scope(state, user, payload).await?;
        // Task aaa2b304: name the delivery hold and retained result that keep
        // the successor's needs unwritable, before a refusal without detail.
        #[cfg(feature = "project_environments")]
        if P::KIND == needs::ACTION
            && !actions::journal::admitted(&state.store.pool, payload.operation_id()).await?
        {
            let task = request
                .subject
                .id
                .parse()
                .map_err(|_| ApiError::invalid())?;
            let key = (payload.project_id(), task, user.id);
            if let Some(refusal) = needs::retained_delivery(state, key, !self.machine())
                .await
                .map_err(ApiError::from)?
            {
                return Err(refusal);
            }
        }
        Ok(Scope::Project {
            project_id: payload.project_id(),
        })
    }
    async fn authorize_lookup(
        &self,
        state: &AppState,
        user: &User,
        scope: &Scope,
        operation: Option<&actions::Operation>,
    ) -> ApiResult<()> {
        if !self.machine() {
            return OwnerRead {
                state,
                runtime: &self.runtime,
                user,
            }
            .lookup(scope, operation, P::ENTITY)
            .await;
        }
        let Scope::Project { project_id } = scope else {
            return Err(ApiError::invalid());
        };
        self.project(state, user, *project_id)
            .await
            .map_err(ApiError::from)?;
        admission::verify_scope(operation, P::ENTITY, *project_id)
    }
    async fn reconcile(
        &self,
        state: &AppState,
        user: &User,
        operation: &actions::Operation,
    ) -> ApiResult<Option<Outcome>> {
        let Some(intent) = journal::load(state, user, operation.operation_id, P::KIND)
            .await
            .map_err(ApiError::from)?
        else {
            // Pre-journal operations have no exact body to replay safely.
            return Ok(None);
        };
        let record = self
            .project(state, user, intent.project)
            .await
            .map_err(ApiError::from)?;
        let rt = runtime(state).map_err(ApiError::from)?;
        if !intent.matches(&operation.scope, &record, rt) {
            return Ok(Some(Outcome::unknown()));
        }
        if intent.cross_dependency {
            return cross_project::reconcile(state, user, &record, rt, intent)
                .await
                .map(Some)
                .map_err(ApiError::from);
        }
        // Graph scopes receipts by actor/workspace/operation/key and checks the
        // payload hash before executing. Replay the retained bytes, including
        // the original reason and metadata; never rebuild from current state.
        let posted = tokio::time::timeout(
            Duration::from_millis(1500),
            crate::agent_access::settlement_post(rt, intent.workspace, intent.body),
        )
        .await;
        let outcome = match posted {
            Ok(Ok((status, raw))) if status.is_success() => {
                if P::ACTIVATE_SUBTREE {
                    subtree::confirmed(&raw, &intent.operations)
                } else {
                    confirmed(&raw, intent.operations.len(), intent.guards)
                }
            }
            // A new authorization/conflict/transport failure cannot disprove
            // an earlier commit. Only its original receipt settles the effect.
            _ => Outcome::unknown(),
        };
        if outcome.disposition == Disposition::Confirmed
            && let Some(finding) = intent.finding
        {
            super::super::super::dependency_findings::resolved(
                &state.store.pool,
                finding,
                operation.operation_id,
            )
            .await
            .map_err(ApiError::from)?;
        }
        let outcome = if P::CREATES_WORKSPACE {
            journal::settle_workspace(state, intent.project, operation.operation_id, outcome)
                .await
                .map_err(ApiError::from)?
        } else {
            outcome
        };
        Ok(Some(outcome))
    }
    async fn execute(
        &self,
        state: &AppState,
        user: &User,
        request: &ActionRequest,
        payload: P,
    ) -> Outcome {
        let dispatch = dispatch::Dispatch {
            action: self,
            state,
            user,
            request,
            payload: &payload,
        };
        match dispatch.run().await {
            Ok(outcome) => outcome,
            Err(error) => existing::failure(error),
        }
    }
}
