//! Keeping the stored login in step with the login source it came from.
//!
//! Codex rotates its refresh token on every refresh and the provider then
//! rejects the old one, so two independent copies of one login (AQ's stored
//! version and the owner's `~/.codex/auth.json`, the credential's configured
//! `secret_file`) invalidate each other. This module is the one place that
//! reconciles them, in both directions:
//!
//! - [`reload`] (`provider.credential.reload`, and [`sync_sources`] on a
//!   timer) re-reads the configured source and, when it holds a login newer
//!   than the stored one, stores it as the newest version (an `operator`
//!   entry, which wins over node write-backs) without a server restart.
//! - [`publish_to_source`] copies a login a node refreshed back to the source
//!   when nobody else has rotated the source meanwhile, so the CLI keeps a
//!   working refresh token.
//! - [`mark_needs_reload`] records that the provider refused the stored
//!   login (`refresh_token_reused`, `invalid_grant`): the credential then
//!   shows `needs_reload` and is not selected until a newer version is stored.
//!   This includes logins imported without a source file
//!   (`provider.login.import`), which have nothing to reload from: a newer
//!   import clears the mark.
//!
//! Reload probes the provider's usage endpoint before adoption, without
//! rotating the shared refresh token. Nothing here logs, returns or
//! serializes login bytes.
use crate::{
    Error, NewRevision, Origin, antigravity, append_locked, codex, head, head_digest, head_version,
    identity,
    import::{is_claude_setup_token, normalize_claude_token},
    lineage_locked, store,
};
use aq_intelligence_config::{LoadedRegistry, material::read_protected_file};
use serde::Serialize;
use sqlx::Row;
use std::{path::Path, sync::Arc};
use zeroize::Zeroizing;

pub mod probe;

/// Why the provider refused a stored login.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Rejection {
    RefreshTokenReused,
    InvalidGrant,
}
impl Rejection {
    pub fn code(self) -> &'static str {
        match self {
            Self::RefreshTokenReused => "refresh_token_reused",
            Self::InvalidGrant => "invalid_grant",
        }
    }
    /// The rejection a stored [`Self::code`] names.
    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "refresh_token_reused" => Some(Self::RefreshTokenReused),
            "invalid_grant" => Some(Self::InvalidGrant),
            _ => None,
        }
    }
}

/// The provider's refusal of a refresh, from the text a Codex run (or the
/// OAuth error body) carries. Anything else is not a login rotation fault.
pub fn classify(text: &str) -> Option<Rejection> {
    let text = text.to_ascii_lowercase();
    let has = |needle: &str| text.contains(needle);
    if has("refresh_token_reused")
        || has("refresh token was already used")
        || has("refresh token has already been used")
    {
        Some(Rejection::RefreshTokenReused)
    } else if has("invalid_grant")
        || has("refresh_token_expired")
        || has("refresh_token_invalidated")
    {
        Some(Rejection::InvalidGrant)
    } else {
        None
    }
}

/// A configured credential whose stored login the provider refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NeedsReload {
    /// Index into the loaded registry's credentials.
    pub index: usize,
    pub reason: Rejection,
    pub marked_at_ms: i64,
}

fn reloadable(loaded: &LoadedRegistry, index: usize) -> Option<&String> {
    let configured = loaded.config.credentials.get(index)?;
    let enabled = loaded.credentials.get(index)?.enabled;
    (enabled
        && configured.kind == aq_selection::CredentialKind::SubscriptionLogin
        && configured.secret_file.is_some())
    .then_some(())?;
    loaded.fingerprints.get(index)?.as_ref()
}

/// A login the provider can refuse: an enabled subscription login with a
/// login to serve, from a source file ([`reloadable`]) or one imported
/// without a file (`provider.login.import`). Returns its base digest.
pub(crate) fn markable(loaded: &LoadedRegistry, index: usize) -> Option<&String> {
    let configured = loaded.config.credentials.get(index)?;
    if configured.stored_login() && loaded.credentials.get(index)?.enabled {
        return loaded.fingerprints.get(index)?.as_ref();
    }
    reloadable(loaded, index)
}

