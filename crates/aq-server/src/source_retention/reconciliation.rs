//! Fixed, read-only native Git observations for one recorded import dispatch.
use super::*;

fn unresolved(reason: &str) -> AppError {
    AppError::UpdatesUnavailable(reason.into())
}

pub(super) fn verify_receipt(raw: &Value, receipt: &CentralRetentionReceipt) -> Result<()> {
    use aq_delivery::source_transport::{matches_import_receipt, receiver_id};
    if !matches_import_receipt(raw, receipt).map_err(internal)?
        || receiver_id(raw).is_none_or(|id| id.is_nil())
    {
        return Err(unresolved(
            "unverified import receipt; transfer remains pending",
        ));
    }
    Ok(())
}

pub(super) async fn observe_import(
    rt: &Runtime,
    transfer: &Transfer,
    receipt: &CentralRetentionReceipt,
) -> Result<Value> {
    let observe = async {
        let operation = read(
            rt,
            transfer,
            "operation.show",
            json!({"target_operation_id":transfer.op}),
        )
        .await?;
        let raw = completed_import(transfer, receipt, operation)?;
        inspect_checkpoint(rt, transfer).await?;
        Ok(raw)
    };
    tokio::time::timeout(Duration::from_secs(5), observe)
        .await
        .map_err(|_| unresolved("central Git import observation timed out"))?
}

async fn inspect_checkpoint(rt: &Runtime, transfer: &Transfer) -> Result<()> {
    let retention = read(
        rt,
        transfer,
        "retention.inspect",
        json!({"handle_id":transfer.manifest.artifact_id,"limit":1}),
    )
    .await?;
    let record = RetentionRecord(&retention);
    if !record.matches_checkpoint(&transfer.manifest) || !record.unreleased() {
        return Err(unresolved(
            "central Git retention is not active for this source",
        ));
    }
    Ok(())
}

pub(super) async fn verify_live_checkpoint(rt: &Runtime, transfer: &Transfer) -> Result<()> {
    let manifest = &transfer.manifest;
    let verify = async {
        inspect_checkpoint(rt, transfer).await?;
        if manifest.source.base != manifest.checkpoint {
            let ancestry = read(
                rt,
                transfer,
                "contains",
                json!({"ancestor":manifest.source.base,"descendant":manifest.checkpoint}),
            )
            .await?;
            if ancestry["semantics"] != "strict_commit_ancestry_v1" {
                return Err(unresolved("central Git checkpoint ancestry is unverified"));
            }
            if ancestry["contains"] != true {
                return Err(conflict(
                    "checkpoint does not descend from the admitted base",
                ));
            }
        }
        Ok(())
    };
    tokio::time::timeout(Duration::from_secs(5), verify)
        .await
        .map_err(|_| unresolved("central Git checkpoint verification timed out"))?
}

pub(super) fn completed_import(
    transfer: &Transfer,
    receipt: &CentralRetentionReceipt,
    mut operation: Value,
) -> Result<Value> {
    let manifest = &transfer.manifest;
    let mut payload = json!({
        "operation": "artifact.import",
        "repository_id": manifest.source.repository_id,
        "expected_binding_generation": manifest.source.binding_generation,
        "params": {"artifact_handle": manifest.artifact_id},
    });
    payload.sort_all_objects();
    if operation["version"] != 1
        || operation["id"] != transfer.op.to_string()
        || operation["payload"] != payload
        || operation["payload_hash"] != digest(&serde_json::to_vec(&payload).map_err(internal)?)
        || operation["generation"].as_u64().is_none_or(|n| n == 0)
    {
        return Err(unresolved(
            "central Git operation does not match the recorded import dispatch",
        ));
    }
    if operation["status"] != "complete"
        || operation.get("error") != Some(&Value::Null)
        || operation["phase"] == "indeterminate"
    {
        return Err(unresolved(
            "central Git reports no determinate completed import",
        ));
    }
    if operation["metadata"]["transfer_id"] != manifest.artifact_id.to_string()
        || operation["metadata"]["manifest_digest"] != receipt.manifest_digest
    {
        return Err(unresolved(
            "central Git import metadata does not match the staged manifest",
        ));
    }
    let raw = operation["result"].take();
    verify_receipt(&raw, receipt)?;
    Ok(raw)
}

async fn read(rt: &Runtime, t: &Transfer, operation: &str, params: Value) -> Result<Value> {
    let b = &t.manifest.source;
    let request_id = json!(Uuid::new_v4());
    let request = json!({
        "protocol_version":1,"request_id":request_id,"operation":operation,
        "repository_id":b.repository_id,"expected_binding_generation":b.binding_generation,
        "params":params,"deadline_ms":5000,
    });
    let mut reply = git_reply(rt, &request)
        .await
        .map_err(|_| unresolved("central Git import observation unavailable"))?;
    if reply["protocol_version"] == 1 && reply["request_id"] == request_id && reply["ok"] == false {
        return Err(match reply["error"]["code"].as_str() {
            Some("binding_conflict") => conflict("central Git repository binding changed"),
            Some("operation_not_found") => unresolved("central Git import operation is missing"),
            Some("retention_not_found") => unresolved("central Git retention handle is missing"),
            _ => unresolved("central Git import observation unavailable"),
        });
    }
    if !successful_reply(&reply, &request_id) || reply.get("operation_id").is_some() {
        return Err(unresolved("unverified central Git observation"));
    }
    Ok(reply["result"].take())
}
