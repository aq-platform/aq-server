//! One provider account and its validation against the harness catalog.
use crate::{Error, Limits, Result, invalid};
use aq_intelligence_config::CredentialConfig;
use aq_selection::{ArtifactRef, Text};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeSet;
use std::net::IpAddr;
use std::path::PathBuf;
use uuid::Uuid;

/// The catalog credential kind of a credential-free local endpoint.
pub const NONE_KIND: &str = "none";
/// The id prefix of a record's credential profile.
const PROFILE_PREFIX: &str = "aq.provider-record/";

/// `"all"`: every enrolled machine. A list: only those machines (node ids).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Machines {
    All(AllMachines),
    Only(Vec<Uuid>),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AllMachines {
    All,
}
impl Machines {
    pub fn all() -> Self {
        Self::All(AllMachines::All)
    }
    pub fn admits(&self, machine: Uuid) -> bool {
        match self {
            Self::All(_) => true,
            Self::Only(list) => list.contains(&machine),
        }
    }
}

/// A local endpoint's address on one machine (OpenCode with Ollama). The
/// catalog's URL template supplies the scheme and path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalEndpoint {
    pub machine: Uuid,
    pub host: String,
    pub port: u16,
}

/// What the owner supplies to `provider.add`. It never changes afterwards:
/// a different account or endpoint is another record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    pub provider: String,
    /// A catalog route's credential kind (`claude_oauth_token`,
    /// `codex_chatgpt_auth`, `antigravity_oauth_token`, `api_key`, `none`...).
    pub credential_kind: String,
    pub account_reference: String,
    pub endpoint_reference: String,
    pub machines: Machines,
    /// The shared login or key file on the server host, read as the
    /// configured `secret_file` was. Never for a local endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_file: Option<PathBuf>,
    /// Host and port per machine, for a local endpoint only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub local_endpoints: Vec<LocalEndpoint>,
}

/// A stored record. `sequence` orders records by creation; `enabled` is the
/// owner's switch (`provider.remove` turns it off).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub id: Uuid,
    pub sequence: u64,
    pub spec: Spec,
    pub enabled: bool,
    /// The original credential policy and identity of a cutover record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imported_credential: Option<CredentialConfig>,
}

fn valid_text(text: &str) -> bool {
    !text.is_empty() && text.len() <= 512 && !text.chars().any(char::is_control)
}
/// The address scope the catalog names for a local endpoint.
fn in_scope(host: &str, scope: &str) -> bool {
    let Ok(address) = host.parse::<IpAddr>() else {
        return scope == "loopback_or_link_local" && host == "localhost";
    };
    match scope {
        "loopback_or_link_local" => match address {
            IpAddr::V4(v4) => v4.is_loopback() || v4.is_link_local(),
            IpAddr::V6(v6) => v6.is_loopback() || (v6.segments()[0] & 0xffc0) == 0xfe80,
        },
        _ => false,
    }
}

impl Spec {
    /// The catalog harnesses that run this record's (provider, credential kind).
    pub fn harnesses(&self) -> impl Iterator<Item = &'static aq_harness_catalog::Harness> + '_ {
        (aq_harness_catalog::catalog().harnesses.iter())
            .filter(|h| h.route(&self.provider, &self.credential_kind).is_some())
    }
    pub fn is_local_endpoint(&self) -> bool {
        self.credential_kind == NONE_KIND
    }
    pub fn validate(&self, limits: &Limits) -> Result<()> {
        for text in [
            &self.provider,
            &self.credential_kind,
            &self.account_reference,
            &self.endpoint_reference,
        ] {
            if !valid_text(text) {
                return Err(invalid(
                    "provider, credential_kind, account_reference and endpoint_reference must be 1 to 512 bytes without control characters",
                ));
            }
        }
        let routes: Vec<_> = (self.harnesses())
            .filter_map(|h| h.route(&self.provider, &self.credential_kind))
            .collect();
        if routes.is_empty() {
            return Err(invalid(format!(
                "no harness in the harness catalog routes provider {} with credential kind {}",
                self.provider, self.credential_kind
            )));
        }
        if let Machines::Only(list) = &self.machines {
            let distinct = list.iter().collect::<BTreeSet<_>>().len() == list.len();
            if list.is_empty() || !distinct || list.iter().any(Uuid::is_nil) {
                return Err(invalid(
                    "machines must be \"all\" or a non-empty list of distinct machine ids",
                ));
            }
            if list.len() > limits.max_machines as usize {
                return Err(Error::Limit(format!(
                    "a record lists at most {} machines (setting global.provider_limits max_machines)",
                    limits.max_machines
                )));
            }
        }
        if let Some(path) = &self.source_file
            && (!path.is_absolute() || path.as_os_str().len() > 4096)
        {
            return Err(invalid(
                "source_file must be an absolute path on the server host",
            ));
        }
        if !self.is_local_endpoint() {
            if !self.local_endpoints.is_empty() {
                return Err(invalid(
                    "local_endpoints are only for a credential-free (none) local endpoint",
                ));
            }
            return Ok(());
        }
        self.validate_local_endpoints(&routes, limits)
    }
    fn validate_local_endpoints(
        &self,
        routes: &[&aq_harness_catalog::Route],
        limits: &Limits,
    ) -> Result<()> {
        if self.source_file.is_some() {
            return Err(invalid("a local endpoint needs no credential file"));
        }
        let scopes: Vec<_> = (routes.iter())
            .filter_map(|r| r.local_endpoint.as_ref())
            .map(|e| e.address_scope.as_str())
            .collect();
        if self.local_endpoints.is_empty() || scopes.is_empty() {
            return Err(invalid(
                "a local endpoint record needs a host and port for each machine",
            ));
        }
        if self.local_endpoints.len() > limits.max_machines as usize {
            return Err(Error::Limit(format!(
                "a record lists at most {} machines (setting global.provider_limits max_machines)",
                limits.max_machines
            )));
        }
        let mut seen = BTreeSet::new();
        for endpoint in &self.local_endpoints {
            if !seen.insert(endpoint.machine) || endpoint.machine.is_nil() {
                return Err(invalid("one local endpoint per machine"));
            }
            if !self.machines.admits(endpoint.machine) {
                return Err(invalid(
                    "a local endpoint names a machine outside the record's machines",
                ));
            }
            if endpoint.port == 0 || !scopes.iter().all(|s| in_scope(&endpoint.host, s)) {
                return Err(invalid(format!(
                    "local endpoint host must be a loopback or link-local address and port 1 to 65535 ({})",
                    scopes.join(", ")
                )));
            }
        }
        if let Machines::Only(list) = &self.machines
            && list.iter().any(|m| !seen.contains(m))
        {
            return Err(invalid("every listed machine needs its local endpoint"));
        }
        Ok(())
    }
}

