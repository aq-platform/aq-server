//! Git transport gets an independent, narrower grant than the delivery API.
use super::{ApiRequest, Auth, GitHubApiError, GitHubApp, GitHubResult};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::json;
use std::collections::BTreeMap;

#[derive(Deserialize)]
struct Repository {
    id: u64,
    full_name: String,
}

#[derive(Deserialize)]
pub(crate) struct Grant {
    pub token: String,
    pub expires_at: DateTime<Utc>,
    repositories: Vec<Repository>,
    permissions: BTreeMap<String, String>,
}

impl GitHubApp {
    pub(crate) async fn central_git_token(
        &self,
        owner: &str,
        name: &str,
        id: u64,
    ) -> GitHubResult<Grant> {
        let installation = self.installation_id(owner)?;
        let jwt = self.credentials.jwt()?;
        let body =
            json!({"repository_ids":[id],"permissions":{"contents":"write","workflows":"write"}});
        let grant: Grant = self
            .client
            .send(
                ApiRequest::new(
                    reqwest::Method::POST,
                    &format!("/app/installations/{installation}/access_tokens"),
                )
                .json(&body),
                Auth::App(&jwt),
            )
            .await?;
        if !matches!(grant.repositories.as_slice(), [r] if r.id == id && id != 0 && r.full_name.eq_ignore_ascii_case(&format!("{owner}/{name}")))
            || !matches!(grant.token.len(), 1..=65536)
            || !grant.token.bytes().all(|b| b.is_ascii_graphic())
            || grant.expires_at <= Utc::now() + chrono::Duration::minutes(5)
            || grant
                .permissions
                .get("contents")
                .is_none_or(|v| v != "write")
            || grant.permissions.iter().any(|(k, v)| {
                !matches!(
                    (k.as_str(), v.as_str()),
                    ("metadata", "read") | ("contents" | "workflows", "write")
                )
            })
        {
            return Err(GitHubApiError::Protocol(
                "unexpected central Git grant".into(),
            ));
        }
        Ok(grant)
    }
}
