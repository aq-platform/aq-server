//! GitHub App credentials for owner-approved dynamic projects. The server
//! keeps its App key and metadata token private. Central Git receives only a
//! short-lived grant pinned to one numeric repository ID.
use super::*;
use crate::github::{ApiRequest, Auth, GitHubApp, GitHubAppConfig};
use chrono::Utc;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    time::Duration,
};

pub const PROFILE: &str = "aq-github-app";

pub fn selected(request: &OnboardRequest) -> bool {
    request.credential_profile.as_deref() == Some(PROFILE)
}

fn token_directory(config: &OnboardingConfig) -> Result<&Path, &'static str> {
    let dir = config
        .github_app_token_dir
        .as_deref()
        .filter(|p| p.is_absolute())
        .ok_or("GitHub App token directory is not configured")?;
    let meta = fs::symlink_metadata(dir).map_err(|_| "GitHub App token directory unavailable")?;
    if !meta.is_dir() || meta.mode() & 0o077 != 0 || meta.uid() != nix::unistd::geteuid().as_raw() {
        return Err("GitHub App token directory must be private to this service");
    }
    Ok(dir)
}

fn issuer<'a>(
    config: &'a OnboardingConfig,
    settings: Option<&GitHubAppConfig>,
    repo: &GithubRepository,
) -> Result<(&'a Path, GitHubApp), &'static str> {
    let dir = token_directory(config)?;
    let settings = settings.ok_or("GitHub App is not configured")?;
    if settings.api_base.trim_end_matches('/') != config.github_api_url.trim_end_matches('/') {
        return Err("GitHub App and onboarding API settings differ");
    }
    let app =
        GitHubApp::from_config(Some(settings)).map_err(|_| "GitHub App credentials unavailable")?;
    app.installation_id(&repo.owner)
        .map_err(|_| "No GitHub App installation for this owner")?;
    Ok((dir, app))
}

pub fn validate(
    config: &OnboardingConfig,
    settings: Option<&GitHubAppConfig>,
    request: &OnboardRequest,
) -> Result<(), &'static str> {
    if request.transport != Transport::Https || config.credential_profiles.contains_key(PROFILE) {
        return Err("aq-github-app requires HTTPS and cannot shadow a named profile");
    }
    issuer(config, settings, &request.github).map(|_| ())
}

fn unavailable() -> Transition {
    Transition::retry(
        "github_app_unavailable",
        "Verify the GitHub App installation, repository access and central Git credential directory",
    )
}

/// The GitHub database ID, unlike its owner/name, cannot follow a name
/// takeover. Recheck it before seeding a host-created repository.
pub async fn metadata_token(
    config: &OnboardingConfig,
    settings: Option<&GitHubAppConfig>,
    repo: &GithubRepository,
    expected: Option<u64>,
) -> Result<(String, u64), Transition> {
    let (_, app) = issuer(config, settings, repo).map_err(|_| unavailable())?;
    let token = app
        .installation_token(&repo.owner, &repo.name)
        .await
        .map_err(|_| unavailable())?;
    let name = format!("{}/{}", repo.owner, repo.name);
    let response: Value = app
        .client()
        .send(
            ApiRequest::new(reqwest::Method::GET, &format!("/repos/{name}")),
            Auth::Installation(&token),
        )
        .await
        .map_err(|_| unavailable())?;
    let id = response["id"]
        .as_u64()
        .filter(|i| *i != 0)
        .ok_or_else(unavailable)?;
    if expected.is_some_and(|v| v != id)
        || response["archived"] == true
        || !response["full_name"]
            .as_str()
            .is_some_and(|v| v.eq_ignore_ascii_case(&name))
    {
        return Err(Transition::retry(
            "github_repository_changed",
            "GitHub repository identity changed or is archived",
        ));
    }
    Ok((token.secret().into(), id))
}

fn path(dir: &Path, id: Uuid, remote: &str) -> PathBuf {
    let digest = hex::encode(Sha256::digest(remote.as_bytes()));
    dir.join(format!("{id}-{digest}.json"))
}

