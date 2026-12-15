use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use uuid::Uuid;

/// Narrow server-configured aq-git v1 read for project policy. No caller path,
/// URL, credential, arbitrary operation or private Git state is accepted.
#[derive(Debug)]
pub enum RepositoryVerification {
    Verified(u64),
    Absent,
    Stale(Option<u64>),
    Forbidden,
    Unavailable,
    Unreachable,
    Unsupported,
}
#[derive(Deserialize)]
struct VerificationEnvelope {
    protocol_version: u32,
    request_id: String,
    ok: bool,
    result: Option<VerificationRepository>,
    #[serde(default, deserialize_with = "present_value")]
    error: Option<Value>,
}
#[derive(Deserialize)]
struct VerificationRepository {
    repository_id: Uuid,
    binding_generation: u64,
    mode: String,
    object_format: String,
    /// aq-git binding allowlist; a publication policy may only name one of these.
    #[serde(default)]
    allowed_targets: Vec<String>,
}
/// Exact spelling: aq-git authorizes the literal branch, so case-folding here
/// would admit a policy aq-git later refuses with `unsupported_feature`.
fn target_allowed(allowed: &[String], target: Option<&str>) -> bool {
    target.is_none_or(|t| allowed.iter().any(|a| a == t))
}
fn present_value<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<Value>, D::Error> {
    Ok(Some(Value::deserialize(d)?))
}
pub async fn verify_repository(
    socket: &std::path::Path,
    id: Uuid,
    generation: u64,
    publication_target: Option<&str>,
) -> RepositoryVerification {
    let request_id = format!("project-repo-{}", Uuid::new_v4());
    let request = json!({"protocol_version":1,"request_id":request_id,"operation":"repo.show","repository_id":id,"expected_binding_generation":generation,"params":{},"deadline_ms":5000});
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut socket =
        match tokio::time::timeout_at(deadline, tokio::net::UnixStream::connect(socket)).await {
            Ok(Ok(socket)) => socket,
            Ok(Err(error)) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                return RepositoryVerification::Forbidden;
            }
            _ => return RepositoryVerification::Unreachable,
        };
    let exchange = async {
        let mut bytes = serde_json::to_vec(&request)?;
        bytes.push(b'\n');
        socket.write_all(&bytes).await?;
        let mut frame = Vec::new();
        let mut reader = BufReader::new(socket).take(65_537);
        reader.read_until(b'\n', &mut frame).await?;
        if frame.len() > 65_536 || frame.last() != Some(&b'\n') {
            return Err(std::io::Error::other("invalid project repository frame"));
        }
        let value: VerificationEnvelope = serde_json::from_slice(&frame)?;
        if value.protocol_version != 1 || value.request_id != request_id {
            return Err(std::io::Error::other("repository response mismatch"));
        }
        Ok::<_, std::io::Error>(value)
    };
    let value = match tokio::time::timeout_at(deadline, exchange).await {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
            return if e.kind() == std::io::ErrorKind::PermissionDenied {
                RepositoryVerification::Forbidden
            } else {
                RepositoryVerification::Unavailable
            };
        }
        Err(_) => return RepositoryVerification::Unavailable,
    };
    if !value.ok && value.result.is_none() {
        let error = value.error.unwrap_or(Value::Null);
        return match error["code"].as_str() {
            Some("repository_not_found") => RepositoryVerification::Absent,
            Some("binding_conflict") => {
                RepositoryVerification::Stale(error["details"]["binding_generation"].as_u64())
            }
            Some("forbidden" | "unauthorized") => RepositoryVerification::Forbidden,
            Some("unsupported_protocol" | "unsupported_feature") => {
                RepositoryVerification::Unsupported
            }
            _ => RepositoryVerification::Unavailable,
        };
    }
    if !value.ok || value.error.is_some() {
        return RepositoryVerification::Unavailable;
    }
    let Some(result) = value.result else {
        return RepositoryVerification::Unavailable;
    };
    if result.repository_id != id {
        return RepositoryVerification::Unavailable;
    }
    if result.mode != "central" || result.object_format != "sha1" {
        return RepositoryVerification::Unsupported;
    }
    if !target_allowed(&result.allowed_targets, publication_target) {
        return RepositoryVerification::Forbidden;
    }
    match result.binding_generation {
        g if g == generation && g > 0 => RepositoryVerification::Verified(g),
        g if g > 0 => RepositoryVerification::Stale(Some(g)),
        _ => RepositoryVerification::Unavailable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn publication_target_must_be_an_allowed_target() {
        let allowed = vec!["refs/heads/main".to_string()];
        assert!(target_allowed(&allowed, None));
        assert!(target_allowed(&[], None));
        assert!(target_allowed(&allowed, Some("refs/heads/main")));
        assert!(!target_allowed(&allowed, Some("refs/heads/Main")));
        assert!(!target_allowed(&allowed, Some("refs/heads/release")));
        assert!(!target_allowed(&[], Some("refs/heads/main")));
    }
    #[test]
    fn repository_reply_rejects_duplicate_subject_and_envelope_fields() {
        let payload = r#"{"protocol_version":1,"request_id":"read","ok":true,"result":{"repository_id":"00000000-0000-0000-0000-000000000002","binding_generation":1,"mode":"central","object_format":"sha1"}}"#;
        assert!(serde_json::from_str::<VerificationEnvelope>(payload).is_ok());
        assert!(
            serde_json::from_str::<VerificationEnvelope>(&payload.replace(
                "\"binding_generation\":1",
                "\"binding_generation\":1,\"binding_generation\":2"
            ))
            .is_err()
        );
        assert!(
            serde_json::from_str::<VerificationEnvelope>(
                &payload.replace("\"ok\":true", "\"ok\":false,\"ok\":true")
            )
            .is_err()
        );
    }
}
