use super::*;
use aq_dashboard_contract::{AntigravityQuotaPool, AntigravityQuotaWindow};
use aq_selection::{
    AvailabilityObservation,
    antigravity_quota::{Balance, Pool, balances},
};

fn project_window(balance: Option<Balance<'_>>) -> AntigravityQuotaWindow {
    let observation = balance.as_ref().and_then(|b| {
        Some(Observation {
            observed_at: time(b.observation.received_at_ms)?,
            fresh_until: time(b.fresh_until_ms())?,
            source: "antigravity_quota_observation".into(),
            quality: Quality::Reported,
            coverage: Completeness::Complete,
        })
    });
    AntigravityQuotaWindow {
        remaining_percent: balance.as_ref().map(|b| b.reading.remaining_percent),
        resets_at: balance.and_then(|b| time(b.reading.resets_at_ms)),
        observation,
    }
}

// Host snapshots supply display metadata only. The scheduler continues
// to use authenticated observations and a fresh observation takes priority.
fn from_snapshot(
    account: &Value,
    observed: u64,
    now: u64,
    pool: Pool,
    window: &str,
) -> Option<AntigravityQuotaWindow> {
    if account["source"] != "antigravity_cli_usage" {
        return None;
    }
    let reading = &account["pools"][pool.id()][window];
    let remaining = reading["remaining_percent"].as_f64()?;
    if !(0.0..=100.0).contains(&remaining) {
        return None;
    }
    let mut until = observed.checked_add(120_000)?;
    let reset = match reading.get("resets_at_ms")? {
        Value::Null if remaining == 100.0 => None,
        value => {
            let at = value.as_u64()?;
            let duration = match window {
                "weekly" => 7 * 86_400_000,
                "five_hour" => 18_000_000,
                _ => return None,
            };
            if at <= observed || at - observed > duration {
                return None;
            }
            until = until.min(at);
            Some(time(at)?)
        }
    };
    if now >= until {
        return None;
    }
    Some(AntigravityQuotaWindow {
        remaining_percent: Some(remaining),
        resets_at: reset,
        observation: Some(Observation {
            observed_at: time(observed)?,
            fresh_until: time(until)?,
            source: "antigravity_cli_usage".into(),
            quality: Quality::Reported,
            coverage: Completeness::Complete,
        }),
    })
}

pub async fn antigravity_usage(
    account: Account,
    observations: &[AvailabilityObservation],
    sources: &[CodexSource],
    now: u64,
) -> (ProviderUsage, bool) {
    let snapshot = if let Some(source) = unique_source(&account, sources) {
        tokio::task::spawn_blocking(move || snapshot::account(&source, now))
            .await
            .ok()
            .flatten()
    } else {
        None
    };
    let mut partial = false;
    let antigravity_quota_pools = Pool::ALL
        .into_iter()
        .map(|pool| {
            let [weekly, five_hour] = balances(observations, &account.account_reference, pool, now);
            let project = |observation, window| {
                let reported = project_window(observation);
                if reported.observation.is_some() {
                    return reported;
                }
                snapshot
                    .as_ref()
                    .and_then(|(entry, at)| from_snapshot(entry, *at, now, pool, window))
                    .unwrap_or(reported)
            };
            let weekly = project(weekly, "weekly");
            let five_hour = project(five_hour, "five_hour");
            partial |= weekly.observation.is_none() || five_hour.observation.is_none();
            AntigravityQuotaPool {
                id: pool.id().into(),
                label: pool.label().into(),
                weekly,
                five_hour,
            }
        })
        .collect();
    (
        ProviderUsage {
            provider_id: account.provider,
            account_label: account.account_reference.clone(),
            account_ref: account.account_reference,
            scope: ProviderScope::ProviderAccount,
            windows: Vec::new(),
            preferred_window_id: None,
            availability_ref: None,
            antigravity_quota_pools,
            reset_credits: None,
            prepaid_credits: None,
            credit_preference: None,
        },
        partial,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn full_bucket_has_no_reset_and_expires_with_its_own_snapshot() {
        let mut account = json!({"source":"antigravity_cli_usage","pools":{"gemini":{
            "weekly":{"remaining_percent":100,"resets_at_ms":null},
            "five_hour":{"remaining_percent":44.5,"resets_at_ms":9500}
        }}});
        let read =
            |account: &Value, window, now| from_snapshot(account, 5000, now, Pool::Gemini, window);
        let full = read(&account, "weekly", 6000).unwrap();
        assert_eq!(full.remaining_percent, Some(100.0));
        assert!(full.resets_at.is_none());
        assert!(read(&account, "weekly", 125000).is_none());
        let low = read(&account, "five_hour", 6000).unwrap();
        assert_eq!(low.remaining_percent, Some(44.5));
        assert_eq!(
            low.resets_at.unwrap().0,
            low.observation.unwrap().fresh_until.0
        );
        assert!(read(&account, "five_hour", 9500).is_none());
        for bad in [json!(false), json!(99.0), json!(101), json!(-2)] {
            account["pools"]["gemini"]["weekly"]["remaining_percent"] = bad;
            assert!(read(&account, "weekly", 6000).is_none());
        }
    }

    #[tokio::test]
    async fn only_the_mapped_google_account_gets_the_shared_cli_balances() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let row = json!({"provider":"google","account_ref":"subscription","source":"antigravity_cli_usage",
        "observed_at_ms":5000,"pools":{
            "gemini":{"weekly":{"remaining_percent":85.1,"resets_at_ms":10000},"five_hour":{"remaining_percent":0,"resets_at_ms":8000}},
            "claude_and_gpt":{"weekly":{"remaining_percent":100,"resets_at_ms":null},"five_hour":{"remaining_percent":100,"resets_at_ms":null}}
        }});
        std::fs::write(
            file.path(),
            json!({"schema_version":1,"accounts":[row]}).to_string(),
        )
        .unwrap();
        let sources=[serde_json::from_value::<CodexSource>(json!({"provider_id":"google","account_ref":"subscription","snapshot_file":file.path()})).unwrap()];
        let account = |name: &str| Account {
            provider: "google".into(),
            account_reference: name.into(),
            enabled: true,
            provisionable: true,
            credential_profiles: 1,
            login_state: None,
            profiles: vec![],
        };
        let (usage, partial) =
            antigravity_usage(account("subscription"), &[], &sources, 6000).await;
        assert!(!partial);
        assert_eq!(
            usage.antigravity_quota_pools[0].weekly.remaining_percent,
            Some(85.1)
        );
        assert_eq!(
            usage.antigravity_quota_pools[0].five_hour.remaining_percent,
            Some(0.0)
        );
        assert_eq!(
            usage.antigravity_quota_pools[1].five_hour.remaining_percent,
            Some(100.0)
        );
        let (other, partial) = antigravity_usage(account("other"), &[], &sources, 6000).await;
        assert!(partial);
        assert!(
            other.antigravity_quota_pools[0]
                .weekly
                .remaining_percent
                .is_none()
        );
        let mut generic = Vec::new();
        add_snapshot_accounts(&mut generic, &sources);
        assert!(generic.is_empty());
    }
}
