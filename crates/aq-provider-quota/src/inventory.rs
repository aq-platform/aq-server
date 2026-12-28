//! Sanitized startup inventory; no authentication or readiness claims.
use super::Account;
use aq_selection::AuthorizedCredential;
use serde::Serialize;
use std::collections::BTreeMap;
/// `-2` added each account's `profiles` (per-profile `needs_reload` state);
/// `-3` added `sign_in` to each account and profile and the top-level
/// `sign_in_fresh_for_ms`. Every older field is unchanged, so a `-1` or `-2`
/// reader keeps working.
pub const CONTRACT: &str = "human-provider-accounts-3";
#[derive(Debug, Serialize)]
pub struct Accounts {
    pub schema_version: u32,
    pub contract: &'static str,
    pub source: &'static str,
    pub server_time_ms: u64,
    /// How long acceptance evidence counts as `verified` (each `sign_in`
    /// also carries its own `fresh_until_ms`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sign_in_fresh_for_ms: Option<u64>,
    pub revision: Option<u64>,
    pub accounts: Vec<Account>,
}
/// Sets the sign-in state of one credential profile (`credential` is
/// `id@version`, at `revision`). A profile that is not in the inventory is
/// left out. Call [`summarize_sign_in`] after the last profile.
pub fn set_sign_in(
    accounts: &mut Accounts,
    (provider, account_reference): (&str, &str),
    (credential, revision): (&str, u64),
    sign_in: super::SignIn,
) {
    let profile = accounts
        .accounts
        .iter_mut()
        .filter(|a| a.provider == provider && a.account_reference == account_reference)
        .flat_map(|a| a.profiles.iter_mut())
        .find(|p| p.credential == credential && p.revision == revision);
    if let Some(profile) = profile {
        profile.sign_in = Some(sign_in);
    }
}
/// Each account's `sign_in` from its enabled profiles (all of them when none
/// is enabled): the first `needs_reload`, else the `verified` one with the
/// newest evidence, else the first profile's `unknown`.
pub fn summarize_sign_in(accounts: &mut Accounts) {
    for account in &mut accounts.accounts {
        let enabled: Vec<_> = account.profiles.iter().filter(|p| p.enabled).collect();
        let profiles = if enabled.is_empty() {
            account.profiles.iter().collect()
        } else {
            enabled
        };
        let states: Vec<super::SignIn> = profiles.iter().filter_map(|p| p.sign_in).collect();
        account.sign_in = states
            .iter()
            .find(|s| s.state == "needs_reload")
            .or_else(|| {
                (states.iter())
                    .filter(|s| s.state == "verified")
                    .max_by_key(|s| s.evidence_at_ms)
            })
            .or(states.first())
            .copied();
    }
}
/// Marks one credential profile (`credential` is `id@version`, at
/// `revision`) as needing a reload, and its account with it: neither is
/// provisionable until then. `reason` is `refresh_token_reused` or
/// `invalid_grant`. A profile that is not in the inventory is left out.
pub fn mark_needs_reload(
    accounts: &mut Accounts,
    (provider, account_reference): (&str, &str),
    (credential, revision): (&str, u64),
    (reason, since_ms): (&'static str, u64),
) {
    let found = accounts
        .accounts
        .iter_mut()
        .find(|a| a.provider == provider && a.account_reference == account_reference);
    let Some(account) = found else {
        return;
    };
    let Some(profile) = account
        .profiles
        .iter_mut()
        .find(|p| p.credential == credential && p.revision == revision)
    else {
        return;
    };
    profile.provisionable = false;
    profile.needs_reload = true;
    profile.rejection = Some(super::Rejection { reason, since_ms });
    account.provisionable = false;
    account.login_state = Some(super::LoginState {
        state: "needs_reload",
        reason,
        since_ms,
    });
}
pub fn project(
    revision: Option<u64>,
    credentials: &[AuthorizedCredential],
    server_time_ms: u64,
) -> Accounts {
    let mut accounts = BTreeMap::<(&str, &str), Account>::new();
    {
        // Startup validation bounds this snapshot to 32 credential profiles.
        for credential in credentials {
            let account = accounts
                .entry((&credential.provider, &credential.account_reference))
                .or_insert_with(|| Account {
                    provider: credential.provider.clone(),
                    account_reference: credential.account_reference.clone(),
                    enabled: false,
                    provisionable: false,
                    credential_profiles: 0,
                    login_state: None,
                    profiles: Vec::new(),
                    sign_in: None,
                });
            account.enabled |= credential.enabled;
            account.provisionable |= credential.enabled && credential.provisionable;
            account.credential_profiles += 1;
            let (id, version) = (
                credential.profile.id.as_str(),
                credential.profile.version.as_str(),
            );
            account.profiles.push(super::CredentialProfile {
                credential: format!("{id}@{version}"),
                id: id.to_owned(),
                version: version.to_owned(),
                revision: credential.revision,
                enabled: credential.enabled,
                provisionable: credential.enabled && credential.provisionable,
                needs_reload: false,
                rejection: None,
                sign_in: None,
            });
        }
    }
    Accounts {
        schema_version: 3,
        contract: CONTRACT,
        source: "startup_configuration",
        server_time_ms,
        sign_in_fresh_for_ms: None,
        revision,
        accounts: accounts.into_values().collect(),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use aq_selection::{ArtifactRef, AuthorizedCredential, Text};
    use serde_json::Value;

    fn credential(
        provider: &str,
        account: &str,
        enabled: bool,
        provisionable: bool,
    ) -> AuthorizedCredential {
        AuthorizedCredential {
            kind: Default::default(),
            profile: ArtifactRef {
                id: Text::new("profile").unwrap(),
                version: Text::new("1").unwrap(),
                digest: aq_selection::Digest::of(b"public metadata"),
            },
            provider: provider.into(),
            account_reference: account.into(),
            endpoint_reference: "private-logical-endpoint-not-exported".into(),
            revision: 1,
            enabled,
            provisionable,
            material_owner: None,
            allowed_backends: aq_selection::default_allowed_backends(),
        }
    }
    fn profile(enabled: bool, provisionable: bool) -> crate::CredentialProfile {
        crate::CredentialProfile {
            credential: "profile@1".into(),
            id: "profile".into(),
            version: "1".into(),
            revision: 1,
            enabled,
            provisionable: enabled && provisionable,
            needs_reload: false,
            rejection: None,
            sign_in: None,
        }
    }
    #[test]
    fn absent_configuration_is_explicit_empty_inventory() {
        let page = project(None, &[], 123);
        assert_eq!(page.revision, None);
        assert!(page.accounts.is_empty());
        assert_eq!(page.source, "startup_configuration");
    }
    #[test]
    fn a_login_needing_reload_is_a_typed_state_not_a_secret() {
        let mut other = credential("openai", "team", true, true);
        other.profile.id = Text::new("second").unwrap();
        let mut page = project(
            Some(1),
            &[credential("openai", "team", true, true), other],
            5,
        );
        let fresh = serde_json::to_value(&page).unwrap();
        assert_eq!(fresh["contract"], "human-provider-accounts-3");
        assert_eq!(
            fresh["accounts"][0]["profiles"][0],
            serde_json::json!({"credential":"profile@1","id":"profile","version":"1",
                "revision":1,"enabled":true,"provisionable":true,"needs_reload":false})
        );
        mark_needs_reload(
            &mut page,
            ("openai", "team"),
            ("profile@1", 1),
            ("refresh_token_reused", 9),
        );
        // Unknown account, profile or revision: nothing is marked.
        mark_needs_reload(
            &mut page,
            ("openai", "absent"),
            ("profile@1", 1),
            ("invalid_grant", 9),
        );
        mark_needs_reload(
            &mut page,
            ("openai", "team"),
            ("profile@1", 2),
            ("invalid_grant", 10),
        );
        let value = serde_json::to_value(&page).unwrap();
        let account = &value["accounts"][0];
        assert_eq!(account["provisionable"], false);
        assert_eq!(account["credential_profiles"], 2);
        assert_eq!(
            account["login_state"],
            serde_json::json!({"state":"needs_reload","reason":"refresh_token_reused","since_ms":9})
        );
        assert_eq!(
            account["profiles"][0],
            serde_json::json!({"credential":"profile@1","id":"profile","version":"1",
                "revision":1,"enabled":true,"provisionable":false,"needs_reload":true,
                "rejection":{"reason":"refresh_token_reused","since_ms":9}})
        );
        assert_eq!(account["profiles"][1]["credential"], "second@1");
        assert_eq!(account["profiles"][1]["needs_reload"], false);
        assert!(account["profiles"][1].get("rejection").is_none());
        assert_eq!(value["accounts"].as_array().unwrap().len(), 1);
    }
    #[test]
    fn sign_in_is_set_per_profile_and_summarized_per_account() {
        let mut second = credential("openai", "team", true, true);
        second.profile.id = Text::new("second").unwrap();
        let mut disabled = credential("openai", "team", false, true);
        disabled.profile.id = Text::new("off").unwrap();
        let mut page = project(
            Some(1),
            &[credential("openai", "team", true, true), second, disabled],
            5,
        );
        let state = |state, reason, at| crate::SignIn {
            state,
            reason,
            evidence_at_ms: at,
            fresh_until_ms: at.map(|at| at + 10),
        };
        let team = ("openai", "team");
        set_sign_in(
            &mut page,
            team,
            ("profile@1", 1),
            state("verified", None, Some(3)),
        );
        set_sign_in(
            &mut page,
            team,
            ("second@1", 1),
            state("unknown", Some("not_validated"), None),
        );
        set_sign_in(
            &mut page,
            team,
            ("off@1", 1),
            state("needs_reload", Some("invalid_grant"), Some(4)),
        );
        // Unknown profile or revision: nothing is set.
        set_sign_in(
            &mut page,
            team,
            ("profile@1", 2),
            state("unknown", Some("no_login"), None),
        );
        summarize_sign_in(&mut page);
        let value = serde_json::to_value(&page).unwrap();
        let account = &value["accounts"][0];
        assert_eq!(account["profiles"][0]["sign_in"]["state"], "verified");
        assert_eq!(account["profiles"][0]["sign_in"]["reason"], Value::Null);
        assert_eq!(account["profiles"][1]["sign_in"]["reason"], "not_validated");
        // A disabled profile's refusal does not decide an enabled account.
        assert_eq!(
            account["sign_in"],
            serde_json::json!({"state": "verified", "reason": null,
                "evidence_at_ms": 3, "fresh_until_ms": 13})
        );
        set_sign_in(
            &mut page,
            team,
            ("second@1", 1),
            state("needs_reload", Some("refresh_token_reused"), Some(6)),
        );
        summarize_sign_in(&mut page);
        let account = &page.accounts[0];
        assert_eq!(
            account.sign_in.unwrap().reason,
            Some("refresh_token_reused")
        );
    }
    #[test]
    fn accounts_are_bounded_deduplicated_and_never_claim_provider_authentication() {
        let credentials = vec![
            credential("openai", "team", true, false),
            credential("openai", "team", true, true),
            credential("anthropic", "other", false, true),
        ];
        let page = project(Some(7), &credentials, 456);
        assert_eq!(page.revision, Some(7));
        assert_eq!(page.accounts.len(), 2);
        assert_eq!(
            page.accounts[0],
            Account {
                provider: "anthropic".into(),
                account_reference: "other".into(),
                enabled: false,
                provisionable: false,
                credential_profiles: 1,
                login_state: None,
                profiles: vec![profile(false, false)],
                sign_in: None,
            }
        );
        assert_eq!(
            page.accounts[1],
            Account {
                provider: "openai".into(),
                account_reference: "team".into(),
                enabled: true,
                provisionable: true,
                credential_profiles: 2,
                login_state: None,
                profiles: vec![profile(true, false), profile(true, true)],
                sign_in: None,
            }
        );
        let value = serde_json::to_value(page).unwrap();
        assert_eq!(value["accounts"][1].as_object().unwrap().len(), 6);
        let bytes = serde_json::to_string(&value).unwrap();
        for private in [
            "fingerprint",
            "endpoint",
            "secret_file",
            "authenticated",
            "ready",
            "quota",
            "percent",
        ] {
            assert!(!bytes.contains(private));
        }
    }
}
