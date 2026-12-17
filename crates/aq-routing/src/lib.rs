//! Route types for the routing policy (spec 0011, section 3). Pure: no I/O.

mod balancing;
pub mod classify;
pub mod visibility;
pub use balancing::BalancingPolicy;
mod qualification;
pub use qualification::{Locality, Qualification, Risk};

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Metadata key under which the compact route is stored.
pub const ROUTE_KEY: &str = "aq:route";
/// Largest allowed JSON size of a `CompactRoute`.
pub const COMPACT_ROUTE_MAX_BYTES: usize = 2048;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("unknown class {0:?}")]
    UnknownClass(String),
    #[error("compact route is {bytes} bytes, over the {max} byte limit")]
    TooLarge { bytes: usize, max: usize },
    #[error("invalid {key} metadata: {message}")]
    Metadata { key: &'static str, message: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Parent {
    Simple,
    Standard,
    Complex,
    Deep,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Effort {
    Low,
    Medium,
    High,
    Max,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Class {
    pub parent: Parent,
    pub effort: Effort,
}

impl Parent {
    pub fn as_str(self) -> &'static str {
        match self {
            Parent::Simple => "simple",
            Parent::Standard => "standard",
            Parent::Complex => "complex",
            Parent::Deep => "deep",
        }
    }
}

impl Effort {
    pub fn as_str(self) -> &'static str {
        match self {
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::Max => "max",
        }
    }
}

impl fmt::Display for Class {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-{}", self.parent.as_str(), self.effort.as_str())
    }
}

impl FromStr for Class {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Error> {
        let bad = || Error::UnknownClass(s.to_string());
        let (p, e) = s.split_once('-').ok_or_else(bad)?;
        let parent = match p {
            "simple" => Parent::Simple,
            "standard" => Parent::Standard,
            "complex" => Parent::Complex,
            "deep" => Parent::Deep,
            _ => return Err(bad()),
        };
        let effort = match e {
            "low" => Effort::Low,
            "medium" => Effort::Medium,
            "high" => Effort::High,
            "max" => Effort::Max,
            _ => return Err(bad()),
        };
        Ok(Class { parent, effort })
    }
}

