//! Antigravity consumer OAuth login. Errors expose no token or parser input.
use chrono::{DateTime, FixedOffset};
use serde::Deserialize;

pub const PROVIDER: &str = "google";

#[derive(Deserialize)]
struct Token {
    access_token: String,
    token_type: String,
    refresh_token: String,
    expiry: DateTime<FixedOffset>,
    expires_in: u64,
}
#[derive(Deserialize)]
struct Login {
    token: Token,
    auth_method: String,
    id_token_email: String,
}
fn login(bytes: &[u8]) -> Option<Login> {
    let login: Login = serde_json::from_slice(bytes).ok()?;
    (login.auth_method == "consumer"
        && login.token.token_type == "Bearer"
        && !login.token.access_token.trim().is_empty()
        && !login.token.refresh_token.trim().is_empty()
        && login.token.expires_in > 0
        && !login.id_token_email.trim().is_empty())
    .then_some(login)
}
/// An expired access token is usable through the required refresh token. The
/// file records no refresh-token expiry; its validity is checked by the CLI.
pub fn valid(bytes: &[u8]) -> bool {
    login(bytes).is_some()
}
pub fn same_account(stored: &[u8], new: &[u8]) -> bool {
    matches!((login(stored), login(new)), (Some(a), Some(b))
        if a.id_token_email == b.id_token_email)
}
/// Expiry is the only refresh timestamp in this format. Refresh tokens may
/// rotate; compare account and expiry, never require token equality.
pub fn refreshed(stored: &[u8], new: &[u8]) -> bool {
    matches!((login(stored), login(new)), (Some(a), Some(b))
        if a.id_token_email == b.id_token_email && b.token.expiry > a.token.expiry)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn file() -> serde_json::Value {
        serde_json::json!({"token": {"access_token": "access", "token_type": "Bearer",
            "refresh_token": "refresh", "expiry": "2026-12-10T04:00:00+00:00", "expires_in": 3599},
            "auth_method": "consumer", "id_token_email": "owner@example.com"})
    }
    fn bytes(v: &serde_json::Value) -> Vec<u8> {
        serde_json::to_vec(v).unwrap()
    }
    #[test]
    fn shape_requires_a_refreshable_consumer_login() {
        let good = file();
        assert!(valid(&bytes(&good)));
        for field in ["auth_method", "id_token_email", "token"] {
            let mut bad = good.clone();
            bad.as_object_mut().unwrap().remove(field);
            assert!(!valid(&bytes(&bad)), "{field}");
        }
        for field in [
            "access_token",
            "refresh_token",
            "token_type",
            "expiry",
            "expires_in",
        ] {
            let mut bad = good.clone();
            bad["token"].as_object_mut().unwrap().remove(field);
            assert!(!valid(&bytes(&bad)), "{field}");
        }
        for (field, value) in [
            ("refresh_token", serde_json::json!("")),
            ("token_type", serde_json::json!("Basic")),
            ("expiry", serde_json::json!("invalid")),
            ("expires_in", serde_json::json!(0)),
        ] {
            let mut bad = good.clone();
            bad["token"][field] = value;
            assert!(!valid(&bytes(&bad)));
        }
        let mut bad = good.clone();
        bad["auth_method"] = serde_json::json!("adc");
        assert!(!valid(&bytes(&bad)));
        assert!(!valid(b"malformed"));
        // An expired access token can still be refreshed.
        let mut expired = good;
        expired["token"]["expiry"] = serde_json::json!("2000-01-01T00:00:00Z");
        assert!(valid(&bytes(&expired)));
    }
    #[test]
    fn rotation_requires_same_account_and_later_expiry() {
        let old = file();
        let mut new = old.clone();
        assert!(!refreshed(&bytes(&old), &bytes(&new)));
        new["token"]["expiry"] = serde_json::json!("2026-12-10T06:00:00+01:00");
        new["token"]["refresh_token"] = serde_json::json!("rotated");
        assert!(refreshed(&bytes(&old), &bytes(&new)));
        assert!(!refreshed(&bytes(&new), &bytes(&old)));
        assert!(same_account(&bytes(&old), &bytes(&new)));
        new["id_token_email"] = serde_json::json!("other@example.com");
        assert!(!refreshed(&bytes(&old), &bytes(&new)));
        assert!(!same_account(&bytes(&old), &bytes(&new)));
    }
}
