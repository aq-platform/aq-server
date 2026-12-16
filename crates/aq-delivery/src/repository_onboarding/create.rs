//! `project.create`: make the GitHub repository a project is then onboarded
//! onto. The repository is created (or an empty one adopted) and seeded with a
//! README commit on the default branch; every later step is ordinary
//! onboarding. Nothing here deletes or overwrites an existing repository, and
//! no secret leaves the token file: refusals name the owner and the credential
//! profile only.
use super::{GithubRepository, OnboardRequest, PublicationRequest, Transition, Transport};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::time::Duration;
use uuid::Uuid;

fn private_by_default() -> bool {
    true
}

/// Owner request for `project.create`: the `project.onboard` fields plus the
/// project's name, with the repository identities left to the server.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateRequest {
    pub operation_id: Uuid,
    pub name: String,
    pub github: GithubRepository,
    #[serde(default = "private_by_default")]
    pub private: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_branch: Option<String>,
    pub transport: Transport,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_profile: Option<String>,
    /// A token profile that creates the repository when `credential_profile`
    /// is not one (an SSH deploy key cannot call the GitHub API).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creation_credential_profile: Option<String>,
    pub publication: PublicationRequest,
    pub template: Map<String, Value>,
}

/// What the onboarding row remembers about the creation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreatePlan {
    pub private: bool,
    pub credential_profile: String,
}

impl CreateRequest {
    /// The onboarding request this creation continues as. The project and
    /// repository ids are derived from the operation id, so a retry of it
    /// names the same ones.
    pub fn onboarding(&self) -> Result<OnboardRequest, &'static str> {
        if self.template.contains_key("name") {
            return Err("project name is set by `name`, not by the template");
        }
        let mut template = self.template.clone();
        template.insert("name".into(), json!(self.name));
        Ok(OnboardRequest {
            operation_id: self.operation_id,
            project_id: derived(self.operation_id, "project"),
            repository_id: derived(self.operation_id, "repository"),
            github: self.github.clone(),
            transport: self.transport,
            credential_profile: self.credential_profile.clone(),
            default_branch: Some(self.branch().into()),
            publication: self.publication.clone(),
            template,
        })
    }
    pub fn branch(&self) -> &str {
        self.default_branch.as_deref().unwrap_or("main")
    }
}

/// A UUID that depends only on the operation and the purpose.
pub fn derived(operation_id: Uuid, purpose: &str) -> Uuid {
    let digest = Sha256::digest(format!("project.create:{operation_id}:{purpose}"));
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Builder::from_random_bytes(bytes).into_uuid()
}

/// The GitHub repository to bring to "exists, private as asked, README on the
/// default branch".
pub struct Target<'a> {
    pub api: &'a str,
    pub token: &'a str,
    pub repo: &'a GithubRepository,
    pub branch: &'a str,
    pub plan: &'a CreatePlan,
    pub operation_id: Uuid,
}

struct Reply {
    status: u16,
    body: Value,
}

fn seed_message(operation_id: Uuid) -> String {
    format!("Initial commit (AQ project.create {operation_id})")
}