/// Records that the provider refused the lineage's login (`needs_reload`).
/// `seen_version` is the version the refusal was seen on; a report about a
/// version that is no longer the newest changes nothing, because the
/// credential was reloaded since. `None` means the newest. Returns whether
/// the credential is now marked.
pub async fn mark_needs_reload(
    pool: &sqlx::PgPool,
    loaded: &LoadedRegistry,
    credential: &aq_selection::ArtifactRef,
    revision: u64,
    (rejection, seen_version): (Rejection, Option<i64>),
    now_ms: i64,
) -> Result<bool, Error> {
    let Some(index) = loaded
        .credentials
        .iter()
        .position(|c| &c.profile == credential && c.revision == revision)
    else {
        return Ok(false);
    };
    let Some(base) = markable(loaded, index) else {
        return Ok(false);
    };
    let c = &loaded.credentials[index];
    let name = identity(&c.profile);
    let mut tx = pool.begin().await?;
    let lineage = lineage_locked(&mut tx, &name, revision, base).await?;
    if seen_version.is_some_and(|seen| seen != head_version(&lineage)) {
        return Ok(false);
    }
    mark_locked(
        &mut tx,
        &lineage,
        c,
        rejection,
        head_digest(&lineage),
        now_ms,
    )
    .await?;
    tx.commit().await?;
    Ok(true)
}

pub(crate) async fn mark_locked(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    lineage: &crate::Lineage,
    credential: &aq_selection::AuthorizedCredential,
    reason: Rejection,
    rejected_digest: &str,
    now_ms: i64,
) -> Result<(), Error> {
    sqlx::query("INSERT INTO credential_login_states(credential_identity,credential_revision,base_digest,state,reason,provider,account_reference,marked_at_ms,rejected_digest) VALUES($1,$2,$3,'needs_reload',$4,$5,$6,$7,$8) ON CONFLICT(credential_identity,credential_revision,base_digest) DO UPDATE SET reason=excluded.reason,marked_at_ms=excluded.marked_at_ms,rejected_digest=excluded.rejected_digest")
        .bind(&lineage.identity)
        .bind(lineage.revision as i64)
        .bind(&lineage.base)
        .bind(reason.code())
        .bind(&credential.provider)
        .bind(&credential.account_reference)
        .bind(now_ms)
        .bind(rejected_digest)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// A refused lineage must not keep issuing or renewing private login leases.
pub async fn unavailable(
    conn: &mut sqlx::PgConnection,
    lineage: &crate::Lineage,
) -> Result<bool, Error> {
    if !has_state_table(conn).await? {
        return Ok(false);
    }
    Ok(sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM credential_login_states WHERE credential_identity=$1 AND credential_revision=$2 AND base_digest=$3)")
        .bind(&lineage.identity).bind(lineage.revision as i64).bind(&lineage.base)
        .fetch_one(&mut *conn).await?)
}

async fn has_state_table(conn: &mut sqlx::PgConnection) -> Result<bool, Error> {
    Ok(
        sqlx::query_scalar("SELECT to_regclass('credential_login_states') IS NOT NULL")
            .fetch_one(&mut *conn)
            .await?,
    )
}

/// The configured credentials marked `needs_reload`, oldest mark first.
pub async fn needs_reload(
    conn: &mut sqlx::PgConnection,
    loaded: &LoadedRegistry,
) -> Result<Vec<NeedsReload>, Error> {
    // Frozen migration fixtures predate the login-state owner.
    if !has_state_table(conn).await? {
        return Ok(Vec::new());
    }
    let rows = sqlx::query("SELECT credential_identity,credential_revision,base_digest,reason,marked_at_ms FROM credential_login_states ORDER BY marked_at_ms,credential_identity LIMIT 64")
        .fetch_all(&mut *conn)
        .await?;
    let mut marked = Vec::new();
    for row in rows {
        let (name, revision, base): (String, i64, String) = (
            row.get("credential_identity"),
            row.get("credential_revision"),
            row.get("base_digest"),
        );
        let reason =
            Rejection::from_code(row.get::<String, _>("reason").as_str()).ok_or(Error::Store)?;
        let found = loaded.credentials.iter().enumerate().find(|(i, c)| {
            c.revision as i64 == revision
                && identity(&c.profile) == name
                && loaded.fingerprints.get(*i).and_then(Option::as_ref) == Some(&base)
        });
        if let Some((index, _)) = found {
            marked.push(NeedsReload {
                index,
                reason,
                marked_at_ms: row.get("marked_at_ms"),
            });
        }
    }
    Ok(marked)
}

