//! Prepaid credit balance from Codex `account/rateLimits/read`, kept apart from
//! banked resets and included windows. Missing or malformed data is unknown,
//! never a fabricated zero.
use super::*;

/// Bounded decimal text such as `12.50`; signs and exponents are refused.
fn balance(value: &Value) -> Option<Option<String>> {
    match value {
        Value::Null => Some(None),
        Value::String(s)
            if !s.is_empty()
                && s.len() <= 32
                && s.split_once('.').map_or(
                    s.bytes().all(|b| b.is_ascii_digit()),
                    |(whole, fraction)| {
                        !whole.is_empty()
                            && !fraction.is_empty()
                            && whole.bytes().all(|b| b.is_ascii_digit())
                            && fraction.bytes().all(|b| b.is_ascii_digit())
                    },
                ) =>
        {
            Some(Some(s.clone()))
        }
        _ => None,
    }
}
fn parse(value: &Value, now: u64) -> Option<(PrepaidCredits, u64)> {
    let state = match value.get("state")?.as_str()? {
        "known" => ResetCreditState::Known,
        "unknown" => ResetCreditState::Unknown,
        "unavailable" => ResetCreditState::Unavailable,
        _ => return None,
    };
    let flag = |name| match value.get(name) {
        None | Some(Value::Null) => Some(None),
        Some(Value::Bool(b)) => Some(Some(*b)),
        Some(_) => None,
    };
    let has_credits = flag("has_credits")?;
    let unlimited = flag("unlimited")?;
    let balance = balance(value.get("balance").unwrap_or(&Value::Null))?;
    let known = matches!(state, ResetCreditState::Known);
    if known != (has_credits.is_some() && unlimited.is_some()) || (!known && balance.is_some()) {
        return None;
    }
    let observed = value.get("observed_at_ms")?.as_u64()?;
    if observed == 0 || observed > now.checked_add(5_000)? {
        return None;
    }
    let mut observation = observation(observed, known)?;
    observation.source = "codex_app_server_rate_limits".into();
    observation.fresh_until = time(observed.checked_add(120_000)?)?;
    Some((
        PrepaidCredits {
            state,
            has_credits,
            unlimited,
            balance,
            observation,
        },
        observed,
    ))
}
/// Only Codex reports prepaid credits; other providers have none to show.
pub(super) fn prepaid_credits(
    value: Option<&Value>,
    fallback_observed: u64,
    now: u64,
    provider: &str,
) -> Option<PrepaidCredits> {
    if provider != "openai" {
        return None;
    }
    if let Some(parsed) = value.and_then(|v| parse(v, now)) {
        return Some(parsed.0);
    }
    let mut observation = observation(fallback_observed, false)?;
    observation.fresh_until = time(fallback_observed.checked_add(120_000)?)?;
    Some(PrepaidCredits {
        state: ResetCreditState::Unknown,
        has_credits: None,
        unlimited: None,
        balance: None,
        observation,
    })
}

/// The selection input for a known balance; anything else is absent.
pub fn measurement(credits: &PrepaidCredits) -> Option<aq_selection::PrepaidCreditMeasurement> {
    if !matches!(credits.state, ResetCreditState::Known) {
        return None;
    }
    let observed_at_ms = DateTime::parse_from_rfc3339(&credits.observation.observed_at.0)
        .ok()?
        .timestamp_millis()
        .try_into()
        .ok()?;
    let balance = match &credits.balance {
        None => None,
        Some(text) => Some(text.parse::<f64>().ok().filter(|b| b.is_finite())?),
    };
    Some(aq_selection::PrepaidCreditMeasurement {
        has_credits: credits.has_credits?,
        unlimited: credits.unlimited?,
        balance,
        observed_at_ms,
    })
}

