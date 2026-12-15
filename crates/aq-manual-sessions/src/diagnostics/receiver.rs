use super::*;

pub(super) struct Receiver {
    pub id: &'static str,
    features: Vec<String>,
    version: i32,
}

impl Receiver {
    pub(super) fn from_headers(headers: &HeaderMap) -> Result<Self> {
        let invalid = || bad("Invalid worker receiver advertisement");
        for name in ["x-aq-receiver-id", "x-aq-receiver-version"] {
            if headers.get_all(name).iter().nth(1).is_some() {
                return Err(invalid());
            }
        }
        let id = match headers.get("x-aq-receiver-id") {
            None => "legacy",
            Some(v) if v == "hosted" => "hosted",
            Some(v) if v == "local_diagnosis" => "local_diagnosis",
            _ => return Err(invalid()),
        };
        let version = headers
            .get("x-aq-receiver-version")
            .map(|v| v.to_str().map_err(|_| invalid()))
            .transpose()?;
        let version = match version {
            None | Some("1") if id == "legacy" => 1,
            Some("2") => 2,
            _ => return Err(invalid()),
        };
        let mut features = Vec::new();
        if let Some(value) = headers.get("x-aq-receiver-features") {
            let value = value.to_str().map_err(|_| invalid())?;
            if value.len() > 1024 {
                return Err(invalid());
            }
            for feature in value.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                if !feature
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                {
                    return Err(invalid());
                }
                if id == "hosted"
                    || (version == 2 && feature == held_slot::KIND)
                    || (id == "legacy" && feature == SLOT_RELEASE)
                    || (id == "legacy"
                        && version == 2
                        && matches!(feature, recovery::KIND | recovery::CACHED | recovery::ACK))
                {
                    features.push(feature.to_owned());
                }
            }
            features.sort_unstable();
            features.dedup();
        }
        Ok(Self {
            id,
            features,
            version,
        })
    }

    pub(super) fn supports(&self, kind: &str) -> bool {
        self.features.iter().any(|feature| feature == kind)
    }

    pub(super) fn job_kinds(&self) -> Vec<&str> {
        (self.version == 1)
            .then_some(SANDBOX_STARTUP)
            .into_iter()
            .chain(self.features.iter().map(String::as_str))
            .collect()
    }

    pub(super) async fn record(
        &self,
        conn: &mut sqlx::PgConnection,
        node: Uuid,
        boot: Option<Uuid>,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO worker_diagnostic_receivers(node_id,receiver_id,seen_at_ms,version,features,held_slot_boot_id)
             VALUES($1,$2,$3,$4,$5,$6)
             ON CONFLICT(node_id,receiver_id) DO UPDATE SET seen_at_ms=$3,version=$4,features=$5,held_slot_boot_id=$6",
        )
        .bind(node)
        .bind(self.id)
        .bind(now())
        .bind(self.version)
        .bind(json!(self.features))
        .bind(boot)
        .execute(conn)
        .await?;
        Ok(())
    }
}