/// What a reload did. `Reloaded` stored a newer login as `version`;
/// `Unchanged` found the source already stored (`version` is the newest).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Reloaded,
    Unchanged,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Report {
    pub status: Status,
    pub version: i64,
}

/// Why a reload was refused. The message names no path and no login byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ReloadError {
    #[error("no enabled subscription-login credential with a login file at that revision")]
    UnknownCredential,
    #[error("[intelligence] material_store is not configured")]
    NoStore,
    #[error("the login file is missing or is not an owner-only regular file")]
    SourceUnavailable,
    #[error("the login file is not a login of this credential's provider")]
    SourceInvalid,
    #[error("the login file holds no newer login than the stored one")]
    SourceNotNewer,
    #[error("provider login probe failed")]
    ProbeFailed,
    #[error("provider rejected the login; reload required")]
    NeedsReload(Rejection),
    #[error("login store failure")]
    Internal,
}
impl ReloadError {
    pub fn code(self) -> &'static str {
        match self {
            Self::UnknownCredential => "unknown_credential",
            Self::NoStore => "no_material_store",
            Self::SourceUnavailable => "source_unavailable",
            Self::SourceInvalid => "source_invalid",
            Self::SourceNotNewer => "source_not_newer",
            Self::ProbeFailed => "probe_failed",
            Self::NeedsReload(_) => "needs_reload",
            Self::Internal => "internal",
        }
    }
}
impl From<Error> for ReloadError {
    fn from(_: Error) -> Self {
        Self::Internal
    }
}

/// The stored login a source is compared with.
pub enum Stored<'a> {
    /// No version stored yet: only the startup fingerprint of the file.
    Base(&'a str),
    Head {
        digest: &'a str,
        bytes: &'a [u8],
    },
}

/// A login read from the source file: the login as stored (a Claude token
/// trimmed) and the digest of the file's bytes, which the startup
/// fingerprint is.
pub struct Source<'a> {
    pub login: &'a [u8],
    pub file_digest: &'a str,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    Unchanged,
    Adopt,
    Refuse(ReloadError),
}

/// Whether `source` replaces the stored login. A source equal to the stored
/// login is unchanged, unless the stored login is the one the provider
/// refused (`needs_reload`): then nothing was fixed. A Codex or Google source must be
/// the stored login of the same account refreshed later, or, when the stored
/// login was refused, any login of that account. A login with no stored
/// bytes to compare (only the startup fingerprint) is replaced by any
/// different one.
pub fn decide(provider: &str, stored: Stored<'_>, source: &Source<'_>, refused: bool) -> Decision {
    let same = match &stored {
        Stored::Base(base) => *base == source.file_digest,
        Stored::Head { digest, .. } => *digest == aq_admission::Digest::of(source.login).as_str(),
    };
    if same {
        return match refused {
            true => Decision::Refuse(ReloadError::SourceNotNewer),
            false => Decision::Unchanged,
        };
    }
    let (Stored::Head { bytes, .. }, true) = (
        &stored,
        matches!(provider, codex::PROVIDER | antigravity::PROVIDER),
    ) else {
        return Decision::Adopt;
    };
    let newer = match refused {
        true if provider == antigravity::PROVIDER => antigravity::same_account(bytes, source.login),
        false if provider == antigravity::PROVIDER => antigravity::refreshed(bytes, source.login),
        true => codex::same_account(bytes, source.login),
        false => codex::refreshed(bytes, source.login),
    };
    match newer {
        true => Decision::Adopt,
        false => Decision::Refuse(ReloadError::SourceNotNewer),
    }
}

/// A source login checked for its provider and, for a Claude token, trimmed.
fn checked(
    loaded: &LoadedRegistry,
    index: usize,
    bytes: Zeroizing<Vec<u8>>,
) -> Result<Zeroizing<Vec<u8>>, ReloadError> {
    let configured = &loaded.config.credentials[index];
    if is_claude_setup_token(configured) {
        return normalize_claude_token(bytes).map_err(|_| ReloadError::SourceInvalid);
    }
    if loaded.credentials[index].provider == codex::PROVIDER && codex::stamp(&bytes).is_none() {
        return Err(ReloadError::SourceInvalid);
    }
    if loaded.credentials[index].provider == antigravity::PROVIDER && !antigravity::valid(&bytes) {
        return Err(ReloadError::SourceInvalid);
    }
    Ok(bytes)
}

