//! The configured local account has no provider usage cap. This display
//! window has no reset time, so it cannot supply a scheduling measurement.
use super::{
    Account, CACHE_MS, Collected, Completeness, Observation, Quality, QuotaState, QuotaWindow, time,
};

pub(super) fn configured_quota(account: &Account, now: u64) -> Option<Collected> {
    if account.provider != "ollama" || account.account_reference != "local-ollama" {
        return None;
    }
    Some(Collected {
        windows: vec![QuotaWindow {
            id: "unlimited".into(),
            label: "Unlimited".into(),
            starts_at: None,
            resets_at: None,
            used_percent: Some(0.0),
            used: None,
            limit: None,
            unit: "percent".into(),
            state: QuotaState::Known,
            observation: Observation {
                observed_at: time(now)?,
                fresh_until: time(now.checked_add(CACHE_MS)?)?,
                source: "configured_local_ollama".into(),
                quality: Quality::Reported,
                coverage: Completeness::Complete,
            },
        }],
        prepaid_credits: None,
        reset_credits: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Collector;

    fn account(provider: &str, name: &str) -> Account {
        Account {
            provider: provider.into(),
            account_reference: name.into(),
            enabled: false,
            provisionable: false,
            credential_profiles: 1,
            login_state: None,
            profiles: Vec::new(),
            sign_in: None,
        }
    }

    #[tokio::test]
    async fn configured_local_quota_needs_no_api_or_cache_and_confers_no_availability() {
        let collector = Collector {
            client: None,
            endpoint: String::new(),
            cells: Default::default(),
        };
        let (entries, partial) = collector
            .collect(vec![account("ollama", "local-ollama")], &[], 1000)
            .await;
        assert!(!partial);
        assert!(collector.cells.lock().unwrap().is_empty());
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert_eq!(entry.provider_id, "ollama");
        assert_eq!(entry.account_ref, "local-ollama");
        assert_eq!(entry.preferred_window_id.as_deref(), Some("unlimited"));
        assert!(entry.availability_ref.is_none());
        assert!(entry.prepaid_credits.is_none() && entry.reset_credits.is_none());
        assert_eq!(entry.windows.len(), 1);
        let window = &entry.windows[0];
        assert_eq!(window.id, "unlimited");
        assert_eq!(window.label, "Unlimited");
        assert!(matches!(window.state, QuotaState::Known));
        assert_eq!(window.used_percent, Some(0.0));
        assert!(window.starts_at.is_none() && window.resets_at.is_none());
        assert!(window.used.is_none() && window.limit.is_none());
        assert_eq!(window.observation.source, "configured_local_ollama");
        assert!(matches!(window.observation.quality, Quality::Reported));
        assert!(matches!(
            window.observation.coverage,
            Completeness::Complete
        ));
    }

    #[tokio::test]
    async fn similarly_named_accounts_keep_the_unknown_fallback() {
        let accounts = vec![
            account("ollama", "ollama-cloud"),
            account("ollama", "local-ollama-2"),
            account("OLLAMA", "local-ollama"),
            account("openai", "local-ollama"),
        ];
        let (entries, partial) = Collector::new().collect(accounts, &[], 1000).await;
        assert!(partial);
        assert_eq!(entries.len(), 4);
        for entry in entries {
            assert_eq!(entry.preferred_window_id.as_deref(), Some("unknown"));
            assert!(matches!(entry.windows[0].state, QuotaState::Unknown));
            assert!(entry.windows[0].used_percent.is_none());
        }
    }
}
