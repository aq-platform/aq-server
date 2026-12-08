//! Process-wide installation REST budget. Shared by newly constructed clients,
//! never keyed by credentials. GraphQL has a separate quota.
use super::{GitHubApiError, GitHubResult};
use chrono::{DateTime, Utc};
use reqwest::header::HeaderMap;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, OnceLock},
};
use tokio::sync::Mutex as AsyncMutex;

type Budgets = BTreeMap<(String, u64), Arc<AsyncMutex<Budget>>>;
fn budgets() -> &'static Mutex<Budgets> {
    static BUDGETS: OnceLock<Mutex<Budgets>> = OnceLock::new();
    BUDGETS.get_or_init(Mutex::default)
}
pub(super) fn budget(base: &str, installation: u64) -> Arc<AsyncMutex<Budget>> {
    budgets()
        .lock()
        .unwrap()
        .entry((base.into(), installation))
        .or_default()
        .clone()
}

#[derive(Debug, Default)]
pub(super) struct Budget {
    limit: u64,
    remaining: Option<u64>,
    reset: Option<DateTime<Utc>>,
    blocked_until: Option<DateTime<Utc>>,
    requests: BTreeMap<String, u64>,
    held: u64,
    not_modified: u64,
    pub cache: BTreeMap<String, (String, Vec<u8>)>,
}
impl Budget {
    // Called under a lock held until response headers arrive: concurrent
    // observers cannot all spend the last available requests at once.
    pub fn admit(&mut self, now: DateTime<Utc>) -> GitHubResult<()> {
        if self.reset.is_some_and(|at| now >= at) {
            self.remaining = None;
            self.reset = None;
        }
        let reserve = self.limit.div_ceil(5);
        if self.blocked_until.is_some_and(|at| now < at)
            || self.remaining.is_some_and(|left| left <= reserve)
        {
            self.held += 1;
            return Err(GitHubApiError::Retryable {
                reset_at: self.blocked_until.filter(|at| *at > now).or(self.reset),
            });
        }
        // Reserve before sending; transport failures may still consume quota.
        if let Some(left) = &mut self.remaining {
            *left = left.saturating_sub(1);
        }
        Ok(())
    }
    pub fn sent(&mut self, path: &str) {
        let parts: Vec<_> = path.trim_start_matches('/').split('/').collect();
        let consumer = if parts.len() >= 3 && parts[0] == "repos" {
            let repo = format!("{}/{}", parts[1], parts[2]);
            if parts.len() >= 5 && parts[3] == "pulls" && parts[4].parse::<u64>().is_ok() {
                format!("{repo}/pulls/{}", parts[4])
            } else {
                repo
            }
        } else {
            "other".into()
        };
        // Bounded cardinality, with overflow still counted.
        let consumer = if self.requests.len() >= 1024 && !self.requests.contains_key(&consumer) {
            "other".into()
        } else {
            consumer
        };
        *self.requests.entry(consumer).or_default() += 1;
    }
    pub fn observe(&mut self, headers: &HeaderMap, status: u16, now: DateTime<Utc>) {
        let number = |name| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u64>().ok())
        };
        if headers
            .get("x-ratelimit-resource")
            .is_none_or(|v| v == "core")
        {
            if let Some(limit) = number("x-ratelimit-limit") {
                self.limit = limit;
            }
            if let Some(left) = number("x-ratelimit-remaining") {
                self.remaining = Some(left);
            }
            if let Some(reset) = number("x-ratelimit-reset") {
                self.reset = i64::try_from(reset)
                    .ok()
                    .and_then(|at| DateTime::from_timestamp(at, 0));
            }
            // Missing reset must not create an indefinite hold.
            if self.remaining.is_some() && self.reset.is_none() {
                self.reset = Some(now + chrono::Duration::hours(1));
            }
        }
        if status == 429
            || (status == 403 && (number("retry-after").is_some() || self.remaining == Some(0)))
        {
            self.blocked_until =
                super::client::reset_at(headers, now).or(Some(now + chrono::Duration::seconds(60)));
        }
        if status == 304 {
            self.not_modified += 1;
        }
    }
    pub fn retry_after(&mut self, at: Option<DateTime<Utc>>, now: DateTime<Utc>) {
        self.blocked_until = at.or(Some(now + chrono::Duration::seconds(60)));
    }
    fn snapshot(&self, base: &str, installation: u64) -> Value {
        let now = Utc::now();
        let hold_reason = if self.remaining == Some(0) && self.reset.is_some_and(|at| at > now) {
            Some("github_quota_exhausted")
        } else if self.blocked_until.is_some_and(|at| at > now) {
            Some("github_rate_limited")
        } else if self.reset.is_some_and(|at| at > now)
            && self
                .remaining
                .is_some_and(|left| left <= self.limit.div_ceil(5))
        {
            Some("github_quota_reserve")
        } else {
            None
        };
        let mut consumers: Vec<_> = self
            .requests
            .iter()
            .map(|(key, count)| json!({"consumer":key,"requests":count}))
            .collect();
        consumers.sort_by_key(|v| std::cmp::Reverse(v["requests"].as_u64()));
        json!({"api_base":base,"installation_id":installation,"scope":"process lifetime",
            "limit":self.limit,"remaining":self.remaining,"reset_at":self.reset,
            "reserve_percent":20,"hold_reason":hold_reason,
            "blocked_until":self.blocked_until,"held_requests":self.held,
            "not_modified":self.not_modified,"top_consumer":consumers.first(),"consumers":consumers})
    }
}

/// Available in platform diagnostics; a busy installation is explicitly marked.
pub fn diagnostics() -> Vec<Value> {
    budgets()
        .lock()
        .unwrap()
        .iter()
        .map(|((base, id), budget)| match budget.try_lock() {
            Ok(budget) => budget.snapshot(base, *id),
            Err(_) => json!({"api_base":base,"installation_id":id,"busy":true}),
        })
        .collect()
}
