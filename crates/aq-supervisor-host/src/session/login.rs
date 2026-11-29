//! A Codex supervisor's login, leased from the server's versioned login store
//! (`POST /v1/supervisor/login`) and written back with `base_version`
//! (`POST /v1/supervisor/login/refresh`), authenticated by the session
//! credential. The store is the one source of truth, as for a hand-started
//! session or a task attempt of the same login, so a refresh by any of them is
//! the next version and none strands the others. Login bytes are never logged.
use super::{Controller, State, write_private};
use anyhow::{Context, Result, ensure};
use aq_session_protocol::Digest;
use reqwest::{StatusCode, header};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

/// The server's bound on one login (`login_refresh::store::MAX_BYTES`).
const LOGIN_BYTES: usize = 65536;
const VERSION_HEADER: &str = "aq-material-version";

/// What the controller knows of the private `auth.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Login {
    /// The store version the private copy was leased at or written back as.
    pub(super) version: i64,
    /// The bytes last leased or posted, so each change is posted once.
    pub(super) posted: Option<Digest>,
    /// The store holds a newer version than the session's: restart with resume
    /// at the next idle point, on the newest login.
    pub(super) superseded: bool,
}

/// The answer to one write-back.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum WriteBack {
    /// No changed, complete login to post.
    Unchanged,
    /// The store took it as `Login::version`.
    Stored,
    /// The store has a newer version (`409`, not accepted).
    Superseded,
    /// The server refused the session or the bytes; nothing is recorded as
    /// posted, so the next pass posts again.
    Refused,
}

#[derive(Deserialize)]
struct Outcome {
    accepted: bool,
    version: i64,
}

impl Controller {
    fn login_client(&self) -> Result<(reqwest::Client, reqwest::Url, header::HeaderValue)> {
        let url = crate::tool::origin(&self.config.server_origin)?;
        let token = Zeroizing::new(crate::config::protected_read(
            &self.config.root.join("session/supervisor.credential"),
            70,
        )?);
        let mut bearer =
            header::HeaderValue::from_str(&format!("Bearer {}", std::str::from_utf8(&token)?))?;
        bearer.set_sensitive(true);
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(8))
            .build()?;
        Ok((client, url, bearer))
    }

    /// Leases the store's newest login into the private home before a launch.
    pub(super) async fn lease_login(&mut self, state: &mut State) -> Result<()> {
        let (client, url, bearer) = self.login_client()?;
        let response = client
            .post(url.join("v1/supervisor/login")?)
            .header(header::AUTHORIZATION, bearer)
            .send()
            .await
            .context("supervisor login lease transport failed")?;
        ensure!(
            response.status() == StatusCode::OK,
            "supervisor login lease refused"
        );
        let version: i64 = response
            .headers()
            .get(VERSION_HEADER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok())
            .context("supervisor login lease version")?;
        let bytes = bounded(response).await?;
        aq_session_host::PrivateLaunchInput::validate_chatgpt_auth_json(&bytes)
            .map_err(|_| anyhow::anyhow!("leased supervisor login is not a ChatGPT login"))?;
        write_private(
            &self.home(state).join("auth.json"),
            &bytes,
            Some(self.identity.run_as),
        )?;
        state.codex_login = Login {
            version,
            posted: Some(Digest::of(&bytes)),
            superseded: false,
        };
        self.retain(state)
    }

    /// Posts a changed, complete private login once, based on the version it
    /// was leased at. A lost race (`409`, not accepted) marks the session
    /// superseded.
    pub(super) async fn write_back_login(&mut self, state: &mut State) -> Result<WriteBack> {
        let path = self.home(state).join("auth.json");
        if !path.exists() {
            return Ok(WriteBack::Unchanged);
        }
        let bytes = crate::subscription::protected_read_native(&path, self.identity.run_as)?;
        let digest = Digest::of(&bytes);
        // A partial write is not a login yet; the next pass reads it again.
        if state.codex_login.posted.as_ref() == Some(&digest)
            || aq_session_host::PrivateLaunchInput::validate_chatgpt_auth_json(&bytes).is_err()
        {
            return Ok(WriteBack::Unchanged);
        }
        let (client, mut url, bearer) = self.login_client()?;
        url = url.join("v1/supervisor/login/refresh")?;
        url.query_pairs_mut()
            .append_pair("base_version", &state.codex_login.version.to_string());
        let response = client
            .post(url)
            .header(header::AUTHORIZATION, bearer)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .body(bytes.to_vec())
            .send()
            .await
            .context("supervisor login write-back transport failed")?;
        let outcome = match response.status() {
            StatusCode::OK => {
                let Outcome { version, .. } = serde_json::from_slice(&bounded(response).await?)
                    .context("supervisor login write-back answer")?;
                state.codex_login.version = version;
                WriteBack::Stored
            }
            // A newer version won: the session moves to the store's newest
            // login. Any other conflict is a refusal, reported and retried.
            StatusCode::CONFLICT => {
                match serde_json::from_slice::<Outcome>(&bounded(response).await?) {
                    Ok(Outcome {
                        accepted: false, ..
                    }) => {
                        state.codex_login.superseded = true;
                        WriteBack::Superseded
                    }
                    _ => return Ok(WriteBack::Refused),
                }
            }
            status if status.is_client_error() => return Ok(WriteBack::Refused),
            _ => anyhow::bail!("supervisor login write-back unavailable"),
        };
        state.codex_login.posted = Some(digest);
        self.retain(state)?;
        Ok(outcome)
    }
}

async fn bounded(mut response: reqwest::Response) -> Result<Zeroizing<Vec<u8>>> {
    ensure!(
        response
            .content_length()
            .is_none_or(|n| n <= LOGIN_BYTES as u64),
        "supervisor login bound"
    );
    let mut bytes = Zeroizing::new(Vec::new());
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            bytes.len() + chunk.len() <= LOGIN_BYTES,
            "supervisor login bound"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}
