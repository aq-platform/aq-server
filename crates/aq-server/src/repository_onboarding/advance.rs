use super::*;

struct Run<'a> {
    state: &'a AppState,
    config: &'a OnboardingConfig,
    request: &'a OnboardRequest,
    actor: Uuid,
}

pub(super) async fn advance(
    state: &AppState,
    actor: Uuid,
    request: &OnboardRequest,
    row: &mut Row,
) -> Result<()> {
    let config = state.config.onboarding.as_ref().ok_or(AppError::Internal)?;
    let run = Run {
        state,
        config,
        request,
        actor,
    };
    loop {
        let transition = match row.step.as_str() {
            "started" => run.register(row).await?,
            "registered" => run.sync(row).await,
            "synced" => run.tree(row).await,
            "checked" => run.bind(row).await?,
            _ => return Ok(()),
        };
        let next = transition.apply(row);
        save(state, request.operation_id, &row.step, &row.state).await?;
        if next.is_break() {
            return Ok(());
        }
    }
}
impl Run<'_> {
    async fn git(&self, operation: &str, generation: u64, params: Value) -> Git {
        wire::aq_git(
            git_socket(self.state),
            aq_delivery::OperationContext {
                operation_id: step_operation(self.request.operation_id, operation),
                repository_id: self.request.repository_id,
                binding_generation: generation,
            },
            operation,
            params,
        )
        .await
    }

    fn registration(&self) -> wire::Registration<'_> {
        registration(self.state, self.config, self.request)
    }

    /// `project.create`: bring the GitHub repository into being first. Its
    /// receipt is saved, so a retry that finds it goes straight to register.
    async fn create_repository(&self, row: &mut Row) -> Result<Option<Transition>> {
        let Ok(plan) = serde_json::from_value::<wire::CreatePlan>(row.state["create"].clone())
        else {
            return Ok(None);
        };
        if !row.state["repository_creation"].is_null() {
            return Ok(None);
        }
        if plan.credential_profile == wire::app::PROFILE {
            let host = self
                .state
                .config
                .host_control
                .as_ref()
                .ok_or(AppError::Internal)?;
            let repo = &self.request.github;
            let id = match aq_host_control::repositories::create_private(
                &host.spool_dir,
                self.request.operation_id,
                &repo.owner,
                &repo.name,
            )
            .await
            {
                Ok(Some(id)) => id,
                Ok(None) => {
                    return Ok(Some(Transition::Refused(json!({
                        "code":"private_repository_creation_failed",
                        "reason":"host_create_failed",
                        "source":"host",
                        "message":"Check host access and the repository name before starting a new operation. Use onboarding for an existing repository."
                    }))));
                }
                Err(_) => {
                    return Ok(Some(Transition::retry(
                        "private_repository_creation_pending",
                        "Check the host repository creation service, then retry this operation.",
                    )));
                }
            };
            row.state["github_repository_id"] = json!(id);
        }
        match self.registration().ensure(&plan, row).await {
            Ok(receipt) => {
                row.state["repository_creation"] = receipt;
                save(self.state, self.request.operation_id, "started", &row.state).await?;
                Ok(None)
            }
            Err(stop) => Ok(Some(stop)),
        }
    }

    async fn register(&self, row: &mut Row) -> Result<Transition> {
        if let Some(stop) = self.create_repository(row).await? {
            return Ok(stop);
        }
        if row.state["default_branch"].is_null() {
            let branch = match self.registration().branch(row).await {
                Ok(branch) => branch,
                Err(stop) => return Ok(stop),
            };
            binding(self.request, 1, &branch)?;
            row.state["default_branch"] = json!(branch);
            save(self.state, self.request.operation_id, "started", &row.state).await?;
        }
        if let Err(stop) = self.registration().provision(row).await {
            return Ok(stop);
        }
        let branch = row.state["default_branch"]
            .as_str()
            .ok_or(AppError::Internal)?;
        let target = format!("refs/heads/{branch}");
        let mut params = json!({"identity":format!("github.com/{}/{}", self.request.github.owner, self.request.github.name),
                    "mode":"central","remote_url":row.state["remote_url"],"allowed_refs":[target],"allowed_targets":[target]});
        if let Some(name) = &self.request.credential_profile {
            params["credential_profile"] = json!(name);
        }
        // Spec 0016 §5.2: each task's branch `refs/heads/aq/<task-id>`.
        {
            params["allowed_target_prefixes"] = json!(["refs/heads/aq/"]);
        }
        let reply = self.git("repo.register", 0, params).await;
        Ok(Transition::registration(
            reply,
            self.request.credential_profile.is_some(),
        ))
    }

    async fn sync(&self, row: &Row) -> Transition {
        if let Err(stop) = self.registration().provision(row).await {
            return stop;
        }
        let target = format!(
            "refs/heads/{}",
            row.state["default_branch"].as_str().unwrap_or("")
        );
        let reply = self
            .git("repo.sync", generation(row), json!({"refs":[target]}))
            .await;
        Transition::sync(reply, &target)
    }
    async fn tree(&self, row: &Row) -> Transition {
        let Some(head) = row.state["base"]["oid"].as_str() else {
            return Transition::retry("source_profile_mismatch", "retained revision is absent");
        };
        let oid = json!({"algorithm":"sha1","hex":head});
        let repository = aq_delivery::source_checks::Repository {
            id: self.request.repository_id,
            generation: generation(row),
        };
        match self
            .git("inspect", repository.generation, json!({"oid":oid}))
            .await
        {
            Git::Ok(value) => {
                if let Some(transition) = Transition::profile(&value, repository, head) {
                    return transition;
                }
            }
            // Never interpret a failed inspection as an ordinary tree.
            Git::Refused { .. } | Git::Unavailable => {
                return Transition::retry(
                    "source_profile_unavailable",
                    "aq-git could not inspect the retained revision",
                );
            }
        }
        Transition::tree(
            self.git("tree", generation(row), json!({"oid":oid,"limit":1000}))
                .await,
        )
    }
    async fn bind(&self, row: &Row) -> Result<Transition> {
        let binding = binding(
            self.request,
            generation(row),
            row.state["default_branch"].as_str().unwrap_or(""),
        )?;
        let reply = crate::project_bindings::put_binding(
            self.state,
            self.actor,
            self.request.operation_id,
            0,
            binding,
        )
        .await;
        Ok(match reply {
            Ok(project) => Transition::Bound(project),
            Err(AppError::Conflict(m) | AppError::BadRequest(m)) => {
                Transition::retry("project_binding_refused", &m)
            }
            Err(_) => Transition::retry("project_binding_unavailable", "project binding failed"),
        })
    }
}

fn generation(row: &Row) -> u64 {
    row.state["binding_generation"].as_u64().unwrap_or(0)
}
