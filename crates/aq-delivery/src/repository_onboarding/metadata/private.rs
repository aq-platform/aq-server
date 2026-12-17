//! GitHub Free returns a plan error from branch rules even when the App
//! can read the branch. Only explicit proof of an unprotected private
//! branch can replace the otherwise mandatory signature rules lookup.
use serde_json::Value;

const PLAN: &str = "Upgrade to GitHub Pro or make this repository public to enable this feature.";
const RULES: &str = "https://docs.github.com/rest/repos/rules#get-rules-for-a-branch";

pub(super) fn plan_response(api: &str, body: &Value) -> bool {
    api == "https://api.github.com"
        && body["status"] == "403"
        && body["message"] == PLAN
        && body["documentation_url"] == RULES
}

pub(super) fn unprotected(name: &str, repository: &Value, branch: &str, detail: &Value) -> bool {
    let protection = &detail["protection"];
    let checks = &protection["required_status_checks"];
    repository["full_name"]
        .as_str()
        .is_some_and(|v| v.eq_ignore_ascii_case(name))
        && repository["private"] == true
        && repository["archived"] == false
        && repository["disabled"] == false
        && detail["name"] == branch
        && detail["commit"]["sha"].as_str().is_some_and(|v| {
            v.len() == 40
                && v.bytes().all(|b| b.is_ascii_hexdigit())
                && v.bytes().any(|b| b != b'0')
        })
        && detail["protected"] == false
        && protection["enabled"] == false
        && checks["enforcement_level"] == "off"
        && checks["contexts"].as_array().is_some_and(Vec::is_empty)
        && checks["checks"].as_array().is_some_and(Vec::is_empty)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn recognizes_only_the_github_plan_error() {
        let api = "https://api.github.com";
        let body = json!({"status":"403","message":PLAN,"documentation_url":RULES});
        assert!(plan_response(api, &body));
        assert!(!plan_response("https://example.com", &body));
        for (key, replacement) in [
            ("status", "404"),
            ("message", "Resource not accessible by integration"),
            ("message", "API rate limit exceeded"),
            ("documentation_url", "https://docs.github.com/rest"),
        ] {
            let mut denied = body.clone();
            denied[key] = replacement.into();
            assert!(!plan_response(api, &denied));
        }
    }

    #[test]
    fn requires_explicit_branch_identity_and_protection_evidence() {
        let repo =
            json!({"full_name":"acme/widgets","private":true,"archived":false,"disabled":false});
        let branch = json!({"name":"main","protected":false,"commit":{"sha":"1".repeat(40)},
            "protection":{"enabled":false,"required_status_checks":{"enforcement_level":"off","contexts":[],"checks":[]}}});
        let accept =
            |repo: &Value, branch: &Value| unprotected("acme/widgets", repo, "main", branch);
        assert!(accept(&repo, &branch));
        for (key, value) in [
            ("private", json!(false)),
            ("archived", json!(true)),
            ("disabled", json!(true)),
            ("full_name", json!("other/widgets")),
        ] {
            let mut other = repo.clone();
            other[key] = value;
            assert!(!accept(&other, &branch));
        }
        for (path, value) in [
            ("/name", json!("other")),
            ("/commit/sha", json!("")),
            ("/protected", json!(true)),
            ("/protection/enabled", json!(true)),
            (
                "/protection/required_status_checks/enforcement_level",
                json!("everyone"),
            ),
            ("/protection/required_status_checks/contexts", json!(["ci"])),
            (
                "/protection/required_status_checks/checks",
                json!([{"context":"ci"}]),
            ),
        ] {
            let mut protected = branch.clone();
            *protected.pointer_mut(path).unwrap() = value;
            assert!(!accept(&repo, &protected));
            *protected.pointer_mut(path).unwrap() = Value::Null;
            assert!(!accept(&repo, &protected));
        }
    }
}
