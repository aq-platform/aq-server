//! Optional worker evidence about the workspace services (for example
//! `postgres`) an attempt requested, sent with the Started and granted-closure
//! requests (task bd9a1c5e, worker task fc84cd07).
//!
//! The Started and closure DTOs, their schemas and the phase-terminal contract
//! digest computed from those schemas are frozen, so the evidence is not one
//! of their fields. It is an optional top-level `service_provisioning` member
//! of the JSON document a worker posts to a Started or launch-closure route
//! (for the phase-terminal routes, a sibling of `original`). [`split`] removes
//! it before the frozen decoder runs: a request without it is handled exactly
//! as before, byte for byte, and the request digest and receipt never cover
//! it. Its schema is [`schema`] (`artifacts/service-provisioning.schema.json`).
//!
//! Recording it is a worker claim made visible to supervisors. It does not
//! prove a service ran, grant anything, or change the attempt's authority.
use crate::*;

/// Most services one request may report.
pub const MAX_SERVICES: usize = 16;
/// Longest service name, reason code and version.
pub const MAX_NAME_BYTES: usize = 64;
/// Longest free-text detail.
pub const MAX_DETAIL_BYTES: usize = 512;

/// Largest encoded `service_provisioning` member. A route accepts a request
/// this much larger than its frozen bound; the rest must still fit that bound.
pub const MAX_MEMBER_BYTES: usize = 16_384;

/// The reason code for a requested service the worker could not provide.
pub const REQUIRED_SERVICE_UNAVAILABLE: &str = "required_service_unavailable";

/// Per requested service, whether the worker provided it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ServiceProvisioning {
    pub workspace_required: bool,
    pub backend: ServiceBackend,
    #[schemars(length(max = 16))]
    pub services: Vec<ServiceEvidence>,
}

/// The worker backend that attempted to provision workspace services.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ServiceBackend {
    DockerLocal,
    Native,
    Host,
    Synthetic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ServiceStatus {
    Provided,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ServiceEvidence {
    /// The requested service, for example `postgres`.
    #[schemars(length(min = 1, max = 64), regex(pattern = r"^[a-z0-9][a-z0-9._-]*$"))]
    pub service: String,
    pub status: ServiceStatus,
    /// Optional open reason code, for example `required_service_unavailable`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 64))]
    pub reason: Option<String>,
    /// Human-readable detail; no control characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 512))]
    pub detail: Option<String>,
    /// The provided service's version, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 64))]
    pub version: Option<String>,
}

fn name(value: &str, first: fn(u8) -> bool, rest: fn(u8) -> bool) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= MAX_NAME_BYTES
        && first(bytes[0])
        && bytes[1..].iter().all(|b| rest(*b))
}
fn text(value: &str, max: usize) -> bool {
    !value.trim().is_empty() && value.len() <= max && !value.chars().any(char::is_control)
}

impl ServiceEvidence {
    pub fn validate(&self) -> Result<()> {
        require(
            name(
                &self.service,
                |b| b.is_ascii_lowercase() || b.is_ascii_digit(),
                |b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b),
            ),
            "service_provisioning service name",
        )?;
        if let Some(reason) = &self.reason {
            require(
                text(reason, MAX_NAME_BYTES),
                "service_provisioning reason code",
            )?;
        }
        if let Some(detail) = &self.detail {
            require(
                text(detail, MAX_DETAIL_BYTES),
                "service_provisioning detail",
            )?;
        }
        if let Some(version) = &self.version {
            require(
                text(version, MAX_NAME_BYTES),
                "service_provisioning version",
            )?;
        }
        Ok(())
    }
}

impl ServiceProvisioning {
    pub fn validate(&self) -> Result<()> {
        require(
            self.services.len() <= MAX_SERVICES,
            "service_provisioning service count",
        )?;
        for (i, service) in self.services.iter().enumerate() {
            service.validate()?;
            require(
                self.services[..i]
                    .iter()
                    .all(|other| other.service != service.service),
                "service_provisioning duplicate service",
            )?;
        }
        Ok(())
    }
}

/// Decode and validate a `service_provisioning` JSON value, with a message that
/// names what is wrong (an unknown status, a missing backend, a bad name).
pub fn diagnose(value: &serde_json::Value) -> std::result::Result<ServiceProvisioning, String> {
    let decoded: ServiceProvisioning = serde_json::from_value(value.clone())
        .map_err(|error| format!("invalid service_provisioning: {error}"))?;
    decoded
        .validate()
        .map_err(|Invalid(why)| format!("invalid {why}"))?;
    Ok(decoded)
}

/// The JSON Schema of the `service_provisioning` object.
pub fn schema() -> serde_json::Value {
    let mut value = serde_json::to_value(schemars::schema_for!(ServiceProvisioning))
        .expect("service provisioning schema");
    value["$id"] = serde_json::json!("urn:aq:service-provisioning:1");
    value["$comment"] = serde_json::json!(
        "Optional top-level `service_provisioning` member of a document posted to a Started or launch-closure route (for phase-terminal routes, a sibling of `original`). Removed before the frozen request decoder; never covered by the request digest. Absent on requests from workers that predate it. A worker claim, not server verification."
    );
    value
}

