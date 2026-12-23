//! Select the documented shape before deserializing so errors retain field names.
use super::{Access, RequestBody, Requirement, Service};
use serde::{Deserialize, de::Error};
use serde_json::Value;
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Source {
    target_project_id: Uuid,
    access: Access,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ServiceBody {
    service: Service,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Batch {
    workspace: Vec<Value>,
}

fn requirement(value: Value) -> Result<Requirement, String> {
    if !value.is_object() {
        return Err(
            "workspace requirement must be an object with target_project_id/access or service"
                .into(),
        );
    }
    if value.get("service").is_some() {
        if value.get("target_project_id").is_some() || value.get("access").is_some() {
            return Err("`service` cannot be combined with `target_project_id` or `access`".into());
        }
        let body: ServiceBody =
            serde_json::from_value(value).map_err(|e| format!("service: {e}"))?;
        Ok(Requirement::Service {
            service: body.service,
        })
    } else {
        let body: Source =
            serde_json::from_value(value).map_err(|e| format!("target_project_id/access: {e}"))?;
        Ok(Requirement::Source {
            target_project_id: body.target_project_id,
            access: body.access,
        })
    }
}

impl<'de> Deserialize<'de> for RequestBody {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        if value.get("workspace").is_some() {
            let batch: Batch = serde_json::from_value(value).map_err(D::Error::custom)?;
            let workspace = batch
                .workspace
                .into_iter()
                .enumerate()
                .map(|(i, value)| {
                    requirement(value).map_err(|e| D::Error::custom(format!("workspace[{i}]: {e}")))
                })
                .collect::<Result<_, _>>()?;
            Ok(Self::Batch { workspace })
        } else {
            requirement(value).map(Self::One).map_err(D::Error::custom)
        }
    }
}