impl Target<'_> {
    async fn call(
        &self,
        client: &reqwest::Client,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Reply, Transition> {
        let mut request = client
            .request(method, format!("{}{path}", self.api.trim_end_matches('/')))
            .bearer_auth(self.token)
            .header("accept", "application/vnd.github+json")
            .header("user-agent", "aq-server-onboarding")
            .header("x-github-api-version", "2022-11-28");
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request
            .send()
            .await
            .map_err(|_| Transition::retry("github_unavailable", "GitHub did not answer"))?;
        let status = response.status().as_u16();
        let body = response.json().await.unwrap_or(Value::Null);
        Ok(Reply { status, body })
    }

    fn credential(&self, code: &str, what: &str, status: u16) -> Transition {
        let (owner, profile) = (&self.repo.owner, &self.plan.credential_profile);
        Transition::Retry(json!({
            "code":code,"retry":true,"owner":owner,"credential_profile":profile,"github_status":status,
            "message":format!("credential profile `{profile}` {what} for owner `{owner}` (GitHub answered {status})")
        }))
    }
    fn refuse(&self, code: &str, message: &str) -> Transition {
        Transition::Refused(json!({
            "code":code,"reason":code,"source":"precheck","message":message,
            "owner":self.repo.owner,"repository":self.repo.name,
        }))
    }
    fn failed(&self, step: &str, reply: &Reply) -> Transition {
        match reply.status {
            401 => self.credential("credential_rejected", "was rejected by GitHub", 401),
            403 | 404 => self.credential(
                "credential_cannot_create_repository",
                "cannot create or write repositories",
                reply.status,
            ),
            status => Transition::retry(
                "github_unavailable",
                &format!("GitHub {step} answered {status}"),
            ),
        }
    }

    /// Bring the repository to its seeded state. `Ok` is a receipt; `Err` is
    /// the terminal refusal or the resumable error to persist.
    pub async fn ensure(&self) -> Result<Value, Transition> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| Transition::retry("github_unavailable", "GitHub client unavailable"))?;
        let path = format!("/repos/{}/{}", self.repo.owner, self.repo.name);
        let existing = self
            .call(&client, reqwest::Method::GET, &path, None)
            .await?;
        // Host creation returns an exact repository id. Never fall back to a
        // second create or seed a public repository with the App profile.
        let host_created = self.plan.credential_profile == super::app::PROFILE;
        if host_created && (existing.status != 200 || existing.body["private"] != true) {
            return Err(Transition::retry(
                "private_repository_unavailable",
                "The new private repository is unavailable to the GitHub App",
            ));
        }
        let mut created = host_created;
        let existing = match existing.status {
            200 => existing.body,
            404 => {
                created = true;
                match self.create(&client).await? {
                    Some(body) => body,
                    // Created meanwhile, or hidden from this credential.
                    None => {
                        let again = self
                            .call(&client, reqwest::Method::GET, &path, None)
                            .await?;
                        if again.status != 200 {
                            return Err(self.refuse(
                                "repository_name_taken",
                                "a repository with this name exists but this credential cannot see it",
                            ));
                        }
                        created = false;
                        again.body
                    }
                }
            }
            _ => return Err(self.failed("repository read", &existing)),
        };
        self.verify_identity(&existing)?;
        let seeded = self.seeded(&client, &path).await?;
        if !seeded {
            if !created && existing["private"].as_bool() != Some(self.plan.private) {
                return Err(self.refuse(
                    "repository_visibility_differs",
                    "the existing empty repository's visibility differs from the request",
                ));
            }
            self.seed(&client, &path).await?;
        }
        Ok(
            json!({"created":created,"adopted":!created,"private":self.plan.private,"seeded_branch":self.branch}),
        )
    }

    fn verify_identity(&self, repo: &Value) -> Result<(), Transition> {
        let expected = format!("{}/{}", self.repo.owner, self.repo.name);
        if !repo["full_name"]
            .as_str()
            .is_some_and(|n| n.eq_ignore_ascii_case(&expected))
        {
            return Err(self.refuse(
                "repository_identity_differs",
                "GitHub reported a different repository",
            ));
        }
        if repo["archived"] == true {
            return Err(self.refuse(
                "repository_not_adoptable",
                "the existing repository is archived",
            ));
        }
        Ok(())
    }

    /// `POST /orgs/{owner}/repos`, or `/user/repos` when the owner is the
    /// authenticated user. `None` when the name is already taken.
    async fn create(&self, client: &reqwest::Client) -> Result<Option<Value>, Transition> {
        let user = self
            .call(client, reqwest::Method::GET, "/user", None)
            .await?;
        if user.status == 401 {
            return Err(self.failed("user read", &user));
        }
        let own = user.body["login"]
            .as_str()
            .is_some_and(|login| login.eq_ignore_ascii_case(&self.repo.owner));
        let path = if own {
            "/user/repos".to_string()
        } else {
            format!("/orgs/{}/repos", self.repo.owner)
        };
        let body = json!({"name":self.repo.name,"private":self.plan.private,"auto_init":false});
        let reply = self
            .call(client, reqwest::Method::POST, &path, Some(body))
            .await?;
        match reply.status {
            201 => Ok(Some(reply.body)),
            422 if reply.body.to_string().contains("already exists") => Ok(None),
            422 => Err(self.refuse(
                "repository_name_rejected",
                "GitHub rejected the repository name or settings",
            )),
            _ => Err(self.failed("repository create", &reply)),
        }
    }

    /// Whether the repository's only commit is this operation's seed. An empty
    /// repository is `false`; any other content is refused.
    async fn seeded(&self, client: &reqwest::Client, path: &str) -> Result<bool, Transition> {
        let commits = self
            .call(
                client,
                reqwest::Method::GET,
                &format!("{path}/commits?per_page=2"),
                None,
            )
            .await?;
        match commits.status {
            409 => Ok(false),
            200 => {
                let list = commits.body.as_array().map(Vec::as_slice).unwrap_or(&[]);
                match list {
                    [only]
                        if only["commit"]["message"].as_str()
                            == Some(&seed_message(self.operation_id)) =>
                    {
                        Ok(true)
                    }
                    [] => Ok(false),
                    _ => Err(self.refuse(
                        "repository_not_empty",
                        "a non-empty repository with this name already exists; it is left untouched",
                    )),
                }
            }
            _ => Err(self.failed("commit read", &commits)),
        }
    }

    async fn seed(&self, client: &reqwest::Client, path: &str) -> Result<(), Transition> {
        let readme = format!("# {}\n", self.repo.name);
        let body = json!({
            "message":seed_message(self.operation_id),
            "content":base64::engine::general_purpose::STANDARD.encode(readme),
            "branch":self.branch,
        });
        let reply = self
            .call(
                client,
                reqwest::Method::PUT,
                &format!("{path}/contents/README.md"),
                Some(body),
            )
            .await?;
        if !matches!(reply.status, 200 | 201) {
            return Err(self.failed("README seed", &reply));
        }
        let repo = self.call(client, reqwest::Method::GET, path, None).await?;
        if repo.body["default_branch"].as_str() != Some(self.branch) {
            return Err(self.refuse(
                "default_branch_differs",
                "GitHub did not make the requested branch the default branch",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
