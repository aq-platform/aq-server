//! Provider-reported balances for the shared Antigravity model pools.
use crate::{Availability, AvailabilityObservation, ObservationSource};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub const PROVIDER: &str = "google";
/// The limit provider of the Claude-and-GPT pool: its own concurrency limits,
/// running counts and usage measurement. Credentials and routes stay `google`.
pub const CLAUDE_AND_GPT_PROVIDER: &str = "google-claude";

/// The provider id AQ keys limits, running counts and balancing by.
pub fn limit_provider<'a>(provider: &'a str, harness: &str, model: &str) -> &'a str {
    if harness == "antigravity"
        && provider == PROVIDER
        && let Some(pool) = Pool::for_model(model)
    {
        return pool.limit_provider();
    }
    provider
}

/// The credential provider a limit provider's agents run on.
pub fn credential_provider(limit_provider: &str) -> &str {
    if limit_provider == CLAUDE_AND_GPT_PROVIDER {
        PROVIDER
    } else {
        limit_provider
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pool {
    Gemini,
    ClaudeAndGpt,
}

impl Pool {
    pub const ALL: [Self; 2] = [Self::Gemini, Self::ClaudeAndGpt];

    pub fn id(self) -> &'static str {
        match self {
            Self::Gemini => "gemini",
            Self::ClaudeAndGpt => "claude_and_gpt",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Gemini => "Gemini Models",
            Self::ClaudeAndGpt => "Claude and GPT models",
        }
    }

    pub fn limit_provider(self) -> &'static str {
        match self {
            Self::Gemini => PROVIDER,
            Self::ClaudeAndGpt => CLAUDE_AND_GPT_PROVIDER,
        }
    }

    pub fn for_model(model: &str) -> Option<Self> {
        let label = aq_harness_catalog::catalog()
            .harness("antigravity")
            .expect("vendored Antigravity catalog")
            .model_constraints
            .quota_pools
            .get(model)?;
        Self::ALL.into_iter().find(|pool| pool.label() == label)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Window {
    Weekly,
    FiveHour,
}

impl Window {
    pub const ALL: [Self; 2] = [Self::Weekly, Self::FiveHour];

    pub fn duration_ms(self) -> u64 {
        match self {
            Self::Weekly => 7 * 24 * 3_600_000,
            Self::FiveHour => 5 * 3_600_000,
        }
    }

    pub fn exhaustion_reason(self) -> &'static str {
        match self {
            Self::Weekly => "antigravity_weekly_quota_exhausted",
            Self::FiveHour => "antigravity_five_hour_quota_exhausted",
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Reading {
    pub window: Window,
    #[schemars(range(min = 0.0, max = 100.0))]
    pub remaining_percent: f64,
    pub resets_at_ms: u64,
}

impl Reading {
    pub(crate) fn valid_for(self, observation: &AvailabilityObservation) -> bool {
        (0.0..=100.0).contains(&self.remaining_percent)
            && self.resets_at_ms > observation.received_at_ms
            && self.resets_at_ms - observation.received_at_ms <= self.window.duration_ms()
            && observation.scope.provider == PROVIDER
            && observation.scope.node_id.is_none()
            && observation
                .scope
                .model
                .as_deref()
                .and_then(Pool::for_model)
                .is_some()
            && matches!(observation.source, ObservationSource::Operator { .. })
            && observation.state == Availability::Available
            && observation.cooldown_until_ms == observation.received_at_ms
    }
}

pub struct Balance<'a> {
    pub reading: Reading,
    pub observation: &'a AvailabilityObservation,
}

impl Balance<'_> {
    pub fn fresh_until_ms(&self) -> u64 {
        self.observation
            .expires_at_ms
            .min(self.reading.resets_at_ms)
    }
}

/// Each reading already measures the shared balance. The newest report for
/// each window supersedes older sibling-model reports, even after it expires.
pub fn balances<'a>(
    observations: impl IntoIterator<Item = &'a AvailabilityObservation>,
    account: &str,
    pool: Pool,
    now_ms: u64,
) -> [Option<Balance<'a>>; 2] {
    let mut latest: [Option<Balance<'a>>; 2] = [None, None];
    let rank = |o: &AvailabilityObservation| (o.revision, o.received_at_ms, o.observation_id);
    for observation in observations {
        let Some(reading) = observation.antigravity_quota else {
            continue;
        };
        if observation.scope.account_reference != account
            || observation.received_at_ms > now_ms
            || !reading.valid_for(observation)
            || observation.scope.model.as_deref().and_then(Pool::for_model) != Some(pool)
        {
            continue;
        }
        let index = match reading.window {
            Window::Weekly => 0,
            Window::FiveHour => 1,
        };
        if latest[index]
            .as_ref()
            .is_none_or(|old| rank(observation) > rank(old.observation))
        {
            latest[index] = Some(Balance {
                reading,
                observation,
            });
        }
    }
    latest.map(|balance| balance.filter(|b| now_ms < b.fresh_until_ms()))
}

pub fn exhausted<'a>(
    observations: impl IntoIterator<Item = &'a AvailabilityObservation>,
    harness: &str,
    provider: &str,
    account: &str,
    model: &str,
    now_ms: u64,
) -> Option<Balance<'a>> {
    if harness != "antigravity" || provider != PROVIDER {
        return None;
    }
    balances(observations, account, Pool::for_model(model)?, now_ms)
        .into_iter()
        .flatten()
        .find(|balance| balance.reading.remaining_percent == 0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ArtifactRef, Digest, ObservationScope, Text};
    use uuid::Uuid;

    fn reading(
        model: &str,
        window: Window,
        remaining: f64,
        revision: u64,
    ) -> AvailabilityObservation {
        AvailabilityObservation {
            observation_id: Uuid::from_u128(revision.into()),
            scope: ObservationScope {
                credential_revision: 1,
                provider: PROVIDER.into(),
                credential_profile: ArtifactRef {
                    id: Text::new("profile").unwrap(),
                    version: Text::new("1").unwrap(),
                    digest: Digest::of(b"fixture"),
                },
                account_reference: "account".into(),
                endpoint_reference: "endpoint".into(),
                model: Some(model.into()),
                node_id: None,
            },
            source: ObservationSource::Operator {
                principal_id: Uuid::from_u128(1),
            },
            sequence: 1,
            revision,
            state: Availability::Available,
            received_at_ms: 1_000,
            expires_at_ms: 3_000,
            cooldown_until_ms: 1_000,
            antigravity_quota: Some(Reading {
                window,
                remaining_percent: remaining,
                resets_at_ms: 5_000,
            }),
        }
    }

    #[test]
    fn every_catalog_model_has_one_pool_with_both_windows() {
        let catalog = aq_harness_catalog::catalog()
            .harness("antigravity")
            .unwrap();
        let constraints = &catalog.model_constraints;
        let models = constraints
            .allowed_models
            .as_ref()
            .expect("catalog allowlist");
        assert_eq!(models.len(), constraints.quota_pools.len());
        for model in models {
            let pool = Pool::for_model(model).expect("model has a recognized pool");
            assert_eq!(constraints.quota_pools[model], pool.label());
        }
        assert_eq!(Pool::for_model("uncatalogued"), None);
        for (pool, model) in [
            (Pool::Gemini, "gemini-4-neon-high"),
            (Pool::ClaudeAndGpt, "claude-opus-5-5-medium"),
        ] {
            assert_eq!(Pool::for_model(model), Some(pool));
            let reports = [
                reading(model, Window::Weekly, 71.0, 1),
                reading(model, Window::FiveHour, 29.0, 2),
            ];
            assert!(reports.iter().all(|report| report.validate().is_ok()));
            assert_eq!(
                balances(&reports, "account", pool, 2_000)
                    .map(|balance| balance.map(|b| b.reading.remaining_percent)),
                [Some(71.0), Some(29.0)]
            );
        }
    }

    #[test]
    fn claude_and_gpt_models_on_antigravity_have_their_own_limit_provider() {
        assert_eq!(
            limit_provider("google", "antigravity", "gemini-4-neon-high"),
            "google"
        );
        assert_eq!(
            limit_provider("google", "antigravity", "claude-opus-5-5-high"),
            "google-claude"
        );
        assert_eq!(
            limit_provider("anthropic", "claude", "claude-opus-5-5-high"),
            "anthropic"
        );
        assert_eq!(
            limit_provider("google", "gemini", "claude-opus-5-5-high"),
            "google"
        );
        assert_eq!(credential_provider("google-claude"), "google");
        assert_eq!(credential_provider("anthropic"), "anthropic");
    }

    #[test]
    fn newest_sibling_report_supersedes_only_that_window() {
        let mut newer = reading("gemini-4-neon-low", Window::Weekly, 65.5, 3);
        newer.antigravity_quota.as_mut().unwrap().resets_at_ms = 2_500;
        let reports = [
            newer,
            reading("gemini-4-neon-high", Window::Weekly, 0.0, 1),
            reading("gemini-4-neon-high", Window::FiveHour, 40.0, 2),
        ];
        let read = |now| {
            balances(&reports, "account", Pool::Gemini, now)
                .map(|balance| balance.map(|b| b.reading.remaining_percent))
        };
        assert_eq!(read(999), [None, None]);
        assert_eq!(read(2_499), [Some(65.5), Some(40.0)]);
        assert_eq!(read(2_500), [None, Some(40.0)]);
        assert_eq!(read(3_000), [None, None]);
    }

    #[test]
    fn exhaustion_is_exclusive_to_antigravity_routes() {
        let model = "gemini-4-neon-high";
        let reports = [reading(model, Window::Weekly, 0.0, 1)];
        for (harness, provider) in [
            ("gemini", "google"),
            ("claude", "anthropic"),
            ("codex", "openai"),
            ("antigravity", "openai"),
        ] {
            assert!(exhausted(&reports, harness, provider, "account", model, 2_000).is_none());
        }
        assert!(exhausted(&reports, "antigravity", "google", "account", model, 2_000).is_some());
    }

    #[test]
    fn invalid_remaining_values_and_window_resets_are_rejected() {
        let model = "claude-opus-5-5-medium";
        for value in [-1.0, 101.0, f64::NAN] {
            assert!(reading(model, Window::Weekly, value, 1).validate().is_err());
        }
        let mut report = reading(model, Window::FiveHour, 1.0, 1);
        report.antigravity_quota.as_mut().unwrap().resets_at_ms =
            1_001 + Window::FiveHour.duration_ms();
        assert!(report.validate().is_err());
        report.antigravity_quota.as_mut().unwrap().window = Window::Weekly;
        assert!(report.validate().is_ok());
        report.scope.provider = "openai".into();
        assert!(report.validate().is_err());
    }
}
