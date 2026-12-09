//! Validation for the worker's versioned OpenCode ChatGPT auth.json.
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Auth {
    openai: OpenAi,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OpenAi {
    #[serde(rename = "type")]
    kind: String,
    access: String,
    refresh: String,
    account_id: String,
    expires: i64,
    #[serde(rename = "enterpriseUrl")]
    _enterprise_url: Option<()>,
}

fn stamp(bytes: &[u8]) -> Option<(String, i64)> {
    if bytes.len() > crate::store::MAX_BYTES {
        return None;
    }
    let auth = serde_json::from_slice::<Auth>(bytes).ok()?.openai;
    let valid_field = |value: &str| {
        (1..=16_384).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_graphic())
    };
    (auth.kind == "oauth"
        && valid_field(&auth.access)
        && valid_field(&auth.refresh)
        && valid_field(&auth.account_id)
        && auth.expires > 0
        && chrono::DateTime::from_timestamp_millis(auth.expires).is_some())
    .then_some((auth.account_id, auth.expires))
}

pub fn valid(bytes: &[u8]) -> bool {
    stamp(bytes).is_some()
}

/// The new login must belong to the same account and advance its expiry.
pub fn refreshed(stored: &[u8], new: &[u8]) -> bool {
    matches!((stamp(stored), stamp(new)), (Some((a, old)), Some((b, new))) if a == b && new > old)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn login() -> Value {
        json!({"openai": {
            "type": "oauth", "access": "fixture-access", "refresh": "fixture-refresh",
            "accountId": "fixture-account", "expires": 1_800_000_000_000_i64,
        }})
    }

    #[test]
    fn requires_the_bounded_oauth_shape_and_account_id() {
        let good = login();
        assert!(valid(good.to_string().as_bytes()));
        let mut with_null = good.clone();
        with_null["openai"]["enterpriseUrl"] = Value::Null;
        assert!(valid(with_null.to_string().as_bytes()));

        let mut no_account = good.clone();
        no_account["openai"]
            .as_object_mut()
            .unwrap()
            .remove("accountId");
        assert!(!valid(no_account.to_string().as_bytes()));
        for (field, value) in [
            ("type", json!("api")),
            ("access", json!("")),
            ("refresh", json!("x".repeat(16_385))),
            ("accountId", json!("account with spaces")),
            ("expires", json!(0)),
            ("expires", json!(i64::MAX)),
            ("enterpriseUrl", json!("https://example.invalid")),
            ("unexpected", json!(true)),
        ] {
            let mut bad = good.clone();
            bad["openai"][field] = value;
            assert!(!valid(bad.to_string().as_bytes()), "{field}");
        }
        let mut extra_provider = good.clone();
        extra_provider["extra"] = json!({});
        assert!(!valid(extra_provider.to_string().as_bytes()));
        let mut padded = good.to_string().into_bytes();
        padded.resize(crate::store::MAX_BYTES + 1, b' ');
        assert!(!valid(&padded));
    }

    #[test]
    fn refresh_must_advance_expiry_on_the_same_account() {
        let mut new = login();
        let stored = new.to_string();
        assert!(!refreshed(stored.as_bytes(), stored.as_bytes()));
        new["openai"]["expires"] = json!(1_800_000_000_001_i64);
        assert!(refreshed(stored.as_bytes(), new.to_string().as_bytes()));
        new["openai"]["accountId"] = json!("different-account");
        assert!(!refreshed(stored.as_bytes(), new.to_string().as_bytes()));
    }
}
