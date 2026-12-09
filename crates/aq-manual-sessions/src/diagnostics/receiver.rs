use super::*;

pub(super) struct Receiver {
    pub id: &'static str,
    pub version: i32,
    pub features: Vec<&'static str>,
}
impl Receiver {
    pub fn from_headers(headers: &HeaderMap) -> Self {
        let header = |key| headers.get(key).and_then(|v| v.to_str().ok());
        let version_two = header("x-aq-receiver-version") == Some("2");
        let id = match header("x-aq-receiver-id") {
            None if !headers.contains_key("x-aq-receiver-id") => "legacy",
            Some("local_diagnosis") if version_two => "local_diagnosis",
            Some("hosted") if version_two => "hosted",
            _ => "unknown",
        };
        let mut features = Vec::new();
        if version_two {
            let advertised = header("x-aq-receiver-features").unwrap_or_default();
            for kind in [
                held_slot::KIND,
                recovery::KIND,
                recovery::CACHED,
                "sandbox_startup_v1",
                "receiver_update_v1",
                "service_restart_v1",
            ] {
                if (id == "hosted"
                    || (id != "unknown" && kind == held_slot::KIND)
                    || (id == "local_diagnosis"
                        && matches!(kind, recovery::KIND | recovery::CACHED)))
                    && advertised.split(',').any(|item| item.trim() == kind)
                {
                    features.push(kind);
                }
            }
        } else if id == "legacy"
            && !headers.contains_key("x-aq-receiver-features")
            && !headers.contains_key("x-aq-receiver-version")
        {
            features.push("sandbox_startup_v1");
        }
        Self {
            id,
            version: if version_two { 2 } else { 1 },
            features,
        }
    }
}