fn replace(file: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = file.with_extension(format!("{}.tmp", Uuid::new_v4()));
    let mut output = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = output
        .write_all(bytes)
        .and_then(|_| output.sync_all())
        .and_then(|_| fs::rename(&tmp, file));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

pub async fn publish(
    config: &OnboardingConfig,
    settings: Option<&GitHubAppConfig>,
    id: Uuid,
    state: &Value,
) -> Result<(), Transition> {
    let repo: GithubRepository =
        serde_json::from_value(state["request"]["github"].clone()).map_err(|_| unavailable())?;
    let remote = format!("https://github.com/{}/{}.git", repo.owner, repo.name);
    let github_id = state["github_repository_id"]
        .as_u64()
        .filter(|n| *n > 0)
        .ok_or_else(unavailable)?;
    if id.is_nil()
        || state["request"]["repository_id"] != json!(id)
        || state["remote_url"] != remote
        || state["request"]["credential_profile"] != PROFILE
    {
        return Err(unavailable());
    }
    let (dir, app) = issuer(config, settings, &repo).map_err(|_| unavailable())?;
    let file = path(dir, id, &remote);
    if expires(&file).is_some_and(|expiry| expiry > Utc::now().timestamp_millis() + 15 * 60 * 1000)
    {
        return Ok(());
    }
    let grant = app
        .central_git_token(&repo.owner, &repo.name, github_id)
        .await
        .map_err(|_| unavailable())?;
    let data = json!({"repository_id":id,"remote_url":remote,"expires_at_ms":grant.expires_at.timestamp_millis(),"token":grant.token});
    replace(
        &file,
        &serde_json::to_vec(&data).map_err(|_| unavailable())?,
    )
    .map_err(|_| unavailable())
}

fn expires(file: &Path) -> Option<i64> {
    let f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(file)
        .ok()?;
    let info = f.metadata().ok()?;
    if !info.is_file() || info.len() > 1_048_576 || info.mode() & 0o077 != 0 {
        return None;
    }
    let value: Value = serde_json::from_reader(f).ok()?;
    value["expires_at_ms"].as_i64()
}

/// Rotate only active, current bindings. Retire deleted or refused
/// registrations and let interrupted attempts expire until owner retry.
pub async fn refresh(
    pool: &PgPool,
    config: &OnboardingConfig,
    settings: Option<&GitHubAppConfig>,
) -> Result<(), sqlx::Error> {
    let Ok(dir) = token_directory(config) else {
        tracing::warn!("central Git App credential directory is unavailable");
        return Ok(());
    };
    let rows: Vec<(Uuid, Value, bool, bool)> = sqlx::query_as(
        "SELECT o.repository_id, o.state, (o.step='bound' AND b.project_id IS NOT NULL
             AND to_jsonb(b)->>'deleted' IS NULL AND b.binding->'repository_id'=to_jsonb(o.repository_id)
             AND b.binding->'repository_binding_generation'=o.state->'binding_generation') IS TRUE,
             o.step='refused' OR to_jsonb(b)->>'deleted' IS NOT NULL
         FROM repository_onboardings o LEFT JOIN project_execution_bindings b USING(project_id)
         WHERE o.state#>>'{request,credential_profile}'=$1 AND o.state ? 'github_repository_id'"
    )
    .bind(PROFILE)
    .fetch_all(pool)
    .await?;
    for (id, state, active, retired) in rows {
        let Some(remote) = state["remote_url"].as_str() else {
            continue;
        };
        let file = path(dir, id, remote);
        let now = Utc::now().timestamp_millis();
        let expiry = expires(&file).unwrap_or(0);
        if retired || !active && expiry <= now {
            if let Err(error) = fs::remove_file(&file)
                && error.kind() != io::ErrorKind::NotFound
            {
                tracing::warn!(repository_id=%id,"could not retire central Git grant");
            }
        } else if active
            && expiry < now + 15 * 60 * 1000
            && publish(config, settings, id, &state).await.is_err()
        {
            tracing::warn!(repository_id=%id,"central Git grant refresh failed");
        }
    }
    Ok(())
}

pub async fn rotate(
    pool: PgPool,
    config: Option<OnboardingConfig>,
    settings: Option<GitHubAppConfig>,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    let Some(config) = config.filter(|c| c.github_app_token_dir.is_some()) else {
        return;
    };
    let mut timer = tokio::time::interval(Duration::from_secs(60));
    loop {
        tokio::select! {
            _ = stop.wait_for(|s|*s) => return,
            _ = timer.tick() => {
                if refresh(&pool,&config,settings.as_ref()).await.is_err() {
                    tracing::warn!("central Git grant refresh query failed");
                }
            }
        }
    }
}
