//! Sanitized startup inventory; no authentication or readiness claims.
use super::Account;
use aq_selection::AuthorizedCredential;
use serde::Serialize;
use std::collections::BTreeMap;
#[derive(Debug, Serialize)]
pub struct Accounts {
    pub schema_version: u32,
    pub contract: &'static str,
    pub source: &'static str,
    pub server_time_ms: u64,
    pub revision: Option<u64>,
    pub accounts: Vec<Account>,
}
/// Marks the account as needing a reload: not provisionable until then.
/// `reason` is `refresh_token_reused` or `invalid_grant`. An account that is not in the inventory is left out.
pub fn mark_needs_reload(
    accounts: &mut Accounts,
    (provider, account_reference): (&str, &str),
    (reason, since_ms): (&'static str, u64),
) {
    let found = accounts
        .accounts
        .iter_mut()
        .find(|a| a.provider == provider && a.account_reference == account_reference);
    if let Some(account) = found {
        account.provisionable = false;
        account.login_state = Some(super::LoginState {
            state: "needs_reload",
            reason,
            since_ms,
        });
    }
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
                });
            account.enabled |= credential.enabled;
            account.provisionable |= credential.enabled && credential.provisionable;
            account.credential_profiles += 1;
        }
    }
    Accounts {
        schema_version: 1,
        contract: "human-provider-accounts-1",
        source: "startup_configuration",
        server_time_ms,
        revision,
        accounts: accounts.into_values().collect(),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use aq_selection::{ArtifactRef, AuthorizedCredential, Text};

    fn credential(
        provider: &str,
        account: &str,
        enabled: bool,
        provisionable: bool,
    ) -> AuthorizedCredential {
        AuthorizedCredential {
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
    #[test]
    fn absent_configuration_is_explicit_empty_inventory() {
        let page = project(None, &[], 123);
        assert_eq!(page.revision, None);
        assert!(page.accounts.is_empty());
        assert_eq!(page.source, "startup_configuration");
    }
    #[test]
    fn a_login_needing_reload_is_a_typed_state_not_a_secret() {
        let mut page = project(Some(1), &[credential("openai", "team", true, true)], 5);
        mark_needs_reload(&mut page, ("openai", "team"), ("refresh_token_reused", 9));
        mark_needs_reload(&mut page, ("openai", "absent"), ("invalid_grant", 9));
        let value = serde_json::to_value(&page).unwrap();
        assert_eq!(value["accounts"][0]["provisionable"], false);
        assert_eq!(
            value["accounts"][0]["login_state"],
            serde_json::json!({"state":"needs_reload","reason":"refresh_token_reused","since_ms":9})
        );
        assert_eq!(value["accounts"].as_array().unwrap().len(), 1);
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
                login_state: None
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
                login_state: None
            }
        );
        let value = serde_json::to_value(page).unwrap();
        assert_eq!(value["accounts"][1].as_object().unwrap().len(), 5);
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
