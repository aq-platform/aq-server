//! Host watcher evidence for the exact integrated revision of an AQ-managed repository.
use crate::{
    DeliveryError, Result, main_sync::MainSync, retained_publication::Identity,
    source_checks::hex40,
};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::Sha256;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};
use tokio::io::AsyncReadExt;
use uuid::Uuid;

const DOMAIN: &[u8] = b"aq.host-ci-receipt.v1\0";
const MAX_RECEIPT_BYTES: u64 = 16 * 1024;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Watcher {
    pub required_suite: String,
    pub max_age_seconds: u32,
    pub receipt_file: PathBuf,
    pub key_file: PathBuf,
}

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SignedReceipt {
    receipt: Value,
    mac: String,
}

/// Construction requires authenticating and binding the watcher receipt.
#[derive(Clone, PartialEq, Eq)]
pub struct VerifiedReceipt {
    signed: SignedReceipt,
    subject: Receipt,
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Receipt {
    schema_version: u32,
    project_id: Uuid,
    repository_id: Uuid,
    binding_generation: u64,
    commit: String,
    tree: String,
    suite: String,
    completed_at_ms: i64,
    steps: BTreeMap<String, Step>,
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Step {
    exit_code: i32,
    log_sha256: String,
}

fn refused(reason: &'static str) -> DeliveryError {
    DeliveryError::InvalidInput(reason)
}

async fn bounded_file(path: &Path, max: u64) -> Option<Vec<u8>> {
    if !tokio::fs::metadata(path).await.ok()?.is_file() {
        return None;
    }
    let file = tokio::fs::File::open(path).await.ok()?;
    let mut bytes = Vec::new();
    file.take(max + 1).read_to_end(&mut bytes).await.ok()?;
    (bytes.len() as u64 <= max).then_some(bytes)
}

impl Watcher {
    pub async fn observe(&self, main: &MainSync, tree: &str, now: i64) -> Result<VerifiedReceipt> {
        let bytes = bounded_file(&self.receipt_file, MAX_RECEIPT_BYTES)
            .await
            .ok_or_else(|| refused("host CI receipt is missing or unreadable"))?;
        let wire =
            aq_agent_api::parse(&bytes).map_err(|_| refused("host CI receipt is malformed"))?;
        let signed: SignedReceipt =
            serde_json::from_value(wire).map_err(|_| refused("host CI receipt is malformed"))?;
        let key = bounded_file(&self.key_file, 32)
            .await
            .filter(|key| key.len() == 32)
            .ok_or_else(|| refused("host CI receipt producer is unconfigured"))?;
        let subject = signed.verify(self, &key, main, tree, now)?;
        Ok(VerifiedReceipt { signed, subject })
    }
}

impl SignedReceipt {
    fn verify(
        &self,
        watcher: &Watcher,
        key: &[u8],
        main: &MainSync,
        tree: &str,
        now: i64,
    ) -> Result<Receipt> {
        let unauthenticated = || refused("host CI receipt is unauthenticated");
        let mac = hex::decode(&self.mac).map_err(|_| unauthenticated())?;
        let payload = aq_agent_api::canonical(&self.receipt).map_err(|_| unauthenticated())?;
        let mut verifier = Hmac::<Sha256>::new_from_slice(key).map_err(|_| unauthenticated())?;
        verifier.update(DOMAIN);
        verifier.update(&payload);
        verifier.verify_slice(&mac).map_err(|_| unauthenticated())?;
        let receipt: Receipt = serde_json::from_value(self.receipt.clone())
            .map_err(|_| refused("host CI receipt is malformed"))?;
        if receipt.schema_version != 1
            || receipt.project_id != main.project_id
            || receipt.repository_id != main.repository_id
            || receipt.binding_generation != main.binding_generation
            || receipt.commit != main.head
            || !hex40(tree)
            || receipt.tree != tree
            || watcher.required_suite.trim().is_empty()
            || receipt.suite != watcher.required_suite
        {
            return Err(refused(
                "host CI receipt does not match the bound project, revision or required suite",
            ));
        }
        let age = now.saturating_sub(receipt.completed_at_ms);
        if receipt.completed_at_ms <= 0
            || age < 0
            || age >= i64::from(watcher.max_age_seconds) * 1000
        {
            return Err(refused("host CI receipt is stale or from the future"));
        }
        if receipt.steps.is_empty()
            || receipt.steps.values().any(|step| {
                step.exit_code != 0
                    || step.log_sha256.len() != 64
                    || !step.log_sha256.bytes().all(|b| b.is_ascii_hexdigit())
            })
        {
            return Err(refused(
                "host CI receipt does not attest passing required CI",
            ));
        }
        Ok(receipt)
    }
}

impl VerifiedReceipt {
    pub(crate) fn matches(&self, id: &Identity, main: &str) -> bool {
        self.subject.project_id == id.project_id
            && self.subject.repository_id == id.repository_id
            && self.subject.binding_generation == id.binding_generation
            && self.subject.commit == main
    }

    pub(crate) fn suite(&self) -> &str {
        &self.subject.suite
    }
}

impl Serialize for VerifiedReceipt {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        self.signed.serialize(serializer)
    }
}

#[cfg(test)]
mod tests;