/// The member name in a Started or launch-closure request document.
pub const MEMBER: &str = "service_provisioning";

/// Separate the optional evidence from a posted request document.
///
/// Returns the bytes for the frozen decoder and the evidence. When the
/// document has no top-level `service_provisioning` member the original bytes
/// are returned unchanged (and so are bytes that are not a JSON object: the
/// frozen decoder reports those). A `null` member is the same as an absent
/// one. A present member that is not a valid [`ServiceProvisioning`] is an
/// error naming the problem. Duplicate keys anywhere in a document that is
/// rewritten are refused, as the frozen decoders refuse them.
pub fn split(
    bytes: &[u8],
) -> std::result::Result<(std::borrow::Cow<'_, [u8]>, Option<ServiceProvisioning>), String> {
    use std::borrow::Cow;
    if !bytes.windows(MEMBER.len()).any(|w| w == MEMBER.as_bytes()) {
        return Ok((Cow::Borrowed(bytes), None));
    }
    let Ok(Strict(serde_json::Value::Object(mut document))) = serde_json::from_slice(bytes) else {
        return Ok((Cow::Borrowed(bytes), None));
    };
    let Some(member) = document.remove(MEMBER) else {
        return Ok((Cow::Borrowed(bytes), None));
    };
    let evidence = match member {
        serde_json::Value::Null => None,
        value if serde_json::to_vec(&value).map_or(true, |v| v.len() > MAX_MEMBER_BYTES) => {
            return Err(format!(
                "invalid service_provisioning: larger than {MAX_MEMBER_BYTES} bytes"
            ));
        }
        value => Some(diagnose(&value)?),
    };
    let rest = serde_json::to_vec(&document).map_err(|_| "invalid request document".to_owned())?;
    Ok((Cow::Owned(rest), evidence))
}

