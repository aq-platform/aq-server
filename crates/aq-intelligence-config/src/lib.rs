//! Startup-owned configuration. Secret bytes never enter selector snapshots.
pub mod parser_authorization;
use aq_selection::{AuthorizedCredential, InstalledHarness, Validate};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, path::PathBuf};

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MaterialDeliveryMode {
    ServerMaterialV1,
}
#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CredentialConfig {
    #[serde(default)]
    pub kind: aq_selection::CredentialKind,
    #[serde(default = "aq_selection::default_allowed_backends")]
    pub allowed_backends: Vec<aq_selection::BackendKind>,
    /// Material state and the nested backend policy are derived by `load`.
    pub credential: AuthorizedCredential,
    pub allowed_node_ids: Vec<uuid::Uuid>,
    /// Spec 0007 Q3: on by default; `false` restricts the credential to `allowed_node_ids`.
    #[serde(default = "enrolled_by_default")]
    pub allow_enrolled_nodes: bool,
    pub secret_file: Option<PathBuf>,
    #[serde(default)]
    pub delivery_mode: Option<MaterialDeliveryMode>,
    /// Spec 0022: a credential-free local endpoint (OpenCode with Ollama). It
    /// has no secret file and no delivery mode, and it is provisionable while
    /// enabled. Only provider records set it.
    #[serde(default)]
    pub local_endpoint: bool,
}
fn enrolled_by_default() -> bool {
    true
}
/// The credential-wide observation scope (no model, no node) of `c`: the scope
/// of the owner's availability switch (spec 0007 Q2).
pub fn credential_scope(c: &AuthorizedCredential) -> aq_selection::ObservationScope {
    aq_selection::ObservationScope {
        credential_revision: c.revision,
        provider: c.provider.clone(),
        credential_profile: c.profile.clone(),
        account_reference: c.account_reference.clone(),
        endpoint_reference: c.endpoint_reference.clone(),
        model: None,
        node_id: None,
    }
}
/// Lifetime of a synthesized owner attestation (the validator's maximum).
pub const OWNER_ATTESTATION_TTL_MS: u64 = 3_600_000;
/// The registry revision and decision time used to synthesize availability evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AttestationTime {
    pub revision: u64,
    pub now_ms: u64,
}
/// Spec 0007 Q2: while the owner's switch is on (`switch` = its principal and
/// generation), selection treats every authorized credential as attested
/// available at `now_ms`, with no observation row. A credential with unexpired
/// negative feedback in `observed` (the relevant rows) is not attested, so that
/// feedback still holds it off. The result depends only on its inputs: the
/// admission fences recompute it from the decision's own `now_ms`, so it
/// changes only when the owner flips the switch. Its sequence ranks above any
/// row of the same scope and principal, so a stale or expired row of the old
/// keeper never hides it.
pub fn owner_attestations(
    credentials: &[AuthorizedCredential],
    observed: &[aq_selection::AvailabilityObservation],
    (principal, generation): (uuid::Uuid, u64),
    AttestationTime { revision, now_ms }: AttestationTime,
) -> Vec<aq_selection::AvailabilityObservation> {
    use sha2::Digest;
    let negative = |c: &AuthorizedCredential| {
        observed.iter().any(|o| {
            o.state != aq_selection::Availability::Available
                && o.expires_at_ms > now_ms
                && o.scope.credential_profile == c.profile
                && o.scope.credential_revision == c.revision
                && o.scope.provider == c.provider
                && o.scope.account_reference == c.account_reference
                && o.scope.endpoint_reference == c.endpoint_reference
        })
    };
    (credentials.iter().enumerate())
        .filter(|(_, c)| !negative(c))
        .map(|(i, c)| {
            let name = format!("aq.swarm.owner-availability:{generation}:{i}");
            let hash: [u8; 32] = sha2::Sha256::digest(name.as_bytes()).into();
            let id = uuid::Builder::from_custom_bytes(hash[..16].try_into().expect("16 bytes"));
            aq_selection::AvailabilityObservation {
                observation_id: id.into_uuid(),
                scope: credential_scope(c),
                source: aq_selection::ObservationSource::Operator {
                    principal_id: principal,
                },
                sequence: (1 << 62) + generation,
                revision,
                state: aq_selection::Availability::Available,
                received_at_ms: now_ms,
                expires_at_ms: now_ms + OWNER_ATTESTATION_TTL_MS,
                cooldown_until_ms: 0,
                antigravity_quota: None,
            }
        })
        .collect()
}
impl CredentialConfig {
    /// Spec 0007 Q3: every enrolled node, or only the listed ones when the flag is off.
    /// Revoked nodes are refused by authentication and the offer fence, not here.
    pub fn allows(&self, node: uuid::Uuid) -> bool {
        self.allow_enrolled_nodes || self.allowed_node_ids.contains(&node)
    }
    /// Review I6: a listed node, or with the flag an `enrolled` one (a live
    /// node enrolled with an owner's code, or a slot minted by its machine).
    pub fn admits(&self, node: uuid::Uuid, enrolled: bool) -> bool {
        self.allowed_node_ids.contains(&node) || (self.allow_enrolled_nodes && enrolled)
    }
}
impl std::fmt::Debug for CredentialConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialConfig")
            .field("credential", &self.credential)
            .field("kind", &self.kind)
            .field("allowed_backends", &self.allowed_backends)
            .field("allowed_node_ids", &self.allowed_node_ids)
            .field("allow_enrolled_nodes", &self.allow_enrolled_nodes)
            .field("delivery_mode", &self.delivery_mode)
            .field("local_endpoint", &self.local_endpoint)
            .field(
                "secret_file",
                &self.secret_file.as_ref().map(|_| "<protected>"),
            )
            .finish()
    }
}
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IntelligenceConfig {
    pub revision: u64,
    #[serde(default)]
    pub credentials: Vec<CredentialConfig>,
    #[serde(default)]
    pub qualified_harnesses: Vec<InstalledHarness>,
    /// Trusted accounting catalog (H2). Owner data only: workers never supply
    /// source policy, namespace or parser priority. Excluded from the
    /// selection registry digest, which covers credentials and harnesses.
    #[serde(default)]
    pub accounting: AccountingCatalog,
    /// C5b runtime-writable store for stored subscription-login versions: an
    /// absolute, owner-only (0700) directory. Without it, write-back and
    /// operator import are refused. Excluded
    /// from the registry digest (a local path, not selection policy).
    #[serde(default)]
    pub material_store: Option<PathBuf>,
}
/// The provider the worker stamps on the observation records of `harness`
/// (aq-worker `native::launch::claude_docker::observe`): the one provider of
/// the harness's observation sources in the vendored harness catalog (spec
/// 0022 §1). A harness observed under several providers (OpenCode) or absent
/// from the catalog has none. A launch carries an observation source only when
/// the accounting catalog has a source for this exact (provider, harness) pair.
pub fn worker_observed_provider(harness: &str) -> Option<&'static str> {
    let entry = aq_harness_catalog::catalog().harness(harness)?;
    match entry.observations.as_slice() {
        [only] => Some(only.provider.as_str()),
        _ => None,
    }
}
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountingCatalog {
    #[serde(default)]
    pub sources: Vec<SourcePolicy>,
    #[serde(default)]
    pub rate_cards: Vec<aq_accounting::pricing::RateCardRevision>,
}
/// Observation source policy for one (provider, harness) pair.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SourcePolicy {
    pub provider: String,
    pub harness: String,
    pub reference: aq_accounting::wire::ArtifactRef,
    pub layout: aq_accounting::Layout,
    pub parsers: Vec<aq_accounting::reconcile::ParserAuthority>,
}
impl AccountingCatalog {
    pub fn validate(&self) -> Result<(), String> {
        if self.sources.len() > 32 {
            return Err("too many accounting sources".into());
        }
        let mut keys = BTreeSet::new();
        for s in &self.sources {
            if !s.valid_policy()? || !keys.insert((s.provider.clone(), s.harness.clone())) {
                return Err("invalid or duplicate accounting source policy".into());
            }
        }
        self.book().map(|_| ())
    }
    pub fn book(&self) -> Result<aq_accounting::pricing::RateCardBook, String> {
        aq_accounting::pricing::RateCardBook::new(self.rate_cards.clone())
            .map_err(|_| "invalid rate-card revisions".into())
    }
    pub fn source(&self, provider: &str, harness: &str) -> Option<&SourcePolicy> {
        self.sources
            .iter()
            .find(|s| s.provider == provider && s.harness == harness)
    }
}
fn valid_revision(revision: u64) -> bool {
    (1..=i64::MAX as u64).contains(&revision)
}
fn valid_reference(text: &str) -> bool {
    !text.is_empty() && text.len() <= 512 && !text.chars().any(char::is_control)
}
impl SourcePolicy {
    fn valid_policy(&self) -> Result<bool, String> {
        let policy = aq_accounting::reconcile::Policy {
            reference: self.reference.clone(),
            account_scope: aq_accounting::wire::Digest::of(b"validate"),
            call_namespace: aq_accounting::wire::Digest::of(b"validate"),
            provider: aq_accounting::wire::Text::new(&self.provider)
                .map_err(|_| "invalid accounting source provider")?,
            layout: self.layout.clone(),
            parsers: self.parsers.clone(),
        };
        Ok(policy.validate().is_ok() && (1..=512).contains(&self.harness.len()))
    }
}
impl CredentialConfig {
    /// Local OpenCode delivery carries the endpoint binding and an empty
    /// credential store. There is no configured login or key to read.
    pub fn ollama_endpoint(&self) -> bool {
        self.local_endpoint
            && self.kind.is_api_key()
            && self.credential.is_ollama_record()
            && self.secret_file.is_none()
            && self.delivery_mode.is_none()
    }
    pub fn prepares_material(&self) -> bool {
        self.delivery_mode.is_some() || self.ollama_endpoint()
    }
    /// Provider-record subscription logins may be imported without a host file.
    pub fn stored_login(&self) -> bool {
        self.secret_file.is_none()
            && self.kind == aq_selection::CredentialKind::SubscriptionLogin
            && self
                .credential
                .profile
                .id
                .as_str()
                .starts_with("aq.provider-record/")
            && self.delivery_mode.is_some()
    }
    fn valid_placement(&self) -> bool {
        let file_present =
            self.delivery_mode.is_none() || self.secret_file.is_some() || self.stored_login();
        let credential_free =
            !self.local_endpoint || (self.secret_file.is_none() && self.delivery_mode.is_none());
        let valid_nodes = self.allowed_node_ids.len() <= 256
            && !self.allowed_node_ids.iter().any(uuid::Uuid::is_nil);
        file_present
            && credential_free
            && valid_nodes
            && self.allowed_node_ids.iter().collect::<BTreeSet<_>>().len()
                == self.allowed_node_ids.len()
    }
    fn valid_policy(&self) -> bool {
        let c = &self.credential;
        let revision_valid = valid_revision(c.revision);
        let derived_fields_clear = !c.provisionable && c.material_owner.is_none();
        let backends_valid = aq_selection::valid_allowed_backends(&self.allowed_backends)
            && aq_selection::unrestricted_backends(&c.allowed_backends);
        let placement_valid = self.valid_placement() && derived_fields_clear;
        revision_valid && backends_valid && placement_valid
    }
    fn validate(
        &self,
        keys: &mut BTreeSet<(aq_selection::Text, aq_selection::Text)>,
    ) -> Result<(), String> {
        let c = &self.credential;
        c.profile
            .id
            .validate()
            .map_err(|_| "invalid credential profile artifact")?;
        c.profile
            .version
            .validate()
            .map_err(|_| "invalid credential profile artifact")?;
        let valid =
            self.valid_policy() && keys.insert((c.profile.id.clone(), c.profile.version.clone()));
        if !valid {
            return Err("invalid credential identity/placement; provisionable is derived".into());
        }
        for text in [&c.provider, &c.account_reference, &c.endpoint_reference] {
            if !valid_reference(text) {
                return Err("invalid logical credential reference".into());
            }
        }
        if let Some(path) = &self.secret_file
            && !path.is_absolute()
        {
            return Err("credential file must be absolute".into());
        }
        Ok(())
    }
    fn load(&self) -> Result<(AuthorizedCredential, Option<String>), String> {
        let mut credential = self.credential.clone();
        credential.kind = self.kind;
        // Canonical order keeps policy-identical spellings digest-identical.
        credential.allowed_backends =
            aq_selection::canonical_allowed_backends(&self.allowed_backends);
        if credential.allowed_backends.is_empty() {
            // Explicit `allowed_backends = []` is a deliberate deny-all;
            // omitting the key is unrestricted. Surface the difference.
            tracing::warn!(
                profile = %credential.profile.id.as_str(),
                "credential allowed_backends is empty; it is never eligible"
            );
        }
        let fingerprint = match &self.secret_file {
            Some(path) => {
                material::read_protected_file(path)?.map(|bytes| material::fingerprint(&bytes))
            }
            None if self.stored_login() => Some(material::fingerprint(
                format!("aq.stored-login:{}", credential.profile.digest.as_str()).as_bytes(),
            )),
            None => None,
        };
        credential.provisionable =
            credential.enabled && (fingerprint.is_some() || self.local_endpoint);
        if self.prepares_material() && credential.provisionable {
            credential.material_owner = Some(material_owner(&credential)?);
        }

        Ok((credential, fingerprint))
    }
}
fn material_owner(credential: &AuthorizedCredential) -> Result<aq_selection::ArtifactRef, String> {
    // Deliberately excludes local path, secret values and private
    // fingerprints. The explicit profile revision owns rotation.
    let descriptor = serde_json::json!({
        "schema_version":1,"adapter":"aq.server-material","adapter_version":1,
        "profile":credential.profile,"credential_revision":credential.revision,
        "provider":credential.provider,"account_reference":credential.account_reference,
        "endpoint_reference":credential.endpoint_reference,
    });
    let owner_digest =
        aq_selection::digest(&descriptor).map_err(|_| "material owner descriptor")?;
    Ok(aq_selection::ArtifactRef {
        id: aq_selection::Text::new(format!(
            "aq.configured-provider-material/{}",
            owner_digest.as_str()
        ))
        .map_err(|_| "material owner identity")?,
        version: aq_selection::Text::new("1").map_err(|_| "material owner version")?,
        digest: owner_digest,
    })
}
impl IntelligenceConfig {
    pub fn validate(&self) -> Result<(), String> {
        let within_capacity = self.credentials.len() <= 32 && self.qualified_harnesses.len() <= 16;
        if !valid_revision(self.revision) || !within_capacity {
            return Err("invalid intelligence registry bounds/revision".into());
        }
        for harness in &self.qualified_harnesses {
            if harness.harness == "antigravity" {
                aq_selection::harness_catalog::validate_antigravity(harness)
                    .map_err(|e| e.to_string())?;
            }
            if harness.harness == "opencode" {
                aq_selection::harness_catalog::validate_opencode(harness)
                    .map_err(|e| e.to_string())?;
            }
        }
        self.accounting.validate()?;
        let mut keys = BTreeSet::new();
        for item in &self.credentials {
            item.validate(&mut keys)?;
        }
        if let Some(path) = &self.material_store
            && !path.is_absolute()
        {
            return Err("material_store must be absolute".into());
        }
        Ok(())
    }
    /// Review I6: one line per credential whose explicit `allowed_node_ids`
    /// the default-on `allow_enrolled_nodes` (spec 0007 Q3) overrides.
    pub fn widened_lists(&self) -> Vec<String> {
        (self.credentials.iter())
            .filter(|c| c.allow_enrolled_nodes && !c.allowed_node_ids.is_empty())
            .map(|c| format!("intelligence credential {} lists allowed_node_ids, but allow_enrolled_nodes is on (the default since spec 0007 Q3), so every enrolled node may use it; set allow_enrolled_nodes = false on the credential to keep only the listed nodes", c.credential.profile.id.as_str()))
            .collect()
    }
    /// One line per qualified harness whose sessions the server cannot
    /// observe: no accounting source names it or, for a harness the worker
    /// observes ([`worker_observed_provider`]), none names the pair of the
    /// harness and the provider the worker stamps on its records. The server
    /// enrolls no observation source for its sessions, so their batches are
    /// refused and stall detection has no progress evidence.
    pub fn unobserved_harnesses(&self) -> Vec<String> {
        let mut seen = BTreeSet::new();
        (self.qualified_harnesses.iter())
            .map(|h| h.harness.as_str())
            .filter(|h| seen.insert(*h))
            .filter_map(|h| match worker_observed_provider(h) {
                Some(p) if self.accounting.source(p, h).is_none() => Some(format!("qualified harness {h} has no [[intelligence.accounting.sources]] entry with provider = \"{p}\" and harness = \"{h}\": its launches carry no observation source, observations from its sessions are refused and stall detection cannot see their progress; add that source with the parser reference the deployed worker's observation engine stamps (scripts/check-observation-parsers.py)")),
                None if !self.accounting.sources.iter().any(|s| s.harness == h) => Some(format!("qualified harness {h} has no [[intelligence.accounting.sources]] entry: observations from its sessions are refused and stall detection cannot see their progress; add a source with harness = \"{h}\" and the provider of its credential")),
                _ => None,
            })
            .collect()
    }
    /// The owner's observation catalog as inspection shows it: each source's
    /// (provider, harness), its reference and the parser references it
    /// authorizes, and the [`Self::unobserved_harnesses`] warnings. A worker
    /// whose parser digest is not listed has its sources refused (`parser`);
    /// compare these digests with the worker's `capabilities.json`.
    pub fn observation_catalog(&self) -> serde_json::Value {
        let sources: Vec<_> = (self.accounting.sources.iter())
            .map(|s| {
                serde_json::json!({
                    "provider": s.provider,
                    "harness": s.harness,
                    "reference": s.reference,
                    "parsers": s.parsers.iter().map(|p| serde_json::json!({
                        "parser": p.parser, "category_claim": p.category_claim, "priority": p.priority,
                    })).collect::<Vec<_>>(),
                })
            })
            .collect();
        serde_json::json!({"sources": sources, "warnings": self.unobserved_harnesses()})
    }
    /// Call once at daemon startup, never while selecting. Missing files are a
    /// missing-credentials fact; unsafe objects and oversized input fail closed.
    pub fn load(&self) -> Result<LoadedRegistry, String> {
        self.validate()?;
        for line in self
            .widened_lists()
            .into_iter()
            .chain(self.unobserved_harnesses())
        {
            tracing::warn!("{line}");
        }
        let mut credentials = Vec::new();
        let mut fingerprints = Vec::new();
        for item in &self.credentials {
            let (credential, fingerprint) = item.load()?;
            credentials.push(credential);
            fingerprints.push(fingerprint);
        }
        Ok(LoadedRegistry {
            config: self.clone(),
            credentials,
            fingerprints,
        })
    }
}
/// Private fingerprints are rotation checks only; never inspection output.
#[derive(Clone)]
pub struct LoadedRegistry {
    pub config: IntelligenceConfig,
    pub credentials: Vec<AuthorizedCredential>,
    pub fingerprints: Vec<Option<String>>,
}
impl std::fmt::Debug for LoadedRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoadedRegistry")
            .field("revision", &self.config.revision)
            .finish_non_exhaustive()
    }
}