impl Serialize for Class {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Class {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Router,
    Owner,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderIntent {
    Any,
    Pinned,
}

/// Codes: hint_clamped, class_raised_for_risk, risk_relaxed, risk_assumed,
/// escalated_after_failure, deep_requires_reasoning, lane_matched,
/// reserved_harness_removed, classification_failed, owner_set.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RouteReason {
    pub code: String,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Route {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub balancing: Option<BalancingPolicy>,
    pub class: Class,
    pub harnesses: Vec<String>,
    pub providers: Vec<String>,
    pub prefer: Vec<String>,
    pub lane: Option<String>,
    pub provider_intent: ProviderIntent,
    pub reasons: Vec<RouteReason>,
    /// Always absent on new routes; kept so stored routes keep their shape.
    /// A route history row written before playbook routing may hold the old
    /// classifier's answer here.
    pub classification: Option<serde_json::Value>,
    pub policy_digest: Option<String>,
    /// The revision of the routing document the route was made from. The
    /// name is the stored one: routes live in Graph task metadata and in the
    /// human-graph contract, which a server migration cannot rewrite.
    pub structure_revision: Option<u64>,
    pub source: Source,
    /// The task's ended attempts when the route was written (stored as `a`);
    /// left out of the stored route when 0, as before the field existed.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub ended_attempts: u64,
    /// The structured judgment a playbook's route rests on (`work.route`
    /// `classification`: reference, fields, labels, flags, rationale).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judgment: Option<serde_json::Value>,
    /// The environment the routing document chose (spec 0017 §5.4); none
    /// keeps a continuation's own, else placement's default rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// What is stored under `aq:route`. No reasons, no classification.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CompactRoute {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub balancing: Option<Box<BalancingPolicy>>,
    pub c: Class,
    #[serde(default)]
    pub h: Vec<String>,
    #[serde(default)]
    pub p: Vec<String>,
    #[serde(default)]
    pub pf: Vec<String>,
    pub l: Option<String>,
    pub i: ProviderIntent,
    pub d: Option<String>,
    pub s: Source,
    pub n: u64,
    /// The task's ended attempts when routed: a router route written before
    /// a later attempt ended is routed again (spec 0011 §4).
    #[serde(default)]
    pub a: u64,
    /// An edit changed the text the router used before an attempt could run.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub input_changed: bool,
    /// The routed environment ([`Route::environment`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub e: Option<String>,
}

/// Retained route lists and the explicit balancing policy for selection.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteLimits {
    /// Sequence of the exact compact route used for this decision. Do not
    /// add the field on replay of earlier decisions: their digest is sealed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sequence: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub balancing: Option<BalancingPolicy>,
    /// Current owner routes order eligible compositions by this harness list.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preferred_harnesses: Vec<String>,
    // Retained decision format. Explicit requirements live in the balancing policy.
    pub harnesses: Vec<String>,
    pub providers: Vec<String>,
    pub prefer: Vec<String>,
    pub pinned: bool,
}

impl Route {
    /// Compact form for storage; `sequence` is stored as `n`. `d` is the first
    /// 16 hex characters of the policy digest.
    pub fn compact(&self, sequence: u64) -> Result<CompactRoute, Error> {
        let compact = CompactRoute {
            balancing: self.balancing.clone().map(Box::new),
            c: self.class,
            h: self.harnesses.clone(),
            p: self.providers.clone(),
            pf: self.prefer.clone(),
            l: self.lane.clone(),
            i: ProviderIntent::Any,
            d: self
                .policy_digest
                .as_ref()
                .map(|d| d.chars().take(16).collect()),
            s: self.source,
            n: sequence,
            a: self.ended_attempts,
            input_changed: false,
            e: self.environment.clone(),
        };
        let bytes = serde_json::to_vec(&compact)
            .map_err(|e| Error::Metadata {
                key: ROUTE_KEY,
                message: e.to_string(),
            })?
            .len();
        if bytes > COMPACT_ROUTE_MAX_BYTES {
            return Err(Error::TooLarge {
                bytes,
                max: COMPACT_ROUTE_MAX_BYTES,
            });
        }
        Ok(compact)
    }
}

/// Reuse the stored order when presenting effective queued-route preferences.
pub fn preferred_harnesses(prefer: &[String], harnesses: &[String]) -> Vec<String> {
    let mut ordered = Vec::new();
    for name in prefer.iter().chain(harnesses) {
        if !ordered.contains(name) {
            ordered.push(name.clone());
        }
    }
    ordered
}

impl CompactRoute {
    /// Apply the same ownership, harness and locality rules as a router clear.
    pub fn can_refresh(&self) -> bool {
        may_replace(Some(self), Source::Router)
            && keeps_required_harnesses(Some(self), Source::Router, None)
    }

    fn local_only(&self) -> bool {
        self.balancing
            .as_deref()
            .and_then(|policy| policy.qualification.as_ref())
            .is_some_and(|q| q.locality == Locality::LocalOnly)
    }

    /// The harnesses placement requires for this route (its valid balancing
    /// policy's, which for an owner route includes its harness limits);
    /// empty when it requires none.
    pub fn required_harnesses(&self) -> Vec<String> {
        self.policy()
            .filter(BalancingPolicy::valid)
            .map(|policy| policy.required_harnesses)
            .unwrap_or_default()
    }

    /// Reads `aq:route` from task metadata. A missing key is `None`.
    pub fn from_metadata(metadata: &serde_json::Value) -> Result<Option<Self>, Error> {
        match metadata.get(ROUTE_KEY) {
            None => Ok(None),
            Some(v) => serde_json::from_value(v.clone())
                .map(Some)
                .map_err(|e| Error::Metadata {
                    key: ROUTE_KEY,
                    message: e.to_string(),
                }),
        }
    }

