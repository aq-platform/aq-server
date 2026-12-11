//! Read-only provider validation. Provider response bodies and HTTP errors
//! never escape this module: they may contain credentials or request headers.
use super::{ReloadError, classify};
use serde_json::Value;

#[cfg(feature = "test-support")]
tokio::task_local! { static ENDPOINT: String; }

/// Scoped transport override for synthetic provider tests; no process-wide env.
#[cfg(feature = "test-support")]
pub async fn with_endpoint<F: std::future::Future>(endpoint: String, future: F) -> F::Output {
    ENDPOINT.scope(endpoint, future).await
}

pub(super) async fn validate(provider: &str, login: &[u8]) -> Result<(), ReloadError> {
    // No read-only signed-in Google probe is qualified. The CLI owns refresh
    // and provider validation; never send this login to the Gemini API route.
    if provider == crate::antigravity::PROVIDER {
        return if crate::antigravity::valid(login) {
            Ok(())
        } else {
            Err(ReloadError::SourceInvalid)
        };
    }
    let endpoint = match provider {
        "openai" => "https://chatgpt.com/backend-api/wham/usage",
        "anthropic" => "https://api.anthropic.com/api/oauth/usage",
        _ => return Err(ReloadError::SourceInvalid),
    };
    #[cfg(feature = "test-support")]
    let endpoint = ENDPOINT
        .try_with(Clone::clone)
        .unwrap_or_else(|_| endpoint.into());
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|_| ReloadError::ProbeFailed)?;
    let mut request = client.get(endpoint);
    if provider == "openai" {
        let auth: Value = serde_json::from_slice(login).map_err(|_| ReloadError::SourceInvalid)?;
        let tokens = &auth["tokens"];
        let token = tokens["access_token"]
            .as_str()
            .ok_or(ReloadError::SourceInvalid)?;
        let account = tokens["account_id"]
            .as_str()
            .ok_or(ReloadError::SourceInvalid)?;
        request = request
            .bearer_auth(token)
            .header("ChatGPT-Account-Id", account)
            .header(reqwest::header::USER_AGENT, "codex-cli");
    } else {
        let token = std::str::from_utf8(login).map_err(|_| ReloadError::SourceInvalid)?;
        request = request
            .bearer_auth(token)
            .header("anthropic-beta", "oauth-2025-04-20");
    }
    let mut response = request.send().await.map_err(|_| ReloadError::ProbeFailed)?;
    if response.status().is_success() {
        return Ok(());
    }
    let mut bytes = zeroize::Zeroizing::new(Vec::new());
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| ReloadError::ProbeFailed)?
    {
        if bytes.len() + chunk.len() > 4096 {
            return Err(ReloadError::ProbeFailed);
        }
        bytes.extend_from_slice(&chunk);
    }
    match classify(&String::from_utf8_lossy(&bytes)) {
        Some(reason) => Err(ReloadError::NeedsReload(reason)),
        None => Err(ReloadError::ProbeFailed),
    }
}