/// A JSON value whose objects have no duplicate keys.
struct Strict(serde_json::Value);
impl<'de> Deserialize<'de> for Strict {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        d.deserialize_any(StrictVisitor).map(Strict)
    }
}
struct StrictVisitor;
impl<'de> serde::de::Visitor<'de> for StrictVisitor {
    type Value = serde_json::Value;
    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a JSON value")
    }
    fn visit_bool<E>(self, v: bool) -> std::result::Result<Self::Value, E> {
        Ok(v.into())
    }
    fn visit_i64<E>(self, v: i64) -> std::result::Result<Self::Value, E> {
        Ok(v.into())
    }
    fn visit_u64<E>(self, v: u64) -> std::result::Result<Self::Value, E> {
        Ok(v.into())
    }
    fn visit_f64<E>(self, v: f64) -> std::result::Result<Self::Value, E> {
        Ok(v.into())
    }
    fn visit_str<E>(self, v: &str) -> std::result::Result<Self::Value, E> {
        Ok(v.into())
    }
    fn visit_string<E>(self, v: String) -> std::result::Result<Self::Value, E> {
        Ok(v.into())
    }
    fn visit_unit<E>(self) -> std::result::Result<Self::Value, E> {
        Ok(serde_json::Value::Null)
    }
    fn visit_seq<A: serde::de::SeqAccess<'de>>(
        self,
        mut seq: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        let mut values = Vec::new();
        while let Some(Strict(value)) = seq.next_element()? {
            values.push(value);
        }
        Ok(values.into())
    }
    fn visit_map<A: serde::de::MapAccess<'de>>(
        self,
        mut map: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        let mut object = serde_json::Map::new();
        while let Some(key) = map.next_key::<String>()? {
            let Strict(value) = map.next_value()?;
            if object.insert(key, value).is_some() {
                return Err(serde::de::Error::custom("duplicate object key"));
            }
        }
        Ok(object.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fixture() -> serde_json::Value {
        serde_json::from_str(include_str!(
            "../artifacts/service-provisioning.fixture.json"
        ))
        .unwrap()
    }

    #[test]
    fn published_schema_and_fixture_match() {
        let published: serde_json::Value = serde_json::from_str(include_str!(
            "../artifacts/service-provisioning.schema.json"
        ))
        .unwrap();
        assert_eq!(schema(), published);
        let f = fixture();
        for valid in f["valid"].as_array().unwrap() {
            let decoded = diagnose(valid).unwrap();
            assert_eq!(serde_json::to_value(&decoded).unwrap(), *valid);
        }
        for case in f["forward_compatible"].as_array().unwrap() {
            let decoded = diagnose(&case["value"]).unwrap();
            assert_eq!(serde_json::to_value(&decoded).unwrap(), case["expected"]);
        }
        for case in f["invalid"].as_array().unwrap() {
            let error = diagnose(&case["value"]).unwrap_err();
            let expected = case["error_contains"].as_str().unwrap();
            assert!(error.contains(expected), "{error} lacks {expected}");
        }
    }

    #[test]
    fn absent_member_keeps_the_exact_bytes() {
        for body in [
            br#"{"schema_version":1}"#.as_slice(),
            br#"{"schema_version":1,"service_provisioning":"#,
            br#"[1,2]"#,
            br#"{"original":{"service_provisioning":{}}}"#,
        ] {
            let (rest, evidence) = split(body).unwrap();
            assert_eq!(&*rest, body);
            assert!(evidence.is_none());
        }
    }

    #[test]
    fn present_member_is_removed_and_validated() {
        let valid = &fixture()["valid"][0];
        let body =
            serde_json::to_vec(&json!({"schema_version":1,"service_provisioning":valid})).unwrap();
        let (rest, evidence) = split(&body).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&rest).unwrap(),
            json!({"schema_version":1})
        );
        assert_eq!(serde_json::to_value(evidence.unwrap()).unwrap(), *valid);
        let (rest, evidence) = split(br#"{"a":1,"service_provisioning":null}"#).unwrap();
        assert_eq!(&*rest, br#"{"a":1}"#);
        assert!(evidence.is_none());
        let mut extended = valid.clone();
        extended["future_envelope_key"] = json!({"any": "shape"});
        extended["services"][0]["future_service_key"] = json!([1, true]);
        extended["services"][0]["reason"] = json!("Future-Reason.v2");
        let body = serde_json::to_vec(&json!({"service_provisioning":extended})).unwrap();
        let (_, evidence) = split(&body).unwrap();
        let shown = serde_json::to_value(evidence.unwrap()).unwrap();
        assert_eq!(shown["services"][0]["reason"], "Future-Reason.v2");
        assert!(shown.get("future_envelope_key").is_none());
        assert!(shown["services"][0].get("future_service_key").is_none());
        extended["services"][0]["status"] = json!("lost");
        let error = diagnose(&extended).unwrap_err();
        assert!(error.contains("unknown variant `lost`"), "{error}");
    }

    #[test]
    fn started_and_closure_decode_with_and_without_evidence() {
        let started: serde_json::Value =
            serde_json::from_str(include_str!("../artifacts/started.fixture.json")).unwrap();
        let closures: serde_json::Value =
            serde_json::from_str(include_str!("../artifacts/granted-closure.fixture.json"))
                .unwrap();
        for (is_started, original) in [
            (true, started),
            (false, closures["valid_requests"][0].clone()),
        ] {
            for evidence in [None, Some(fixture()["valid"][0].clone())] {
                let mut document = original.clone();
                if let Some(value) = &evidence {
                    document[MEMBER] = value.clone();
                }
                let bytes = serde_json::to_vec(&document).unwrap();
                let (rest, decoded) = split(&bytes).unwrap();
                assert_eq!(decoded.map(|v| serde_json::to_value(v).unwrap()), evidence);
                let decoded = if is_started {
                    serde_json::to_value(crate::started::decode_request(&rest).unwrap()).unwrap()
                } else {
                    serde_json::to_value(crate::granted_closure::decode_request(&rest).unwrap())
                        .unwrap()
                };
                assert_eq!(decoded, original);
            }
        }
    }

    #[test]
    fn duplicate_keys_are_never_collapsed_by_the_rewrite() {
        // The rewrite is skipped, so the frozen decoder sees the original
        // bytes and refuses the duplicate (and the unknown member) itself.
        let body = br#"{"a":1,"a":2,"service_provisioning":null}"#;
        let (rest, evidence) = split(body).unwrap();
        assert_eq!(&*rest, body);
        assert!(evidence.is_none());
    }

    #[test]
    fn bounds_and_status_rules() {
        let one = |service: &str, status: &str, reason: Option<&str>| {
            let mut entry = json!({"service":service,"status":status});
            if let Some(reason) = reason {
                entry["reason"] = json!(reason);
            }
            diagnose(&json!({"workspace_required":true,"backend":"native","services":[entry]}))
        };
        one("postgres", "provided", None).unwrap();
        one(
            "postgres",
            "unavailable",
            Some(REQUIRED_SERVICE_UNAVAILABLE),
        )
        .unwrap();
        one("postgres", "unavailable", None).unwrap();
        one("postgres", "provided", Some("x")).unwrap();
        assert!(one("Postgres", "provided", None).is_err());
        assert!(one("", "provided", None).is_err());
        assert!(one(&"a".repeat(65), "provided", None).is_err());
        one("postgres", "unavailable", Some("Future-Reason.v2")).unwrap();
        diagnose(&json!({"workspace_required":false,"backend":"synthetic","services":[]})).unwrap();
        let many: Vec<_> = (0..=MAX_SERVICES)
            .map(|i| json!({"service":format!("s{i}"),"status":"provided"}))
            .collect();
        assert!(
            diagnose(&json!({"workspace_required":true,"backend":"native","services":many}))
                .is_err()
        );
        let detail = json!({"workspace_required":true,"backend":"native","services":[{"service":"redis","status":"provided","detail":"a\u{0007}b"}]});
        assert!(diagnose(&detail).is_err());
    }
}