impl Record {
    /// The credential profile: one stable identity per record. The record's
    /// definition never changes, so its version is always 1.
    pub fn profile(&self) -> Result<ArtifactRef> {
        if let Some(imported) = &self.imported_credential {
            return Ok(imported.credential.profile.clone());
        }
        let digest = aq_selection::Digest::of(self.profile_body()?.as_bytes());
        Ok(ArtifactRef {
            id: Text::new(format!("{PROFILE_PREFIX}{}", self.id))
                .map_err(|_| invalid("profile id"))?,
            version: Text::new("1").map_err(|_| invalid("profile version"))?,
            digest,
        })
    }
    /// The exact bytes the profile's digest names: an offer retains them as the
    /// profile's definition. An imported record keeps its configured definition.
    pub fn profile_body(&self) -> Result<String> {
        let s = &self.spec;
        let mut descriptor = json!({
            "schema_version": 1, "record": self.id, "provider": s.provider,
            "credential_kind": s.credential_kind, "account_reference": s.account_reference,
            "endpoint_reference": s.endpoint_reference,
        });
        descriptor.sort_all_objects();
        serde_json::to_string(&descriptor).map_err(|_| invalid("profile digest"))
    }
    /// The record a credential profile id names, if it is a record's.
    pub fn id_of_profile(profile_id: &str) -> Option<Uuid> {
        profile_id.strip_prefix(PROFILE_PREFIX)?.parse().ok()
    }
    /// The registry credential, as a configured entry would have been
    /// written. Revision 1 always: the switch is applied by selection's
    /// membership mask, so attempts that hold this credential keep renewing.
    pub fn credential(&self) -> Result<CredentialConfig> {
        if let Some(imported) = &self.imported_credential {
            return Ok(imported.clone());
        }
        let s = &self.spec;
        let kind = match s.credential_kind.as_str() {
            "api_key" | NONE_KIND => "api-key",
            _ => "subscription-login",
        };
        let (nodes, enrolled) = match &s.machines {
            Machines::All(_) if s.is_local_endpoint() => {
                (s.local_endpoints.iter().map(|e| e.machine).collect(), false)
            }
            Machines::All(_) => (Vec::new(), true),
            Machines::Only(list) => (list.clone(), false),
        };
        let delivery = (s.source_file.is_some() || kind == "subscription-login")
            .then_some("server_material_v1");
        let value = json!({
            "kind": kind,
            "credential": {
                "profile": self.profile()?, "provider": s.provider,
                "account_reference": s.account_reference, "endpoint_reference": s.endpoint_reference,
                "revision": 1, "enabled": true, "provisionable": false,
            },
            "allowed_node_ids": nodes,
            "allow_enrolled_nodes": enrolled,
            "secret_file": s.source_file,
            "delivery_mode": delivery,
            "local_endpoint": s.is_local_endpoint(),
        });
        serde_json::from_value(value).map_err(|e| invalid(format!("record credential: {e}")))
    }
}
