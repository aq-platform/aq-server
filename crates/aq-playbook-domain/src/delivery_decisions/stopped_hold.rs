//! The stopped-hold expiry playbook condition, evaluated over server facts.
use aq_playbook_host::model::{EvalContext, EvalLimits, EvalValue, Expr};
use serde_json::Value;
use std::sync::LazyLock;

/// Missing or unknown facts never authorize abandonment. Results remain on the
/// existing delivery/supervisor path; this condition authorizes only blind retries.
pub fn stopped_hold_expires(facts: Value) -> bool {
    static CONDITION: LazyLock<Expr> = LazyLock::new(|| {
        serde_json::from_str(include_str!("stopped_hold.condition.json"))
            .expect("valid stopped hold expiry playbook condition")
    });
    let context = EvalContext::from([("facts".into(), EvalValue::Known(facts))]);
    matches!(
        CONDITION.eval(&context, &EvalLimits::default()),
        Ok(EvalValue::Known(Value::Bool(true)))
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stopped_hold_expiry_incidents_and_result_without_settlement() {
        let bare = json!({"has_result":false,"retention":"retained",
            "node_slot_held":false,"owner_hold":false,"owner_decision":false,
            "effects":"quiescent","publication_indeterminate":false});
        // 19c8374c and d7a8dea8 (D6/D7), 02ccd5c0 (H7), c7510b4a (H9).
        // Auto-settlement is deliberately not a policy input: a result always wins.
        for patch in [
            json!({"has_result":true,"owner_hold":true}),
            json!({"has_result":true,"owner_hold":true}),
            json!({"has_result":true,"retention":"pending"}),
            json!({"retention":"pending","node_slot_held":true}),
            json!({"has_result":true}),
            json!({"owner_hold":true}),
            json!({"owner_decision":true}),
            json!({"effects":"pending"}),
            json!({"publication_indeterminate":true}),
        ] {
            let mut facts = bare.clone();
            facts
                .as_object_mut()
                .unwrap()
                .extend(patch.as_object().unwrap().clone());
            assert!(!stopped_hold_expires(facts.clone()), "{facts}");
        }
        assert!(stopped_hold_expires(bare));
        assert!(!stopped_hold_expires(json!({})));
    }
}
