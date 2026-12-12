//! C5b operator import/replace of a subscription login (`~/.codex/auth.json`,
//! or a Claude long-lived token file). The bytes become the newest stored
//! version of the credential's login, which always wins over node
//! write-backs. Nothing here prints, logs or returns the login bytes.
use crate::operator::{OperatorUpload, operator_replace};
use crate::store::MAX_BYTES;
use anyhow::{Context, bail};
use std::{fs::OpenOptions, io::Read, os::unix::fs::OpenOptionsExt, path::Path, sync::Arc};
use zeroize::Zeroizing;

/// Reads a regular file (symlinks refused) of 1..=64 KiB. The format is checked
/// per credential by `import`: a Claude token is plain text, a Codex login is JSON.
pub fn read_source(source: &Path) -> anyhow::Result<Zeroizing<Vec<u8>>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK | nix::libc::O_CLOEXEC)
        .open(source)
        .context("cannot open the login file (symlinks are refused)")?;
    if !file.metadata()?.is_file() {
        bail!("the login file must be a regular file");
    }
    let mut bytes = Zeroizing::new(Vec::new());
    file.take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .context("cannot read the login file")?;
    if bytes.is_empty() || bytes.len() > MAX_BYTES {
        bail!("the login file must be 1..={MAX_BYTES} bytes");
    }
    Ok(bytes)
}

/// Whether a configured credential is a Claude subscription login (the
/// `claude setup-token` value), the only shape whose CR/LF is trimmed. API
/// keys and other providers are delivered byte-exact (AQ review nit).
pub use aq_intelligence_config::material::{is_claude_setup_token, normalize_claude_token};

/// The configured credential revision receiving an operator-supplied login file.
pub struct LoginFile<'a> {
    pub credential: &'a str,
    pub revision: u64,
    pub source: &'a Path,
}
/// Stores `source` as the newest version of the configured subscription login
/// `credential` (`id@version`) at `revision`; returns that version.
pub async fn import(
    pool: &sqlx::PgPool,
    loaded: &aq_intelligence_config::LoadedRegistry,
    file: LoginFile<'_>,
    now_ms: i64,
) -> anyhow::Result<i64> {
    let LoginFile {
        credential,
        revision,
        source,
    } = file;
    let index = loaded
        .credentials
        .iter()
        .position(|c| c.revision == revision && crate::identity(&c.profile) == credential)
        .with_context(|| format!("no configured credential {credential} at revision {revision}"))?;
    let configured = &loaded.credentials[index];
    let profile = configured.profile.clone();
    let bytes = read_source(source)?;
    let bytes = Arc::new(validate(loaded, index, bytes)?);
    Ok(operator_replace(
        pool,
        loaded,
        OperatorUpload {
            profile: &profile,
            revision,
            bytes,
            now_ms,
        },
    )
    .await?)
}

/// Shared fixed format errors for file and API imports.
pub fn validate(
    loaded: &aq_intelligence_config::LoadedRegistry,
    index: usize,
    bytes: Zeroizing<Vec<u8>>,
) -> anyhow::Result<Zeroizing<Vec<u8>>> {
    let configured = &loaded.credentials[index];
    let setup_token = loaded
        .config
        .credentials
        .get(index)
        .is_some_and(is_claude_setup_token);
    // Every later write-back is compared with this login, so it must be one.
    if configured.provider == crate::codex::PROVIDER && crate::codex::stamp(&bytes).is_none() {
        bail!(
            "the file is not a Codex ChatGPT login (the auth.json that `codex login` writes); an API-key login is refused"
        );
    }
    if configured.provider == crate::antigravity::PROVIDER && !crate::antigravity::valid(&bytes) {
        bail!(
            "the file is not an Antigravity consumer login with a refresh token and RFC 3339 expiry"
        );
    }
    Ok(if setup_token {
        normalize_claude_token(bytes)?
    } else {
        bytes
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn source_must_be_a_small_regular_file() {
        let root = tempfile::tempdir().unwrap();
        let token = root.path().join("token");
        let login = ["sk", "ant", "oat01", "SECRET"].join("-");
        std::fs::write(&token, login.as_bytes()).unwrap();
        assert_eq!(&**read_source(&token).unwrap(), login.as_bytes());
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&token, &link).unwrap();
        assert!(read_source(&link).is_err());
        std::fs::write(&token, b"").unwrap();
        assert!(read_source(&token).is_err());
        std::fs::write(&token, vec![b'x'; MAX_BYTES + 1]).unwrap();
        let big = read_source(&token).unwrap_err();
        assert!(!format!("{big:#}").contains("xxx"));
        assert!(read_source(root.path()).is_err());
    }
    #[test]
    fn only_claude_subscription_logins_are_trimmed() {
        let config = |kind: &str, provider: &str| -> aq_intelligence_config::CredentialConfig {
            serde_json::from_value(serde_json::json!({
                "kind": kind,
                "credential": {"profile": {"id": "p", "version": "1", "digest": "a".repeat(64)},
                    "provider": provider, "account_reference": "a", "endpoint_reference": "e",
                    "revision": 1, "enabled": true, "provisionable": false},
                "allowed_node_ids": [], "secret_file": null}))
            .unwrap()
        };
        assert!(is_claude_setup_token(&config(
            "subscription-login",
            "anthropic"
        )));
        assert!(!is_claude_setup_token(&config("api-key", "anthropic")));
        assert!(!is_claude_setup_token(&config(
            "subscription-login",
            "openai"
        )));
    }
    #[test]
    fn claude_token_trailing_newline_is_trimmed_and_other_shapes_refused() {
        let login = ["sk", "ant", "oat01", "SECRET"].join("-");
        let ok =
            normalize_claude_token(Zeroizing::new(format!("{login}\r\n").into_bytes())).unwrap();
        assert_eq!(&**ok, login.as_bytes());
        for bad in [&b"\n"[..], b"sk-ant two\n", b"line1\nline2\n"] {
            let error = normalize_claude_token(Zeroizing::new(bad.to_vec())).unwrap_err();
            assert!(!format!("{error:#}").contains("sk-ant"));
        }
    }
    #[test]
    fn api_and_file_imports_share_fixed_provider_format_errors() {
        let registry = |provider: &str| {
            serde_json::from_value::<aq_intelligence_config::IntelligenceConfig>(serde_json::json!({
                "revision": 1, "credentials": [{"kind": "subscription-login",
                    "credential": {"profile": {"id": "p", "version": "1", "digest": "a".repeat(64)},
                        "provider": provider, "account_reference": "a", "endpoint_reference": "e",
                        "revision": 1, "enabled": true, "provisionable": false},
                    "allowed_node_ids": [], "secret_file": null}], "qualified_harnesses": []
            })).unwrap().load().unwrap()
        };
        let login =
            serde_json::json!({"auth_method": "consumer", "id_token_email": "owner@example.com",
            "token": {"access_token": "access", "refresh_token": "refresh", "token_type": "Bearer",
                "expiry": "2026-12-12T12:00:00Z", "expires_in": 3600}})
            .to_string()
            .into_bytes();
        assert_eq!(
            &*validate(&registry("google"), 0, Zeroizing::new(login.clone())).unwrap(),
            &login
        );
        for provider in ["google", "openai"] {
            let error = validate(
                &registry(provider),
                0,
                Zeroizing::new(b"malformed-private-input".to_vec()),
            )
            .unwrap_err()
            .to_string();
            assert!(!error.contains("malformed-private-input"));
            assert!(error.starts_with("the file is not a"));
        }
    }
}