    /// Explicit harness preferences precede the historical harness list.
    pub fn preferred_harnesses(&self) -> Vec<String> {
        preferred_harnesses(&self.pf, &self.h)
    }

    pub fn limits(&self) -> RouteLimits {
        RouteLimits {
            sequence: Some(self.n),
            balancing: self.policy(),
            preferred_harnesses: if self.s == Source::Owner && self.i == ProviderIntent::Any {
                self.preferred_harnesses()
            } else {
                Vec::new()
            },
            harnesses: self.h.clone(),
            providers: self.p.clone(),
            prefer: self.pf.clone(),
            pinned: false,
        }
    }

    /// The balancing policy selection applies. An owner route's `harnesses`
    /// and `providers` (`task.route.set`) are limits, so they become the
    /// policy's requirements where it states none; a router's lists stay
    /// legacy preferences (its playbook states requirements in `balancing`).
    /// Read on every placement, so a stored owner route and its retries are
    /// honored the same way.
    fn policy(&self) -> Option<BalancingPolicy> {
        let mut policy = self.balancing.as_deref().cloned();
        // Only older route records carry Pinned. Their lists were preferences.
        if self.i == ProviderIntent::Pinned
            || self.s != Source::Owner
            || (self.h.is_empty() && self.p.is_empty())
        {
            return policy;
        }
        let p = policy.get_or_insert_with(BalancingPolicy::default);
        if p.required_harnesses.is_empty() {
            p.required_harnesses = self.h.clone();
        }
        if p.required_providers.is_empty() {
            p.required_providers = self.p.clone();
        }
        policy
    }
}

/// How placement treats a ready task (spec 0011 §4).
#[derive(Clone, Debug, PartialEq)]
pub enum Placement {
    /// Placed as without routing: the binding is not on an automatic router, or
    /// routing is off and the task has no route.
    Unchanged,
    /// Not offered: routing is on and the task has no route yet.
    Wait,
    /// Not offered and routed again: the route cannot be read, or its class has no profile.
    Reroute,
    /// Placed on the route's class profile within its limits.
    Routed(CompactRoute),
}

impl Placement {
    /// The placement of a task with `metadata` under a binding on an automatic
    /// router or not. A route that exists is honored with routing off too.
    /// With routing on, a router route written before the task's latest
    /// attempt ended or before its routing inputs changed needs a fresh
    /// judgment. Owner routes and explicit constraints stay in effect.
    pub fn of(
        automatic_router: bool,
        routing_on: bool,
        metadata: &serde_json::Value,
        ended_attempts: u64,
    ) -> Self {
        if !automatic_router {
            return Placement::Unchanged;
        }
        match CompactRoute::from_metadata(metadata) {
            Err(_) => Placement::Reroute,
            Ok(Some(route))
                if routing_on
                    && (route.input_changed || route.a < ended_attempts)
                    && route.can_refresh() =>
            {
                Placement::Reroute
            }
            Ok(Some(route)) => Placement::Routed(route),
            Ok(None) if routing_on => Placement::Wait,
            Ok(None) => Placement::Unchanged,
        }
    }
}

/// Outcome of writing or clearing a task's route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Written {
    Routed {
        sequence: u64,
    },
    /// The task changed since the expected version, or an owner route blocks the router.
    Stale,
}

/// One entry of a task's route history.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredRoute {
    pub sequence: u64,
    /// `None` records a cleared route.
    pub route: Option<Route>,
    pub at_ms: i64,
}

/// Whether a write by `by` may replace the stored route: the router never
/// overwrites an owner route.
pub fn may_replace(stored: Option<&CompactRoute>, by: Source) -> bool {
    !(by == Source::Router && stored.is_some_and(|r| r.s == Source::Owner))
}