async fn read_source(path: std::path::PathBuf) -> Result<Zeroizing<Vec<u8>>, ReloadError> {
    tokio::task::spawn_blocking(move || read_protected_file(&path))
        .await
        .map_err(|_| ReloadError::Internal)?
        .ok()
        .flatten()
        .ok_or(ReloadError::SourceUnavailable)
}

/// Re-reads the configured login file of `credential` (`id@version`) at
/// `revision` and stores it as the newest version when it is newer than the
/// stored one ([`decide`]). The swap is one transaction under the lineage
/// lock: leases issued from older versions stop renewing, new leases serve
/// the reloaded login, and a `needs_reload` mark is cleared with it.
pub async fn reload(
    pool: &sqlx::PgPool,
    loaded: &LoadedRegistry,
    (credential, revision): (&str, u64),
    now_ms: i64,
) -> Result<Report, ReloadError> {
    let mut tx = pool.begin().await.map_err(Error::from)?;
    let result = reload_in(&mut tx, loaded, (credential, revision), now_ms).await;
    if result.is_ok() || matches!(result, Err(ReloadError::NeedsReload(_))) {
        tx.commit().await.map_err(Error::from)?;
    }
    result
}

/// Reload within the caller's transaction, so an operation receipt and its
/// credential swap commit together. Commit `NeedsReload` to retain the mark.
pub async fn reload_in(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    loaded: &LoadedRegistry,
    (credential, revision): (&str, u64),
    now_ms: i64,
) -> Result<Report, ReloadError> {
    let index = loaded
        .credentials
        .iter()
        .position(|c| c.revision == revision && identity(&c.profile) == credential)
        .ok_or(ReloadError::UnknownCredential)?;
    let base = reloadable(loaded, index).ok_or(ReloadError::UnknownCredential)?;
    let dir = loaded
        .config
        .material_store
        .clone()
        .ok_or(ReloadError::NoStore)?;
    let path = loaded.config.credentials[index]
        .secret_file
        .clone()
        .ok_or(ReloadError::UnknownCredential)?;
    // Serialize before reading: an older read must not overtake a newer reload.
    let lineage = lineage_locked(tx, credential, revision, base).await?;
    let file = read_source(path.clone()).await?;
    let file_digest = aq_admission::Digest::of(&file);
    let source = Arc::new(checked(loaded, index, file)?);
    let provider = loaded.credentials[index].provider.as_str();
    let rejection = sqlx::query_scalar::<_, Option<String>>("SELECT rejected_digest FROM credential_login_states WHERE credential_identity=$1 AND credential_revision=$2 AND base_digest=$3")
        .bind(credential)
        .bind(revision as i64)
        .bind(base)
        .fetch_optional(&mut **tx)
        .await
        .map_err(Error::from)?;
    let refused = rejection.is_some();
    if rejection.flatten().as_deref() == Some(file_digest.as_str()) {
        return Err(ReloadError::SourceNotNewer);
    }
    let stored_bytes = match head(&lineage) {
        Some(entry) => {
            let entry = crate::HeadSource::of(entry, &dir);
            let read = tokio::task::spawn_blocking(move || {
                store::read(&entry.dir, entry.revision_id, &entry.digest, entry.bytes)
            })
            .await
            .map_err(|_| ReloadError::Internal)?;
            Some(read.map_err(|_| ReloadError::Internal)?)
        }
        None => None,
    };
    let stored = match &stored_bytes {
        Some(bytes) => Stored::Head {
            digest: head_digest(&lineage),
            bytes: bytes.bytes(),
        },
        None => Stored::Base(base),
    };
    let seen = Source {
        login: &source,
        file_digest: file_digest.as_str(),
    };
    let decision = decide(provider, stored, &seen, refused);
    if let Decision::Refuse(error) = decision {
        return Err(error);
    }
    let checked = probe::validate(provider, &source).await;
    if let Err(error) = checked {
        if let ReloadError::NeedsReload(reason) = error {
            mark_locked(
                tx,
                &lineage,
                &loaded.credentials[index],
                reason,
                file_digest.as_str(),
                now_ms,
            )
            .await?;
        }
        return Err(error);
    }
    // A CLI rotation during the probe must be reread on the next call.
    if aq_admission::Digest::of(&read_source(path).await?) != file_digest {
        return Err(ReloadError::SourceNotNewer);
    }
    // Only a provider's acceptance is sign-in evidence, not a format check.
    let live = matches!(checked, Ok(probe::Checked::Live));
    match decision {
        Decision::Unchanged => {
            if live {
                record_validation(tx, &lineage, now_ms).await?;
            }
            Ok(Report {
                status: Status::Unchanged,
                version: head_version(&lineage),
            })
        }
        Decision::Refuse(error) => Err(error),
        Decision::Adopt => {
            let (version, _) = append_locked(
                tx,
                &dir,
                &lineage,
                NewRevision {
                    origin: Origin::Operator,
                    lease_id: None,
                    bytes: source,
                    now_ms,
                },
            )
            .await?;
            // After the append, which resets the evidence of an older login.
            if live {
                record_validation(tx, &lineage, now_ms).await?;
            }
            Ok(Report {
                status: Status::Reloaded,
                version,
            })
        }
    }
}

