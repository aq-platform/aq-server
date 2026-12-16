//! File-backed Codex logins. Keep the CLI's document intact for staging,
//! compare-and-swap, recovery and redaction. Only validation uses a projection.
use anyhow::{Result, ensure};
use aq_session_host::PrivateLaunchInput;
use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};
use zeroize::Zeroizing;

// Public Codex CLI defaults from login/src/auth/manager.rs and login/src/server.rs.
const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const ISSUER: &str = "https://auth.openai.com";

// Use named fields to reject duplicates before removing the new metadata.
// Borrow the legacy values verbatim, including their types. The pinned
// session-host validator remains authoritative for every one of them.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Login<'a> {
    #[serde(borrow)]
    auth_mode: &'a RawValue,
    #[serde(rename = "OPENAI_API_KEY")]
    api_key: Option<&'a RawValue>,
    #[serde(deserialize_with = "object")]
    tokens: Tokens<'a>,
    last_refresh: Option<&'a RawValue>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Tokens<'a> {
    #[serde(borrow)]
    id_token: &'a RawValue,
    access_token: &'a RawValue,
    refresh_token: &'a RawValue,
    account_id: &'a RawValue,
    #[serde(default, skip_serializing, deserialize_with = "owner_id")]
    login_owner_id: Option<&'a str>,
    #[serde(default, skip_serializing, deserialize_with = "object")]
    oauth_provenance: Option<Provenance<'a>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Provenance<'a> {
    issuer: &'a str,
    client_id: &'a str,
}

// A missing field denotes a legacy login. Explicit null is invalid.
fn owner_id<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<&'de str>, D::Error> {
    <&str>::deserialize(d).map(Some)
}

// Serde also accepts positional arrays for structs. The CLI writes objects.
fn object<'de, T: Deserialize<'de>, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<T, D::Error> {
    use serde::de::Error;
    let raw = <&RawValue>::deserialize(d)?.get();
    if !raw.starts_with('{') {
        return Err(D::Error::custom("expected a login object"));
    }
    serde_json::from_str(raw).map_err(D::Error::custom)
}

pub(super) fn validate(bytes: &[u8]) -> Result<()> {
    ensure!(bytes.len() <= 65536, "Codex login JSON byte bound");
    ensure!(
        bytes.trim_ascii_start().starts_with(b"{"),
        "expected a login object"
    );
    let validate = PrivateLaunchInput::validate_chatgpt_auth_json;
    let login: Login<'_> = serde_json::from_slice(bytes)
        .map_err(|_| anyhow::anyhow!("unsupported private Codex login JSON"))?;
    let (owner, provenance) = match (login.tokens.login_owner_id, &login.tokens.oauth_provenance) {
        (None, None) => return validate(bytes),
        (Some(owner), Some(provenance)) => (owner, provenance),
        _ => anyhow::bail!("incomplete private Codex login metadata"),
    };
    ensure!(
        owner.len() == 43
            && owner
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            && provenance.issuer == ISSUER
            && provenance.client_id == CLIENT_ID,
        "unsupported private Codex login metadata"
    );
    let mut legacy = Zeroizing::new(Vec::with_capacity(bytes.len()));
    serde_json::to_writer(&mut *legacy, &login)?;
    validate(&legacy)
}

// The owner identifies one completed login. A token refresh preserves it.
// Legacy files have only the account ID until the CLI supplies an owner.
pub(super) fn same_login(before: &Value, after: &Value) -> bool {
    let before = &before["tokens"];
    let after = &after["tokens"];
    before["account_id"] == after["account_id"]
        && (before["login_owner_id"].is_null()
            || before["login_owner_id"] == after["login_owner_id"])
}

#[cfg(test)]
mod tests;