/// Deserialize once at startup; an Arc keeps the validated immutable snapshot
/// shared by request clones without repeated file reads.
pub fn deserialize_registry<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<std::sync::Arc<LoadedRegistry>>, D::Error> {
    Option::<IntelligenceConfig>::deserialize(deserializer)?
        .map(|c| {
            c.load()
                .map(std::sync::Arc::new)
                .map_err(serde::de::Error::custom)
        })
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn credential(extra: serde_json::Value) -> CredentialConfig {
        let mut v = serde_json::json!({
            "credential": {
                "profile": {"id":"test", "version":"1", "digest":"a".repeat(64)},
                "provider":"test", "account_reference":"acct", "endpoint_reference":"endpoint",
                "revision":3, "enabled":true, "provisionable":false
            },
            "allowed_node_ids": [uuid::Uuid::from_u128(1)],
            "secret_file": null
        });
        v.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn allows_listed_or_enrolled_nodes() {
        let (listed, other) = (uuid::Uuid::from_u128(1), uuid::Uuid::from_u128(2));
        let default = credential(serde_json::json!({}));
        assert!(default.allow_enrolled_nodes && default.allows(other));
        let restricted = credential(serde_json::json!({"allow_enrolled_nodes": false}));
        assert!(restricted.allows(listed) && !restricted.allows(other));
    }

    #[test]
    fn owner_attestations_follow_the_switch_generation_and_spare_negative_feedback() {
        let c = credential(serde_json::json!({})).credential;
        let who = uuid::Uuid::from_u128(9);
        let on = |g, observed: &[aq_selection::AvailabilityObservation], now| {
            owner_attestations(
                std::slice::from_ref(&c),
                observed,
                (who, g),
                AttestationTime {
                    revision: 4,
                    now_ms: now,
                },
            )
        };
        let a = on(2, &[], 1_000);
        assert_eq!(a.len(), 1);
        a[0].validate().unwrap();
        assert_eq!(a[0].state, aq_selection::Availability::Available);
        assert_eq!((a[0].received_at_ms, a[0].revision), (1_000, 4));
        // Recomputed later from the decision's own clock: identical bytes.
        let again = on(2, &[], 1_000);
        assert_eq!(
            serde_json::to_value(&a).unwrap(),
            serde_json::to_value(&again).unwrap()
        );
        // Flipping the switch (a new generation) changes the attestation.
        assert_ne!(on(4, &[], 1_000)[0].observation_id, a[0].observation_id);
        let mut negative = a[0].clone();
        negative.state = aq_selection::Availability::QuotaUnavailable;
        negative.scope.model = Some("m".into());
        negative.expires_at_ms = 2_000;
        assert!(on(2, std::slice::from_ref(&negative), 1_000).is_empty());
        assert_eq!(on(2, std::slice::from_ref(&negative), 2_000).len(), 1);
    }
    /// The `vault.production.example/config.toml` shape, extended with OpenCode
    /// and the Antigravity adapter id emitted by the worker's ms1-definitions:
    /// docker-local qualification side by side, each found by its own exact
    /// qualification reference.
    #[test]
    fn claude_codex_opencode_and_antigravity_qualified_harnesses_register_side_by_side() {
        let artifact = |id: &str| {
            format!(
                "{{ id = \"{id}\", version = \"1\", digest = \"{}\" }}",
                "ab".repeat(32)
            )
        };
        let harness = |name: &str, version: &str, adapter: &str, qualification: &str| {
            format!(
                "[[qualified_harnesses]]\nharness = \"{name}\"\ncli_version = \"{version}\"\n\
                 capabilities = [{{ id = \"aq.harness.container-confinement\", version = 1 }}]\n\
                 adapter = {}\nenvironment = {}\nqualification = {}\n\
                 [qualified_harnesses.limits]\ncontext_bytes = 8192\nmax_output_tokens = 128\n\
                 wall_time_ms = 60000\nmemory_bytes = 268435456\ncpu_millis = 60000\nprocess_limit = 8\n",
                artifact(adapter),
                artifact("environment"),
                artifact(qualification)
            )
        };
        let text = format!(
            "revision = 2\n{}{}{}{}",
            harness(
                "claude",
                "2.1.318",
                "aq.claude-result-local-adapter",
                "claude-q"
            ),
            harness(
                "codex",
                "0.166.0",
                "aq.codex-docker-result-local-adapter",
                "codex-q"
            ),
            harness(
                "opencode",
                aq_selection::harness_catalog::OPENCODE_VERSION,
                "aq.opencode-result-local-adapter",
                "opencode-q"
            ),
            harness(
                "antigravity",
                "1.5.25",
                "aq.antigravity-docker-result-local-adapter",
                "antigravity-q"
            ),
        );
        let mut config: IntelligenceConfig = toml::from_str(&text).unwrap();
        config.validate().unwrap();
        config.load().unwrap();
        let found = |qualification: &str| {
            config
                .qualified_harnesses
                .iter()
                .find(|h| h.qualification.id.as_str() == qualification)
                .map(|h| h.harness.clone())
        };
        assert_eq!(found("claude-q").as_deref(), Some("claude"));
        assert_eq!(found("codex-q").as_deref(), Some("codex"));
        assert_eq!(found("opencode-q").as_deref(), Some("opencode"));
        assert_eq!(found("antigravity-q").as_deref(), Some("antigravity"));
        let qualification = config.qualified_harnesses[3].qualification.clone();
        assert_eq!(
            config.installed_harnesses(&[qualification]).unwrap()[0].harness,
            "antigravity"
        );
        let mut static_route = config.clone();
        static_route.qualified_harnesses[2]
            .template_harness_qualifications
            .insert(
                "opencode-ollama".into(),
                aq_selection::harness_catalog::opencode_ollama_qualification(),
            );
        static_route.qualified_harnesses[2].ollama_models = vec!["qwen3.5:9b".into()];
        let legacy = static_route
            .installed_harnesses(std::slice::from_ref(
                &static_route.qualified_harnesses[2].qualification,
            ))
            .unwrap();
        assert!(legacy[0].template_harness_qualifications.is_empty());
        assert!(legacy[0].ollama_models.is_empty());
        config.qualified_harnesses[3].adapter.id =
            aq_selection::Text::new("aq.antigravity-result-local-adapter").unwrap();
        assert_eq!(
            config.validate().unwrap_err(),
            "antigravity_adapter_unqualified"
        );
        config.qualified_harnesses[3].adapter.id =
            aq_selection::Text::new("aq.antigravity-docker-result-local-adapter").unwrap();
        config.qualified_harnesses[3].cli_version = "unknown".into();
        assert_eq!(
            config.validate().unwrap_err(),
            "antigravity_version_unqualified"
        );
        config.qualified_harnesses.pop();
        let qualification = config.qualified_harnesses[2].qualification.clone();
        assert_eq!(
            config.installed_harnesses(&[qualification]).unwrap()[0].harness,
            "opencode"
        );
        config.qualified_harnesses[2].cli_version = "unknown".into();
        assert_eq!(
            config.validate().unwrap_err(),
            "opencode_version_unqualified"
        );
    }
    /// The observed provider comes from the harness catalog: one per harness,
    /// none for a harness observed under several providers or uncatalogued.
    #[test]
    fn worker_observed_providers_come_from_the_harness_catalog() {
        let observed = ["claude", "codex", "opencode", "antigravity", "gemini"]
            .map(|h| (h, worker_observed_provider(h)));
        assert_eq!(
            observed,
            [
                ("claude", Some("anthropic")),
                ("codex", Some("openai")),
                ("opencode", None),
                ("antigravity", Some("google")),
                ("gemini", None),
            ]
        );
    }
    /// The example's accounting block is the text an operator pastes: it must
    /// parse, validate, and cover the docker-local Claude and Codex harnesses.
    #[test]
    fn example_accounting_sources_validate_and_uncovered_harnesses_are_named() {
        let example = include_str!("../../../vault.production.example/config.toml");
        let block = &example[example
            .find("# [[intelligence.accounting.sources]]")
            .expect("example accounting block")..];
        let text: String = (block.lines())
            .map(|l| l.trim_start_matches('#').trim_start().to_owned() + "\n")
            .collect();
        #[derive(Deserialize)]
        struct Root {
            intelligence: Accounting,
        }
        #[derive(Deserialize)]
        struct Accounting {
            accounting: AccountingCatalog,
        }
        let accounting = toml::from_str::<Root>(&text)
            .unwrap()
            .intelligence
            .accounting;
        accounting.validate().unwrap();
        for (provider, harness, parser) in [
            ("anthropic", "claude", "claude-v1-9a9b8e8"),
            ("openai", "codex", "codex-rollout-67f0994"),
        ] {
            let source = accounting.source(provider, harness).unwrap();
            assert_eq!(source.parsers[0].parser.id.as_str(), parser);
            // The worker's usage events name the parser as their category claim.
            assert_eq!(source.parsers[0].parser, source.parsers[0].category_claim);
        }
        let harness = |name: &str| -> aq_selection::InstalledHarness {
            let artifact =
                serde_json::json!({"id": name, "version": "1", "digest": "a".repeat(64)});
            serde_json::from_value(serde_json::json!({
                "harness": name, "cli_version": "1", "adapter": artifact, "environment": artifact,
                "qualification": artifact, "failure_classifier": null, "capabilities": [],
                "limits": {"context_bytes": 1, "max_output_tokens": 1, "wall_time_ms": 1,
                    "memory_bytes": 1, "cpu_millis": 1, "process_limit": 1}
            }))
            .unwrap()
        };
        let mut config = IntelligenceConfig {
            revision: 1,
            credentials: vec![],
            qualified_harnesses: vec![harness("claude"), harness("gemini")],
            accounting,
            material_store: None,
        };
        let lines = config.unobserved_harnesses();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("qualified harness gemini has no"));
        let catalog = config.observation_catalog();
        let codex = (catalog["sources"].as_array().unwrap().iter())
            .find(|s| s["provider"] == "openai" && s["harness"] == "codex")
            .expect("the codex source is shown");
        assert_eq!(
            codex["parsers"][0]["parser"],
            serde_json::to_value(
                &config.accounting.source("openai", "codex").unwrap().parsers[0].parser
            )
            .unwrap()
        );
        assert_eq!(catalog["warnings"].as_array().unwrap().len(), 1);
        // a4c7e2b9: a codex source under another provider than the worker's
        // `openai` attaches no module to Codex launches. Naming the harness is
        // not enough; the warning names the exact pair.
        config.qualified_harnesses = vec![harness("claude"), harness("codex")];
        assert!(config.unobserved_harnesses().is_empty());
        let codex = (config.accounting.sources.iter_mut())
            .find(|s| s.harness == "codex")
            .unwrap();
        codex.provider = "openai-codex".into();
        let lines = config.unobserved_harnesses();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].contains("qualified harness codex")
                && lines[0].contains("provider = \"openai\" and harness = \"codex\""),
            "{lines:?}"
        );
        config.accounting = Default::default();
        assert_eq!(config.unobserved_harnesses().len(), 2);
        assert_eq!(
            config.observation_catalog()["sources"],
            serde_json::json!([])
        );
    }
    #[test]
    fn widened_lists_name_each_overridden_credential_and_admits_needs_enrollment() {
        let (listed, other) = (uuid::Uuid::from_u128(1), uuid::Uuid::from_u128(2));
        let default = credential(serde_json::json!({}));
        let restricted = credential(serde_json::json!({"allow_enrolled_nodes": false}));
        let unlisted = credential(serde_json::json!({"allowed_node_ids": []}));
        let config = |c: CredentialConfig| IntelligenceConfig {
            revision: 1,
            credentials: vec![c],
            qualified_harnesses: vec![],
            accounting: Default::default(),
            material_store: None,
        };
        let lines = config(default.clone()).widened_lists();
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].contains("credential test")
                && lines[0].contains("allow_enrolled_nodes = false")
        );
        assert!(config(restricted.clone()).widened_lists().is_empty());
        assert!(config(unlisted).widened_lists().is_empty());
        assert!(default.admits(listed, false) && default.admits(other, true));
        assert!(!default.admits(other, false), "revoked or not enrolled");
        assert!(!restricted.admits(other, true));
    }
}

pub mod material;

/// Preserve the registry's credential order while applying its existing node placement policy.
pub fn node_credentials(registry: &LoadedRegistry, node: uuid::Uuid) -> Vec<AuthorizedCredential> {
    registry
        .config
        .credentials
        .iter()
        .zip(&registry.credentials)
        .filter(|(config, _)| config.allows(node))
        .map(|(_, credential)| credential.clone())
        .collect()
}

mod registry;
pub use registry::CredentialDefinition;
pub mod inventory;
