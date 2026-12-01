//! Graph Context limits in `settings.profiles.limits.show` / `.set`, under
//! `limits.graph`. Older stored limits use the documented default of 200.
use serde::{Deserialize, Serialize};

/// Context's `limit` maximum in the pinned aq-graph OpenAPI specification.
pub const CONTEXT_MAX: u16 = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GraphLimits {
    /// Maximum related nodes requested per Context (1..=200, default 200).
    pub context_relationship_limit: u16,
}

impl Default for GraphLimits {
    fn default() -> Self {
        Self {
            context_relationship_limit: CONTEXT_MAX,
        }
    }
}

impl GraphLimits {
    pub fn validate(&self) -> Result<(), String> {
        if !(1..=CONTEXT_MAX).contains(&self.context_relationship_limit) {
            return Err(format!(
                "graph.context_relationship_limit must be between 1 and {CONTEXT_MAX}"
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_limit_defaults_and_graph_maximum() {
        let mut limits = crate::StoreLimits::default();
        let mut old = serde_json::to_value(limits).unwrap();
        assert_eq!(old["graph"]["context_relationship_limit"], 200);
        old.as_object_mut().unwrap().remove("graph");
        assert_eq!(
            serde_json::from_value::<crate::StoreLimits>(old)
                .unwrap()
                .graph,
            limits.graph
        );
        assert_eq!(limits.graph.context_relationship_limit, 200);
        assert!(limits.graph.validate().is_ok());
        for value in [0, CONTEXT_MAX + 1, u16::MAX] {
            limits.graph.context_relationship_limit = value;
            assert!(limits.graph.validate().is_err());
        }
    }
}
