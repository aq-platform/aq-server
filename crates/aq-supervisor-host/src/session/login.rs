//! Long-running supervisors P5: a Codex supervisor without a login file leases
//! its login from the server's versioned store (`/v1/supervisor/login`), the
//! store a task attempt of the same login also leases from and writes back to.
//! The controller writes the leased version into the private home's
//! `auth.json` before each launch and posts every change Codex makes to that
//! file back with `base_version`, once per change. When the store holds a
//! newer login (a refused write-back, or a newer version seen at an idle
//! point), the CLI restarts with resume at its next idle point, on the newest
//! login. Login bytes are never logged, printed or typed into the pane.
use super::{Controller, State, write_private};
use anyhow::{Context, Result, ensure};
use aq_session_protocol::Digest;
use reqwest::{
    StatusCode,
    header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue},
};
use serde_json::Value;
use zeroize::Zeroizing;

/// The store version of the served login (`material_api::VERSION_HEADER`).
const VERSION_HEADER: &str = "aq-material-version";

/// The newest stored login and its version.
struct Leased {
    version: i64,
    bytes: Zeroizing<Vec<u8>>,
}

impl Controller {
    /// Whether `state`'s CLI leases its login: Codex with no login file.
    pub(super) fn leased(&self, state: &State) -> bool {
        state.profile["harness"] == "codex" && self.config.secret_file.is_none()
    }

    /// One login request with the session credential. No retries: a failed
    /// request is retried by the next `step`.
    async fn login_post(&self, path: &str, body: Vec<u8>) -> Result<reqwest::Response> {
        let credential = self.config.root.join("session/supervisor.credential");
        let token = Zeroizing::new(crate::config::protected_read(&credential, 65536)?);
        let mut bearer =
            HeaderValue::from_str(&format!("Bearer {}", std::str::from_utf8(&token)?))?;
        bearer.set_sensitive(true);
        let url = crate::tool::origin(&self.config.server_origin)?.join(path)?;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(8))
            .build()?;
        client
            .post(url)
            .header(AUTHORIZATION, bearer)
            .header(CONTENT_TYPE, "application/octet-stream")
            .body(body)
            .send()
            .await
            // The error chain names the URL only; keep even that out of reports.
            .map_err(|_| anyhow::anyhow!("supervisor login service unavailable"))
    }

    async fn newest_login(&self) -> Result<Leased> {
        let response = self.login_post("v1/supervisor/login", Vec::new()).await?;
        ensure!(
            response.status() == StatusCode::OK,
            "supervisor login lease refused"
        );
        let version = response
            .headers()
            .get(VERSION_HEADER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<i64>().ok())
            .context("supervisor login version missing")?;
        let bytes = Zeroizing::new(
            response
                .bytes()
                .await
                .map_err(|_| anyhow::anyhow!("supervisor login lease interrupted"))?
                .to_vec(),
        );
        aq_session_host::PrivateLaunchInput::validate_chatgpt_auth_json(&bytes)
            .map_err(|_| anyhow::anyhow!("supervisor login lease is not a ChatGPT login"))?;
        Ok(Leased { version, bytes })
    }

    /// Before a launch: writes back what the previous CLI left, then leases
    /// the newest login into the home.
    pub(super) async fn lease_login(&mut self, state: &mut State) -> Result<()> {
        self.write_back_login(state).await?;
        let leased = self.newest_login().await?;
        write_private(
            &self.home(state).join("auth.json"),
            &leased.bytes,
            Some(self.identity.run_as),
        )?;
        state.login_version = Some(leased.version);
        state.login_seen = Some(Digest::of(&leased.bytes));
        state.login_stale = false;
        Ok(())
    }

    /// Posts a login Codex changed in the home to the store with the leased
    /// version as `base_version`, once per change. A `409` means the store
    /// keeps a newer login: the CLI restarts on it at the next idle point.
    /// Any other answer is an error, and the next pass posts the change again.
    pub(super) async fn write_back_login(&mut self, state: &mut State) -> Result<()> {
        let (Some(base), Some(seen)) = (state.login_version, state.login_seen.as_ref()) else {
            return Ok(());
        };
        let path = self.home(state).join("auth.json");
        let Ok(current) = crate::subscription::protected_read_native(&path, self.identity.run_as)
        else {
            return Ok(());
        };
        let digest = Digest::of(&current);
        // A file Codex is still writing is posted once it is a whole login.
        if &digest == seen
            || aq_session_host::PrivateLaunchInput::validate_chatgpt_auth_json(&current).is_err()
        {
            return Ok(());
        }
        let response = self
            .login_post(
                &format!("v1/supervisor/login/refresh?base_version={base}"),
                current.to_vec(),
            )
            .await?;
        let status = response.status();
        let outcome: Value = response.json().await.unwrap_or(Value::Null);
        match (
            status,
            outcome["accepted"].as_bool(),
            outcome["version"].as_i64(),
        ) {
            (StatusCode::OK, Some(true), Some(version)) => {
                state.login_version = Some(version);
                state.login_stale = false;
            }
            // Someone newer won, or the store refused this login: it keeps its own.
            (StatusCode::CONFLICT, _, _) => state.login_stale = true,
            _ => anyhow::bail!("supervisor login write-back unavailable"),
        }
        state.login_seen = Some(digest);
        self.retain(state)
    }

    /// At an idle point: whether the store holds a newer login than the
    /// CLI's, for example one a task attempt refreshed. The 409 of a later
    /// write-back is authoritative, so a failed check changes nothing.
    pub(super) async fn login_superseded(&self, state: &State) -> bool {
        let Some(version) = state.login_version else {
            return false;
        };
        matches!(self.newest_login().await, Ok(newest) if newest.version > version)
    }
}
