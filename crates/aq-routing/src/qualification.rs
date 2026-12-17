//! Explicit requirements on a queued task. The selected level still determines
//! the exact model, native reasoning effort and harness combinations on offer.
use serde::{Deserialize, Deserializer, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Risk {
    Low,
    Medium,
    High,
    VeryHigh,
}
impl Risk {
    pub fn approved_by(self, maximum: &str) -> bool {
        let limit = match maximum {
            "low" => Self::Low,
            "medium" => Self::Medium,
            "high" => Self::High,
            "very_high" => Self::VeryHigh,
            _ => return false,
        };
        self <= limit
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Locality {
    Balanced,
    PreferLocal,
    LocalOnly,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Qualification {
    pub risk: Risk,
    pub locality: Locality,
    pub capabilities: Vec<String>,
}

impl Qualification {
    pub fn valid(&self) -> bool {
        self.capabilities.len() <= 12
            && self.capabilities.iter().enumerate().all(|(index, name)| {
                (1..=32).contains(&name.len())
                    && name.as_bytes()[0].is_ascii_lowercase()
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                    && !self.capabilities[..index].contains(name)
            })
    }
}

// Old routes omit qualification entirely. Explicit null or a malformed
// requirement must never be interpreted as the legacy unrestricted policy.
pub(crate) fn present<'de, D: Deserializer<'de>>(de: D) -> Result<Option<Qualification>, D::Error> {
    let value = Qualification::deserialize(de)?;
    if !value.valid() {
        return Err(serde::de::Error::custom("invalid route capability list"));
    }
    Ok(Some(value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BalancingPolicy;
    use serde_json::{Value, json};

    #[test]
    fn risk_is_an_explicit_upper_bound() {
        assert!(Risk::Low.approved_by("low"));
        assert!(Risk::Medium.approved_by("high"));
        assert!(Risk::High.approved_by("very_high"));
        assert!(!Risk::VeryHigh.approved_by("high"));
        assert!(!Risk::High.approved_by("medium"));
        assert!(!Risk::Low.approved_by("unknown"));
    }

    #[test]
    fn old_policies_round_trip_without_a_new_key_and_new_policy_is_strict() {
        let legacy: BalancingPolicy = serde_json::from_value(json!({})).unwrap();
        assert!(legacy.qualification.is_none());
        assert!(
            serde_json::to_value(legacy)
                .unwrap()
                .get("qualification")
                .is_none()
        );
        let valid = json!({"risk":"very_high","capabilities":["git_history","postgres_17"],"locality":"local_only"});
        let parse = |value: Value| {
            serde_json::from_value::<BalancingPolicy>(json!({"qualification":value}))
        };
        assert!(parse(valid.clone()).unwrap().valid());
        assert!(parse(Value::Null).is_err());
        for field in ["capabilities", "risk", "locality"] {
            let mut bad = valid.clone();
            bad.as_object_mut().unwrap().remove(field);
            assert!(parse(bad).is_err());
        }
        for caps in [
            json!(["duplicate", "duplicate"]),
            json!([""]),
            json!(["1bad"]),
            json!(["Git"]),
            json!(["repo:write"]),
            json!(["a".repeat(33)]),
            json!((0..13).map(|n| format!("a{n}")).collect::<Vec<_>>()),
        ] {
            let mut bad = valid.clone();
            bad["capabilities"] = caps;
            assert!(parse(bad).is_err());
        }
    }
}