/// Whether a write by `by` keeps the harness requirement of the stored
/// route: the router never clears a route that requires harnesses, nor
/// replaces it with one whose requirement is empty or names a harness
/// outside it (a route that cannot satisfy the task). The owner may.
pub fn keeps_required_harnesses(
    stored: Option<&CompactRoute>,
    by: Source,
    next: Option<&CompactRoute>,
) -> bool {
    // Automatic retries must not silently permit remote inference. As for
    // required harnesses, only the owner may lift this restriction.
    if by == Source::Router
        && stored.is_some_and(CompactRoute::local_only)
        && !next.is_some_and(CompactRoute::local_only)
    {
        return false;
    }
    let required = stored.map(CompactRoute::required_harnesses);
    let required = required.unwrap_or_default();
    if by == Source::Owner || required.is_empty() {
        return true;
    }
    let next = next.map(CompactRoute::required_harnesses);
    let next = next.unwrap_or_default();
    !next.is_empty() && next.iter().all(|h| required.contains(h))
}

/// Task metadata with `aq:route` set to `route`, or removed for `None`. A
/// graph metadata patch replaces the object, so every other key is kept.
pub fn with_route(
    metadata: &serde_json::Value,
    route: Option<&CompactRoute>,
) -> Result<serde_json::Value, Error> {
    let bad = |message: String| Error::Metadata {
        key: ROUTE_KEY,
        message,
    };
    let mut object = metadata
        .as_object()
        .cloned()
        .ok_or_else(|| bad("task metadata is not an object".into()))?;
    match route {
        Some(r) => {
            let value = serde_json::to_value(r).map_err(|e| bad(e.to_string()))?;
            object.insert(ROUTE_KEY.into(), value);
        }
        None => {
            object.remove(ROUTE_KEY);
        }
    }
    Ok(serde_json::Value::Object(object))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn class(s: &str) -> Class {
        s.parse().unwrap()
    }

    fn route() -> Route {
        Route {
            balancing: None,
            class: class("standard-high"),
            harnesses: vec!["codex".into()],
            providers: vec!["openai".into()],
            prefer: vec!["openai".into()],
            lane: Some("lane".into()),
            provider_intent: ProviderIntent::Pinned,
            reasons: vec![RouteReason {
                code: "lane_matched".into(),
                detail: "d".into(),
            }],
            classification: None,
            policy_digest: Some("0123456789abcdef0123456789abcdef".into()),
            structure_revision: Some(3),
            source: Source::Router,
            ended_attempts: 0,
            judgment: None,
            environment: None,
        }
    }

    #[test]
    fn class_round_trips_as_parent_dash_effort() {
        let c = class("standard-high");
        assert_eq!(
            c,
            Class {
                parent: Parent::Standard,
                effort: Effort::High
            }
        );
        assert_eq!(c.to_string(), "standard-high");
        assert_eq!(serde_json::to_string(&c).unwrap(), "\"standard-high\"");
        assert_eq!(
            serde_json::from_str::<Class>("\"deep-max\"").unwrap(),
            class("deep-max")
        );
    }

    #[test]
    fn classes_sort_by_parent_then_effort() {
        assert!(class("standard-high") < class("complex-low"));
        assert!(class("standard-low") < class("standard-max"));
    }

    #[test]
    fn unknown_parent_or_effort_is_an_error() {
        for invalid in ["fast-high", "standard-ultra", "standard"] {
            assert!(invalid.parse::<Class>().is_err(), "{invalid}");
        }
        assert!(serde_json::from_str::<Class>("\"fast-high\"").is_err());
    }

    #[test]
    fn compact_route_fits_2048_bytes_and_refuses_oversized_preferences() {
        // The longest environment id catalog 2.5.0's `work.route` takes.
        let mut routed = route();
        routed.environment = Some("x".repeat(128));
        let compact = routed.compact(7).unwrap();
        assert_eq!(compact.e, routed.environment);
        assert_eq!(compact.d.as_deref(), Some("0123456789abcdef"));
        assert_eq!(compact.n, 7);
        assert!(serde_json::to_vec(&compact).unwrap().len() <= 2048);
        let limits = compact.limits();
        assert!(!limits.pinned);
        assert_eq!(compact.i, ProviderIntent::Any);
        assert_eq!(limits.harnesses, vec!["codex".to_string()]);
        let mut big = route();
        big.providers = (0..200).map(|i| format!("provider-number-{i}")).collect();
        assert!(matches!(big.compact(1), Err(Error::TooLarge { .. })));
    }

    #[test]
    fn an_owner_routes_lists_are_requirements_and_a_routers_are_not() {
        let mut owner = route();
        owner.source = Source::Owner;
        owner.harnesses = vec!["claude".into()];
        owner.providers = vec![];
        let policy = owner.compact(1).unwrap().limits().balancing.unwrap();
        assert_eq!(policy.required_harnesses, ["claude"]);
        assert!(policy.required_providers.is_empty());
        assert_eq!(policy.usage_weight, BalancingPolicy::default().usage_weight);
        owner.harnesses = vec![];
        owner.providers = vec!["anthropic".into()];
        let policy = owner.compact(1).unwrap().limits().balancing.unwrap();
        assert_eq!(policy.required_providers, ["anthropic"]);
        // A stated requirement is kept; an owner route without lists adds none.
        owner.balancing = Some(BalancingPolicy {
            required_providers: vec!["openai".into()],
            ..Default::default()
        });
        let policy = owner.compact(1).unwrap().limits().balancing.unwrap();
        assert_eq!(policy.required_providers, ["openai"]);
        owner.balancing = None;
        owner.providers = vec![];
        assert_eq!(owner.compact(1).unwrap().limits().balancing, None);
        // The router's lists remain legacy preferences.
        assert_eq!(route().compact(1).unwrap().limits().balancing, None);
    }

    #[test]
    fn legacy_pinned_metadata_retains_order_for_preferences() {
        let mut compact = route().compact(1).unwrap();
        compact.s = Source::Owner;
        compact.i = ProviderIntent::Pinned;
        compact.h = vec!["claude".into(), "codex".into()];
        compact.pf = vec!["codex".into()];
        compact.p = vec!["openai".into(), "anthropic".into()];
        let snapshot = compact.limits();
        assert!(snapshot.balancing.is_none());
        assert!(!snapshot.pinned);
        assert_eq!(snapshot.providers, ["openai", "anthropic"]);
        assert_eq!(compact.preferred_harnesses(), ["codex", "claude"]);
    }

    #[test]
    fn from_metadata_reads_aq_route_and_treats_a_missing_key_as_none_and_garbage_as_an_error() {
        let compact = route().compact(2).unwrap();
        let md = json!({"aq:route": serde_json::to_value(&compact).unwrap(), "other": 1});
        assert_eq!(CompactRoute::from_metadata(&md).unwrap(), Some(compact));
        for missing in [json!({"other":1}), json!(null)] {
            assert_eq!(CompactRoute::from_metadata(&missing).unwrap(), None);
        }
        assert!(CompactRoute::from_metadata(&json!({"aq:route": "garbage"})).is_err());
    }

    #[test]
    fn router_may_not_replace_an_owner_route_but_the_owner_may_replace_anything() {
        let router = route().compact(1).unwrap();
        let mut owner = router.clone();
        owner.s = Source::Owner;
        for (current, source, permitted) in [
            (None, Source::Router, true),
            (Some(&router), Source::Router, true),
            (Some(&owner), Source::Router, false),
            (Some(&owner), Source::Owner, true),
            (Some(&router), Source::Owner, true),
        ] {
            assert_eq!(
                may_replace(current, source),
                permitted,
                "{source:?} replacing {current:?}"
            );
        }
    }

    #[test]
    fn placement_honors_a_route_only_on_an_automatic_router_and_waits_only_with_routing_on() {
        let compact = route().compact(3).unwrap();
        let routed = json!({"aq:route": serde_json::to_value(&compact).unwrap()});
        let unrouted = json!({"aq:priority": 1});
        let garbage = json!({"aq:route": {"c": "fast-high"}});
        for on in [false, true] {
            for md in [&routed, &unrouted, &garbage] {
                assert_eq!(Placement::of(false, on, md, 0), Placement::Unchanged);
            }
            assert_eq!(
                Placement::of(true, on, &routed, 0),
                Placement::Routed(compact.clone())
            );
            assert_eq!(Placement::of(true, on, &garbage, 9), Placement::Reroute);
        }
        assert_eq!(Placement::of(true, true, &unrouted, 0), Placement::Wait);
        assert_eq!(
            Placement::of(true, false, &unrouted, 0),
            Placement::Unchanged
        );
    }

    #[test]
    fn a_router_route_older_than_the_latest_ended_attempt_is_routed_again() {
        let mut r = route();
        r.ended_attempts = 1;
        let compact = r.compact(4).unwrap();
        assert_eq!(compact.a, 1);
        let md = json!({"aq:route": serde_json::to_value(&compact).unwrap()});
        let routed = Placement::Routed(compact.clone());
        assert_eq!(Placement::of(true, true, &md, 1), routed);
        assert_eq!(Placement::of(true, true, &md, 2), Placement::Reroute);
        // Routing off honours the route as it is; an owner route always stays.
        assert_eq!(Placement::of(true, false, &md, 2), routed);
        r.source = Source::Owner;
        let owner = r.compact(5).unwrap();
        let md = json!({"aq:route": serde_json::to_value(&owner).unwrap()});
        assert_eq!(Placement::of(true, true, &md, 2), Placement::Routed(owner));
        // A route stored before `a` existed reads as 0.
        let old = json!({"aq:route": {"c": "standard-high", "l": null, "i": "any", "d": null, "s": "router", "n": 1}});
        assert_eq!(CompactRoute::from_metadata(&old).unwrap().unwrap().a, 0);
    }

    fn requiring(harnesses: &[&str]) -> Route {
        let mut r = route();
        r.provider_intent = ProviderIntent::Any;
        r.harnesses = vec!["claude".into(), "codex".into()];
        r.balancing = Some(BalancingPolicy {
            required_harnesses: harnesses.iter().map(|h| h.to_string()).collect(),
            ..Default::default()
        });
        r
    }

    #[test]
    fn changed_routing_input_obeys_the_switch_and_cannot_clear_constraints() {
        let mut route = requiring(&[]).compact(1).unwrap();
        assert!(
            serde_json::to_value(&route)
                .unwrap()
                .get("input_changed")
                .is_none()
        );
        route.input_changed = true;
        let metadata = json!({"aq:route":route});
        assert_eq!(Placement::of(true, true, &metadata, 0), Placement::Reroute);
        assert_eq!(
            Placement::of(true, false, &metadata, 0),
            Placement::Routed(route.clone())
        );
        route.s = Source::Owner;
        assert!(!route.can_refresh());
        assert!(!requiring(&["codex"]).compact(1).unwrap().can_refresh());
    }

    // Task e3a91f5c: a held task whose route required opencode was retried
    // after a delivery hold expired; its router route predated the ended
    // attempt, so it was cleared and routed again to claude/codex.
    #[test]
    fn a_router_route_that_requires_a_harness_stays_after_an_ended_attempt() {
        let mut r = requiring(&["opencode"]);
        r.ended_attempts = 1;
        let compact = r.compact(4).unwrap();
        assert_eq!(compact.required_harnesses(), ["opencode"]);
        let md = json!({"aq:route": serde_json::to_value(&compact).unwrap()});
        for ended in [1, 2, 9] {
            assert_eq!(
                Placement::of(true, true, &md, ended),
                Placement::Routed(compact.clone())
            );
        }
        // An invalid policy requires nothing, so the route is routed again.
        let mut invalid = compact.clone();
        invalid.balancing.as_mut().unwrap().usage_weight = 101;
        assert!(invalid.required_harnesses().is_empty());
        let md = json!({"aq:route": serde_json::to_value(&invalid).unwrap()});
        assert_eq!(Placement::of(true, true, &md, 2), Placement::Reroute);
    }

    #[test]
    fn automatic_retries_never_drop_local_only_but_an_owner_can_clear_it() {
        let mut r = requiring(&[]);
        r.balancing.as_mut().unwrap().qualification = Some(Qualification {
            risk: Risk::Low,
            capabilities: vec![],
            locality: Locality::LocalOnly,
        });
        let local = r.compact(1).unwrap();
        let md = json!({"aq:route": local});
        assert_eq!(
            Placement::of(true, true, &md, 10),
            Placement::Routed(local.clone())
        );
        let remote = route().compact(2).unwrap();
        for next in [None, Some(&remote)] {
            assert!(!keeps_required_harnesses(
                Some(&local),
                Source::Router,
                next
            ));
            assert!(keeps_required_harnesses(Some(&local), Source::Owner, next));
        }
        assert!(keeps_required_harnesses(
            Some(&local),
            Source::Router,
            Some(&local)
        ));
    }

    #[test]
    fn the_router_never_replaces_a_required_harness_with_one_that_cannot_satisfy_it() {
        let opencode = requiring(&["opencode"]).compact(1).unwrap();
        let either = requiring(&["opencode", "antigravity"]).compact(1).unwrap();
        let claude = requiring(&["claude"]).compact(2).unwrap();
        let free = route().compact(2).unwrap();
        assert!(free.required_harnesses().is_empty());
        for (stored, by, next, kept) in [
            // A route that requires nothing may be replaced or cleared.
            (None, Source::Router, Some(&claude), true),
            (Some(&free), Source::Router, Some(&claude), true),
            (Some(&free), Source::Router, None, true),
            // The router keeps the requirement, or narrows it.
            (Some(&opencode), Source::Router, Some(&opencode), true),
            (Some(&either), Source::Router, Some(&opencode), true),
            (Some(&opencode), Source::Router, Some(&either), false),
            (Some(&opencode), Source::Router, Some(&claude), false),
            (Some(&opencode), Source::Router, Some(&free), false),
            (Some(&opencode), Source::Router, None, false),
            // The owner decides.
            (Some(&opencode), Source::Owner, Some(&claude), true),
            (Some(&opencode), Source::Owner, None, true),
        ] {
            assert_eq!(
                keeps_required_harnesses(stored, by, next),
                kept,
                "{by:?}: {stored:?} -> {next:?}"
            );
        }
        // An owner route's harness limits are its requirement.
        let mut owner = route();
        owner.source = Source::Owner;
        owner.harnesses = vec!["antigravity".into()];
        let owner = owner.compact(3).unwrap();
        assert_eq!(owner.required_harnesses(), ["antigravity"]);
        assert!(!keeps_required_harnesses(
            Some(&owner),
            Source::Router,
            Some(&claude)
        ));
    }

    #[test]
    fn with_route_sets_or_removes_aq_route_and_keeps_other_keys() {
        let compact = route().compact(4).unwrap();
        let md = json!({"aq:priority": 5});
        let set = with_route(&md, Some(&compact)).unwrap();
        assert_eq!(set["aq:priority"], 5);
        assert_eq!(CompactRoute::from_metadata(&set).unwrap(), Some(compact));
        let cleared = with_route(&set, None).unwrap();
        assert_eq!(cleared, md);
        assert!(with_route(&json!(null), None).is_err());
    }
}
