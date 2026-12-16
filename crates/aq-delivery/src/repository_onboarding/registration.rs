//! Credentials and repository identity for one onboarding operation. Only the
//! numeric forge identity, never either token, enters the persisted row.
use super::*;
use crate::github::GitHubAppConfig;

pub struct Registration<'a> {
    pub config: &'a OnboardingConfig,
    pub app: Option<&'a GitHubAppConfig>,
    pub request: &'a OnboardRequest,
}

impl Registration<'_> {
    pub fn validate_credential(&self) -> Result<(), &'static str> {
        if app::selected(self.request) {
            return app::validate(self.config, self.app, self.request);
        }
        if let Some(name) = &self.request.credential_profile {
            let profile = label(name)
                .then(|| self.config.credential_profiles.get(name))
                .flatten()
                .ok_or("unknown credential profile")?;
            let expected = match self.request.transport {
                Transport::Ssh => CredentialKind::SshDeployKey,
                Transport::Https => CredentialKind::HttpsFineGrainedToken,
            };
            if profile.kind != expected {
                return Err("credential profile does not match the transport");
            }
        }
        Ok(())
    }

    pub fn creation_plan(
        &self,
        request: &CreateRequest,
        host_control: bool,
    ) -> Result<CreatePlan, &'static str> {
        let profile = request
            .creation_credential_profile
            .as_ref()
            .or(request.credential_profile.as_ref())
            .ok_or("project creation needs a credential profile")?;
        if profile == app::PROFILE {
            if !request.private || !app::selected(self.request) || !host_control {
                return Err("GitHub App creation requires a private repository and host control");
            }
        } else if !label(profile)
            || self
                .config
                .credential_profiles
                .get(profile)
                .is_none_or(|p| p.kind != CredentialKind::HttpsFineGrainedToken)
        {
            return Err("creation credential profile must be a configured token profile");
        }
        Ok(CreatePlan {
            private: request.private,
            credential_profile: profile.clone(),
        })
    }

    async fn profile_token(
        &self,
        name: Option<&str>,
        row: &mut Row,
    ) -> Result<Option<String>, Transition> {
        if name == Some(app::PROFILE) {
            let (token, id) = app::metadata_token(
                self.config,
                self.app,
                &self.request.github,
                row.state["github_repository_id"].as_u64(),
            )
            .await?;
            row.state["github_repository_id"] = json!(id);
            return Ok(Some(token));
        }
        let profile = name.and_then(|name| self.config.credential_profiles.get(name));
        let Some(p) = profile.filter(|p| p.kind == CredentialKind::HttpsFineGrainedToken) else {
            return Ok(None);
        };
        tokio::fs::read_to_string(&p.secret_file)
            .await
            .map(|t| Some(t.trim().to_string()))
            .map_err(|_| {
                Transition::retry(
                    "credential_unreadable",
                    "vault credential profile is unreadable",
                )
            })
    }

    pub async fn ensure(&self, plan: &CreatePlan, row: &mut Row) -> Result<Value, Transition> {
        let token = self
            .profile_token(Some(&plan.credential_profile), row)
            .await?
            .ok_or_else(|| {
                Transition::retry(
                    "credential_unavailable",
                    "creation credential profile is not a token",
                )
            })?;
        let target = CreateTarget {
            api: &self.config.github_api_url,
            token: &token,
            repo: &self.request.github,
            branch: self.request.default_branch.as_deref().unwrap_or("main"),
            plan,
            operation_id: self.request.operation_id,
        };
        target.ensure().await
    }

    pub async fn branch(&self, row: &mut Row) -> Result<String, Transition> {
        let token = match self
            .profile_token(self.request.credential_profile.as_deref(), row)
            .await?
        {
            Some(t) => Some(t),
            None => {
                let plan = row.state["create"]["credential_profile"]
                    .as_str()
                    .map(str::to_owned);
                self.profile_token(plan.as_deref(), row).await?
            }
        };
        let github = Github {
            config: self.config,
            token,
        };
        match github
            .metadata(&self.request.github, self.request.default_branch.as_deref())
            .await
        {
            Meta::Branch { signing: true, .. } => Err(Transition::signing_required()),
            Meta::Branch { branch, .. } => Ok(branch),
            Meta::Unavailable(e) => Err(Transition::retry("github_metadata_unavailable", &e)),
        }
    }

    pub async fn provision(&self, row: &Row) -> Result<(), Transition> {
        if app::selected(self.request) {
            app::publish(
                self.config,
                self.app,
                self.request.repository_id,
                &row.state,
            )
            .await?;
        }
        Ok(())
    }
}