/// The owner's credit preference for one account, evaluated as selection does.
pub fn credit_preference_status(
    usage: &ProviderUsage,
    ends_at_ms: u64,
    stale_after_ms: u64,
    now: u64,
) -> Option<CreditPreferenceStatus> {
    use CreditPreferenceReason as R;
    use aq_selection::CreditPreferenceState as S;
    let credits = usage.prepaid_credits.as_ref().and_then(measurement);
    let state = S::evaluate(ends_at_ms, credits.as_ref(), stale_after_ms, now);
    Some(CreditPreferenceStatus {
        ends_at: time(ends_at_ms)?,
        selection_reason: match state {
            S::Active => R::Active,
            S::PolicyExpired => R::PolicyExpired,
            S::BalanceMissing => R::BalanceMissing,
            S::BalanceStale => R::BalanceStale,
            S::BalanceExhausted => R::BalanceExhausted,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn prepaid_balance_states_stay_distinct_and_malformed_is_unknown() {
        let now = 1_800_000_000_000;
        let known = |has: bool, balance: Value| json!({"state":"known","has_credits":has,"unlimited":false,"balance":balance,"observed_at_ms":now-1_000});
        let positive =
            prepaid_credits(Some(&known(true, json!("12.50"))), now, now, "openai").unwrap();
        assert!(matches!(positive.state, ResetCreditState::Known));
        assert_eq!(positive.balance.as_deref(), Some("12.50"));
        assert_eq!(
            positive.observation.observed_at.0,
            time(now - 1_000).unwrap().0
        );
        let m = measurement(&positive).unwrap();
        assert_eq!(
            (m.has_credits, m.balance, m.observed_at_ms),
            (true, Some(12.5), now - 1_000)
        );
        let zero = prepaid_credits(Some(&known(false, json!("0"))), now, now, "openai").unwrap();
        assert_eq!(measurement(&zero).unwrap().balance, Some(0.));
        let missing = prepaid_credits(None, now - 5, now, "openai").unwrap();
        assert!(matches!(missing.state, ResetCreditState::Unknown));
        assert!(measurement(&missing).is_none());
        for bad in [
            known(true, json!("-1")),
            known(true, json!("1e9")),
            known(true, json!(12.5)),
            json!({"state":"known","has_credits":true,"balance":"1","observed_at_ms":now}),
            json!({"state":"unknown","has_credits":null,"unlimited":null,"balance":"5","observed_at_ms":now}),
            json!({"state":"known","has_credits":true,"unlimited":false,"balance":"1","observed_at_ms":now+60_000}),
        ] {
            let parsed = prepaid_credits(Some(&bad), now, now, "openai").unwrap();
            assert!(matches!(parsed.state, ResetCreditState::Unknown), "{bad}");
            assert!(parsed.balance.is_none());
        }
        assert!(prepaid_credits(Some(&known(true, json!("1"))), now, now, "anthropic").is_none());
        let mut usage = ProviderUsage {
            provider_id: "openai".into(),
            account_ref: "Codex ChatGPT".into(),
            account_label: "Codex".into(),
            scope: ProviderScope::ProviderAccount,
            windows: vec![],
            preferred_window_id: None,
            availability_ref: None,
            antigravity_quota_pools: Vec::new(),
            reset_credits: None,
            prepaid_credits: Some(positive),
            credit_preference: None,
        };
        let reason = |u: &ProviderUsage, ends, now| {
            credit_preference_status(u, ends, 300_000, now)
                .unwrap()
                .selection_reason
        };
        assert_eq!(reason(&usage, now + 1, now), CreditPreferenceReason::Active);
        assert_eq!(
            reason(&usage, now, now),
            CreditPreferenceReason::PolicyExpired
        );
        assert_eq!(
            reason(&usage, now + 600_000, now + 400_000),
            CreditPreferenceReason::BalanceStale
        );
        usage.prepaid_credits = Some(zero);
        assert_eq!(
            reason(&usage, now + 1, now),
            CreditPreferenceReason::BalanceExhausted
        );
        usage.prepaid_credits = Some(missing);
        assert_eq!(
            reason(&usage, now + 1, now),
            CreditPreferenceReason::BalanceMissing
        );
        let status = credit_preference_status(&usage, now + 1, 300_000, now).unwrap();
        assert_eq!(status.ends_at.0, time(now + 1).unwrap().0);
    }
}