/// Records that the provider accepted the lineage's newest login at `now_ms`
/// (sign-in evidence; see [`crate::sign_in`]). The caller holds the lineage
/// lock. An older observation never replaces a newer one.
pub(crate) async fn record_validation(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    lineage: &crate::Lineage,
    now_ms: i64,
) -> Result<(), Error> {
    sqlx::query(
        "INSERT INTO credential_login_validations
         (credential_identity,credential_revision,base_digest,validated_at_ms)
         VALUES($1,$2,$3,$4)
         ON CONFLICT (credential_identity) DO UPDATE
         SET credential_revision=excluded.credential_revision,base_digest=excluded.base_digest,
             validated_at_ms=excluded.validated_at_ms
         WHERE credential_login_validations.credential_revision < excluded.credential_revision
            OR (credential_login_validations.credential_revision = excluded.credential_revision
                AND credential_login_validations.validated_at_ms < excluded.validated_at_ms)",
    )
    .bind(&lineage.identity)
    .bind(lineage.revision as i64)
    .bind(&lineage.base)
    .bind(now_ms)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// [`reload`] for every configured Codex or Google login that has a source, as the
/// server's timer does: a source the owner's CLI refreshed is stored before a
/// lease can serve the stale copy. A Claude token does not rotate, so it is
/// only ever reloaded on request. A credential whose reload is refused (no
/// newer login, unreadable file) is left as it is. Returns how many were
/// reloaded.
pub async fn sync_sources(pool: &sqlx::PgPool, loaded: &LoadedRegistry, now_ms: i64) -> usize {
    let mut reloaded = 0;
    for (index, credential) in loaded.credentials.iter().enumerate() {
        if reloadable(loaded, index).is_none()
            || !matches!(
                credential.provider.as_str(),
                codex::PROVIDER | antigravity::PROVIDER
            )
        {
            continue;
        }
        let name = identity(&credential.profile);
        let outcome = reload(pool, loaded, (&name, credential.revision), now_ms).await;
        if matches!(
            outcome,
            Ok(Report {
                status: Status::Reloaded,
                ..
            })
        ) {
            reloaded += 1;
        }
    }
    reloaded
}

/// Writes a login a node refreshed back to the credential's source file, so
/// the CLI that owns the file keeps a refresh token the provider still
/// accepts. Compare-and-swap: only when the file still holds `previous` (the
/// stored login the refresh was based on, or the startup fingerprint when no
/// version was stored); a file someone else rotated is left alone and
/// [`reload`] adopts it. Atomic (owner-only temporary file renamed over the
/// file) and best effort: an unwritable directory changes nothing.
pub fn publish_to_source(
    loaded: &LoadedRegistry,
    index: usize,
    previous_digest: &str,
    login: &[u8],
) -> bool {
    let Some(path) = loaded
        .config
        .credentials
        .get(index)
        .and_then(|c| c.secret_file.as_deref())
    else {
        return false;
    };
    if reloadable(loaded, index).is_none()
        || !matches!(
            loaded.credentials[index].provider.as_str(),
            codex::PROVIDER | antigravity::PROVIDER
        )
    {
        return false;
    }
    replace_if_unchanged(path, previous_digest, login).unwrap_or(false)
}

/// [`publish_to_source`] off the async threads. A failure, like an
/// unwritable source, changes nothing and is not reported.
pub async fn publish_refresh(
    loaded: Arc<LoadedRegistry>,
    index: usize,
    previous_digest: String,
    login: Arc<Zeroizing<Vec<u8>>>,
) -> bool {
    tokio::task::spawn_blocking(move || publish_to_source(&loaded, index, &previous_digest, &login))
        .await
        .unwrap_or(false)
}

fn replace_if_unchanged(path: &Path, previous_digest: &str, login: &[u8]) -> std::io::Result<bool> {
    use nix::fcntl::{Flock, FlockArg};
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let directory = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
    // The lock the supervisor host takes around its own copies of a login.
    let directory = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_CLOEXEC)
        .open(directory)?;
    let Ok(_lock) = Flock::lock(directory, FlockArg::LockExclusiveNonblock) else {
        return Ok(false);
    };
    let Ok(Some(current)) = read_protected_file(path) else {
        return Ok(false);
    };
    if aq_admission::Digest::of(&current).as_str() != previous_digest {
        return Ok(false);
    }
    let temporary = path.with_extension(format!("refresh-{}", uuid::Uuid::new_v4()));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)
        .and_then(|mut file| file.write_all(login).and_then(|()| file.sync_all()))
        .and_then(|()| std::fs::rename(&temporary, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written.map(|()| true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn login(account: &str, refresh: &str, at: &str) -> Vec<u8> {
        serde_json::json!({"auth_mode":"chatgpt","last_refresh":at,
            "tokens":{"id_token":"i","access_token":"a","refresh_token":refresh,"account_id":account}})
        .to_string()
        .into_bytes()
    }
    fn file(bytes: &[u8]) -> Source<'_> {
        let digest = aq_admission::Digest::of(bytes);
        Source {
            login: bytes,
            // Leaked for the test's lifetime: a few bytes per call.
            file_digest: Box::leak(digest.as_str().to_owned().into_boxed_str()),
        }
    }
    fn head<'a>(bytes: &'a [u8], digest: &'a str) -> Stored<'a> {
        Stored::Head { digest, bytes }
    }

    #[test]
    fn provider_refusals_are_typed_and_other_text_is_not() {
        for text in [
            "refresh token was already used",
            "Error: {\"error\":\"refresh_token_reused\"}",
        ] {
            assert_eq!(classify(text), Some(Rejection::RefreshTokenReused));
        }
        assert_eq!(
            classify("{\"error\":\"invalid_grant\"}"),
            Some(Rejection::InvalidGrant)
        );
        assert_eq!(classify("usage limit reached"), None);
        assert_eq!(Rejection::InvalidGrant.code(), "invalid_grant");
    }

    #[test]
    fn google_source_rotations_are_newest_wins_and_account_scoped() {
        let stored = serde_json::json!({"token": {"access_token": "access", "token_type": "Bearer",
            "refresh_token": "refresh", "expiry": "2026-12-10T04:00:00Z", "expires_in": 3599},
            "auth_method": "consumer", "id_token_email": "owner@example.com"});
        let mut newer = stored.clone();
        newer["token"]["expiry"] = serde_json::json!("2026-12-10T05:00:00Z");
        newer["token"]["refresh_token"] = serde_json::json!("rotated");
        let old = serde_json::to_vec(&stored).unwrap();
        let digest = aq_admission::Digest::of(&old);
        let at = |value: &serde_json::Value, refused| {
            decide(
                antigravity::PROVIDER,
                head(&old, digest.as_str()),
                &file(&serde_json::to_vec(value).unwrap()),
                refused,
            )
        };
        assert_eq!(at(&newer, false), Decision::Adopt);
        assert_eq!(at(&stored, false), Decision::Unchanged);
        let mut older = newer.clone();
        older["token"]["expiry"] = serde_json::json!("2026-12-10T03:00:00Z");
        assert_eq!(
            at(&older, false),
            Decision::Refuse(ReloadError::SourceNotNewer)
        );
        assert_eq!(at(&older, true), Decision::Adopt);
        newer["id_token_email"] = serde_json::json!("other@example.com");
        assert_eq!(
            at(&newer, false),
            Decision::Refuse(ReloadError::SourceNotNewer)
        );
        assert_eq!(
            at(&newer, true),
            Decision::Refuse(ReloadError::SourceNotNewer)
        );
    }

    #[test]
    fn a_source_the_cli_refreshed_replaces_the_stored_login() {
        let stored = login("acct", "r1", "2026-12-05T07:00:00Z");
        let digest = aq_admission::Digest::of(&stored);
        let cli = login("acct", "r2", "2026-12-05T08:00:00Z");
        let at = |bytes: &[u8], refused| {
            decide(
                codex::PROVIDER,
                head(&stored, digest.as_str()),
                &file(bytes),
                refused,
            )
        };
        assert_eq!(at(&cli, false), Decision::Adopt);
        assert_eq!(at(&stored, false), Decision::Unchanged);
        // An older source never replaces what a node refreshed since.
        let older = login("acct", "r0", "2026-12-05T06:00:00Z");
        assert_eq!(
            at(&older, false),
            Decision::Refuse(ReloadError::SourceNotNewer)
        );
        // Another account is never adopted.
        let other = login("other", "r9", "2026-12-06T00:00:00Z");
        assert_eq!(
            at(&other, false),
            Decision::Refuse(ReloadError::SourceNotNewer)
        );
    }

    #[test]
    fn a_refused_login_is_replaced_by_any_different_login_of_its_account() {
        let stored = login("acct", "r1", "2026-12-05T07:00:00Z");
        let digest = aq_admission::Digest::of(&stored);
        let at = |bytes: &[u8]| {
            decide(
                codex::PROVIDER,
                head(&stored, digest.as_str()),
                &file(bytes),
                true,
            )
        };
        // Nothing was fixed when the source still holds the refused login.
        assert_eq!(at(&stored), Decision::Refuse(ReloadError::SourceNotNewer));
        let relogin = login("acct", "r5", "2026-12-05T06:00:00Z");
        assert_eq!(at(&relogin), Decision::Adopt);
        let other = login("other", "r5", "2026-12-06T00:00:00Z");
        assert_eq!(at(&other), Decision::Refuse(ReloadError::SourceNotNewer));
    }

    #[test]
    fn without_a_stored_version_any_different_source_is_adopted() {
        let startup = login("acct", "r1", "2026-12-05T07:00:00Z");
        let base = aq_admission::Digest::of(&startup);
        let at = |bytes: &[u8]| {
            decide(
                codex::PROVIDER,
                Stored::Base(base.as_str()),
                &file(bytes),
                false,
            )
        };
        assert_eq!(at(&startup), Decision::Unchanged);
        assert_eq!(
            at(&login("acct", "r2", "2026-12-05T08:00:00Z")),
            Decision::Adopt
        );
        // A Claude token does not rotate: a different one is the new one.
        let claude = decide("anthropic", head(b"old", "x"), &file(b"new"), false);
        assert_eq!(claude, Decision::Adopt);
        // A trimmed Claude token is compared as the file it came from.
        let raw = aq_admission::Digest::of(b"sk-token\n");
        let trimmed = Source {
            login: b"sk-token",
            file_digest: raw.as_str(),
        };
        let same = decide("anthropic", Stored::Base(raw.as_str()), &trimmed, false);
        assert_eq!(same, Decision::Unchanged);
    }

    #[test]
    fn publishing_is_compare_and_swap_atomic_and_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        let (before, after) = (
            login("acct", "r1", "2026-12-05T07:00:00Z"),
            login("acct", "r2", "2026-12-05T08:00:00Z"),
        );
        std::fs::write(&path, &before).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let previous = aq_admission::Digest::of(&before);
        // The CLI rotated the file meanwhile: the node's login is not written.
        let rotated = login("acct", "r3", "2026-12-05T07:30:00Z");
        std::fs::write(&path, &rotated).unwrap();
        assert!(!replace_if_unchanged(&path, previous.as_str(), &after).unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), rotated);
        // Still the stored login: replaced, owner-only, no temporary left.
        std::fs::write(&path, &before).unwrap();
        assert!(replace_if_unchanged(&path, previous.as_str(), &after).unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), after);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
