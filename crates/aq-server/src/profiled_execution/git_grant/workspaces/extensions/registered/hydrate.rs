//! Git LFS L9d: before AQ exports or grants a revision, its tracked objects
//! must be in central custody. Local custody under a live handle is checked
//! first, so offline and resumed work never contacts the upstream. Only a
//! completed observation of an allowed ref may supply missing bytes, through
//! `lfs.fetch` in the trusted service; no worker sees an upstream locator or
//! credential.
use super::*;

/// The upstream authority that may supply a revision's missing objects.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Upstream<'a> {
    /// Unpublished or AQ-held work: verified local custody only.
    Local,
    /// An allowed ref of the repository binding. Its latest completed
    /// observation must contain the exact revision.
    Ref(&'a str),
    /// The ref AQ follows for this project's repository binding.
    Followed(Uuid),
}

/// One revision AQ is about to export or grant.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Custody<'a> {
    pub repo: Repository,
    pub head: &'a str,
    /// A live retention handle that holds `head` exactly.
    pub handle: Uuid,
    /// The consumer's own operation identity (export, child pin or grant
    /// scope). Fetch operation IDs derive from it and the exact parameters,
    /// so a retry after a restart continues the same aq-git operation.
    pub operation: Uuid,
    pub upstream: Upstream<'a>,
}

/// aq-git leaves these refusals pending: a replay of the same operation
/// rechecks the current source, credentials and bytes.
const MISSING: [&str; 2] = ["lfs_object_unavailable", "lfs_object_corrupt"];

/// Make every tracked object of `c.head` available in central custody.
/// Ordinary repositories, legacy peers and the `no_attributes_v1` profile
/// return without any LFS transfer. A failure leaves nothing to export or
/// grant and names the exact aq-git cause.
pub(crate) async fn prepare(state: &AppState, c: Custody<'_>) -> Result<(), AppError> {
    if !available(state).await {
        return Ok(());
    }
    prepare_checkpoint(state, c).await
}

/// A managed checkpoint must confirm its repository's LFS profile before
/// custody advances, including when the capability service is unavailable.
pub(crate) async fn prepare_checkpoint(state: &AppState, c: Custody<'_>) -> Result<(), AppError> {
    let show = request(Some(c.repo), "repo.show", json!({}));
    let info = outcome(state, show, Duration::from_secs(6))
        .await?
        .map_err(|code| refusal(&c, &code, None))?;
    if info["repository_id"] != json!(c.repo.id) || info["binding_generation"] != c.repo.generation
    {
        return Err(refusal(&c, "binding_generation_mismatch", None));
    }
    match info["feature_profile"].as_str() {
        Some("no_attributes_v1") => return Ok(()),
        Some("lfs_v1") => {}
        _ => return Err(refusal(&c, "feature_profile_unverified", None)),
    }
    let (inventory, objects) = super::inventory(state, c.repo, c.head).await?;
    if objects.is_empty() {
        return Ok(());
    }
    let local = json!({"kind":"retention","retention_handle":c.handle});
    let missing = match fetch(state, &c, &inventory, &objects, local).await? {
        Ok(()) => return Ok(()),
        Err(code) if MISSING.contains(&code.as_str()) => code,
        Err(code) => return Err(refusal(&c, &code, None)),
    };
    let reference = match c.upstream {
        Upstream::Local => None,
        Upstream::Ref(reference) => Some(reference.to_owned()),
        Upstream::Followed(project) => followed(state, project, c.repo).await?,
    };
    let Some(reference) = reference else {
        return Err(refusal(&c, &missing, None));
    };
    let observation = match observed(state, c.repo, &reference).await? {
        Ok(observation) => observation,
        Err(code) => return Err(refusal(&c, &code, Some(&reference))),
    };
    let source = json!({"kind":"observation","observation_id":observation,"ref":reference});
    fetch(state, &c, &inventory, &objects, source)
        .await?
        .map_err(|code| refusal(&c, &code, Some(&reference)))
}

/// A local-custody `lfs.fetch` with a caller-chosen inventory digest.
#[cfg(feature = "test-support")]
pub(crate) async fn fetch_with_inventory(
    state: &AppState,
    repository: (Uuid, u64),
    head: &str,
    handle: Uuid,
    inventory: &str,
) -> Result<(), String> {
    let c = Custody {
        repo: Repository {
            id: repository.0,
            generation: repository.1,
        },
        head,
        handle,
        operation: handle,
        upstream: Upstream::Local,
    };
    let (_, objects) = super::inventory(state, c.repo, head)
        .await
        .map_err(|error| format!("{error:?}"))?;
    let local = json!({"kind":"retention","retention_handle":handle});
    match fetch(state, &c, inventory, &objects, local).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(code)) => Err(code),
        Err(error) => Err(format!("{error:?}")),
    }
}

/// `lfs.fetch` of the exact inventory under one typed source. The operation
/// ID is a function of the consumer's operation and every parameter: a
/// replay never conflicts and a changed observation is a new operation.
pub(super) async fn fetch(
    state: &AppState,
    c: &Custody<'_>,
    inventory: &str,
    objects: &BTreeMap<String, u64>,
    source: Value,
) -> Result<Result<(), String>, AppError> {
    let params = json!({"commit":oid(c.head),"inventory_sha256":inventory,"source":source});
    let operation = fetch_operation(c, &params)?;
    let rt = state.source_retention.as_ref().ok_or_else(unavailable)?;
    let deadline = rt.config.git_deadline_ms;
    let mut call = mutation(c.repo, "lfs.fetch", operation, params);
    call["deadline_ms"] = json!(deadline);
    let within = Duration::from_millis(deadline.saturating_add(5_000));
    let receipt = match outcome(state, call, within).await? {
        Ok(receipt) => receipt,
        Err(code) => return Ok(Err(code)),
    };
    let bytes = objects
        .values()
        .try_fold(0_u64, |sum, size| sum.checked_add(*size));
    if !bound(&receipt, c.repo, c.head)
        || receipt["inventory_sha256"] != inventory
        || receipt["verified_objects"] != objects.len()
        || bytes.is_none_or(|bytes| receipt["verified_bytes"] != bytes)
    {
        return Err(stale());
    }
    Ok(Ok(()))
}

/// The `lfs.fetch` operation ID: UUIDv5 of the consumer's operation and the
/// exact repository, generation and parameters.
fn fetch_operation(c: &Custody<'_>, params: &Value) -> Result<Uuid, AppError> {
    let identity = json!({"operation":"lfs.fetch","repository_id":c.repo.id,
        "binding_generation":c.repo.generation,"params":params});
    let bytes = serde_json::to_vec(&identity).map_err(|_| stale())?;
    Ok(Uuid::new_v5(&c.operation, &bytes))
}

/// The latest completed observation of `reference` in the current binding
/// generation, including one a coalesced sync completed for another caller.
async fn observed(
    state: &AppState,
    repo: Repository,
    reference: &str,
) -> Result<Result<Uuid, String>, AppError> {
    let call = request(Some(repo), "repo.observation", json!({"refs":[reference]}));
    let observation = match outcome(state, call, Duration::from_secs(6)).await? {
        Ok(observation) => observation,
        Err(code) => return Ok(Err(code)),
    };
    let head = observation["refs"][reference].as_str();
    let id = observation["observation_id"]
        .as_str()
        .and_then(|id| Uuid::parse_str(id).ok());
    match (head, id) {
        (Some(head), Some(id))
            if hex40(head) && observation["binding_generation"] == repo.generation =>
        {
            Ok(Ok(id))
        }
        _ => Err(stale()),
    }
}

/// The ref AQ follows for `project` in this repository binding: its latest
/// retained main, else its configured named source.
async fn followed(
    state: &AppState,
    project: Uuid,
    repo: Repository,
) -> Result<Option<String>, AppError> {
    let synced: Option<String> = sqlx::query_scalar(
        "SELECT reference FROM profiled_main_syncs
         WHERE project_id=$1 AND repository_id=$2 AND binding_generation=$3
         ORDER BY synced_at_ms DESC,recorded_at_ms DESC LIMIT 1",
    )
    .bind(project)
    .bind(repo.id)
    .bind(repo.generation as i64)
    .fetch_optional(&state.store.pool)
    .await
    .map_err(crate::error::db)?;
    if synced.is_some() {
        return Ok(synced);
    }
    let policy =
        crate::profiled_execution::config::effective::record(state, &state.store.pool, project)
            .await;
    Ok(match policy {
        Ok(policy) if policy.enabled => match policy.source {
            aq_admission::SourceSelection::NamedRef { reference } => {
                Some(reference.as_str().to_owned())
            }
            aq_admission::SourceSelection::Immutable { .. } => None,
        },
        _ => None,
    })
}

/// One trusted request whose refusal keeps aq-git's exact error code.
async fn outcome(
    state: &AppState,
    request: Value,
    within: Duration,
) -> Result<Result<Value, String>, AppError> {
    let call = async {
        let mut socket = tokio::net::UnixStream::connect(command_socket(state)?)
            .await
            .map_err(|_| unavailable())?;
        let mut bytes = serde_json::to_vec(&request).map_err(|_| stale())?;
        bytes.push(b'\n');
        socket.write_all(&bytes).await.map_err(|_| unavailable())?;
        socket.shutdown().await.map_err(|_| unavailable())?;
        let mut frame = Vec::new();
        BufReader::new(socket)
            .take(65537)
            .read_until(b'\n', &mut frame)
            .await
            .map_err(|_| unavailable())?;
        if frame.len() > 65536 || frame.last() != Some(&b'\n') {
            return Err(unavailable());
        }
        let response: Value = serde_json::from_slice(&frame).map_err(|_| stale())?;
        let correlated = response["protocol_version"] == 1
            && response["request_id"] == request["request_id"]
            && request
                .get("operation_id")
                .is_none_or(|id| response.get("operation_id").is_none_or(|got| got == id));
        if !correlated {
            return Err(unavailable());
        }
        if aq_delivery::source_transport::successful_reply(&response, &request["request_id"]) {
            return Ok(Ok(response["result"].clone()));
        }
        let code = response["error"]["code"]
            .as_str()
            .filter(|code| {
                (1..=64).contains(&code.len())
                    && code
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
            })
            .ok_or_else(unavailable)?;
        tracing::info!(git_method = %request["operation"], git_operation = ?request.get("operation_id"),
            git_code = code, git_operation_state = response["operation_state"].as_str(),
            "Git LFS custody request refused");
        Ok(Err(code.to_owned()))
    };
    tokio::time::timeout(within, call)
        .await
        .map_err(|_| unavailable())?
}

/// The recorded, actionable refusal for one exact aq-git cause.
fn refusal(c: &Custody<'_>, code: &str, reference: Option<&str>) -> AppError {
    let (what, next) = match code {
        "lfs_object_unavailable" if reference.is_none() => (
            "tracked objects are missing from central custody and no authorized upstream observation covers this revision",
            "restore the objects in central custody, or select a source on an allowed upstream ref",
        ),
        "lfs_object_unavailable" => (
            "the authorized upstream does not provide every tracked object",
            "upload the missing objects to the upstream Git LFS service",
        ),
        "lfs_object_corrupt" => (
            "Git LFS bytes failed size or SHA-256 verification",
            "repair the object in the upstream Git LFS service or central custody",
        ),
        "lfs_credentials_unavailable" | "lfs_grant_revoked" => (
            "the repository's upstream credential is unavailable, expired or revoked",
            "renew the repository credential in the trusted Git service",
        ),
        "lfs_remote_denied" => (
            "the upstream Git LFS service denied access",
            "grant the repository credential read access to Git LFS",
        ),
        "lfs_scope_denied" => (
            "the observed allowed ref does not contain this exact revision",
            "select a revision reachable from an allowed ref and sync it",
        ),
        "invalid_request" => (
            "the ref is not an allowed ref of this repository binding",
            "follow an allowed ref of the repository binding",
        ),
        "observation_unavailable" => (
            "the allowed ref has no completed observation",
            "sync the allowed ref in the trusted Git service",
        ),
        "lfs_inventory_mismatch" => (
            "the Git LFS inventory of this revision changed",
            "recheck the source so AQ reads the current inventory",
        ),
        "binding_generation_mismatch" | "binding_conflict" => (
            "the repository binding generation changed",
            "recheck the project source binding",
        ),
        "unsupported_feature" => (
            "the trusted Git service cannot fetch Git LFS objects for this binding",
            "bind the repository to an HTTPS remote with the Git LFS client installed",
        ),
        _ => (
            "the trusted Git service could not prepare the tracked objects",
            "check the aq-git operation journal and retry",
        ),
    };
    let via = reference.map_or_else(String::new, |r| format!(" via {r}"));
    AppError::WorkspaceSource(format!(
        "Repository {} generation {} revision {}: Git LFS objects unavailable{via} ({code}): {what}. Next: {next}. AQ rechecks this source on the next poll; other work is unaffected.",
        c.repo.id, c.repo.generation, c.head
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn custody(operation: u128, generation: u64) -> Custody<'static> {
        Custody {
            repo: Repository {
                id: Uuid::from_u128(2),
                generation,
            },
            head: "7d3cd36924127c86d4c25e1d05314e449c4278d3",
            handle: Uuid::from_u128(3),
            operation: Uuid::from_u128(operation),
            upstream: Upstream::Ref("refs/heads/main"),
        }
    }

    fn params(source: Value) -> Value {
        json!({"commit":oid("7d3cd36924127c86d4c25e1d05314e449c4278d3"),
            "inventory_sha256":"a".repeat(64),"source":source})
    }

    #[test]
    fn fetch_operations_replay_exactly_and_change_with_any_parameter() {
        let observed = |id: u128| {
            params(
                json!({"kind":"observation","observation_id":Uuid::from_u128(id),
                "ref":"refs/heads/main"}),
            )
        };
        let first = fetch_operation(&custody(1, 1), &observed(9)).unwrap();
        // A restart recomputes the same operation: aq-git resumes it.
        assert_eq!(
            first,
            fetch_operation(&custody(1, 1), &observed(9)).unwrap()
        );
        let local = params(json!({"kind":"retention","retention_handle":Uuid::from_u128(3)}));
        for other in [
            fetch_operation(&custody(4, 1), &observed(9)).unwrap(),
            fetch_operation(&custody(1, 2), &observed(9)).unwrap(),
            fetch_operation(&custody(1, 1), &observed(10)).unwrap(),
            fetch_operation(&custody(1, 1), &local).unwrap(),
        ] {
            assert_ne!(first, other);
        }
    }

    #[test]
    fn refusals_name_the_scope_ref_and_exact_cause() {
        let c = custody(1, 1);
        for (code, reference, text) in [
            (
                "lfs_object_unavailable",
                None,
                "no authorized upstream observation",
            ),
            (
                "lfs_object_unavailable",
                Some("refs/heads/main"),
                "does not provide",
            ),
            ("lfs_object_corrupt", Some("refs/heads/main"), "SHA-256"),
            (
                "lfs_credentials_unavailable",
                Some("refs/heads/main"),
                "credential",
            ),
            ("lfs_grant_revoked", Some("refs/heads/main"), "revoked"),
            (
                "lfs_remote_denied",
                Some("refs/heads/main"),
                "denied access",
            ),
            (
                "lfs_scope_denied",
                Some("refs/heads/main"),
                "does not contain",
            ),
            (
                "invalid_request",
                Some("refs/heads/other"),
                "not an allowed ref",
            ),
            (
                "observation_unavailable",
                Some("refs/heads/main"),
                "no completed observation",
            ),
            ("lfs_inventory_mismatch", None, "inventory"),
            ("binding_conflict", None, "generation changed"),
            (
                "deadline_exceeded",
                Some("refs/heads/main"),
                "could not prepare",
            ),
        ] {
            let AppError::WorkspaceSource(detail) = refusal(&c, code, reference) else {
                panic!("{code} is not a recorded source refusal");
            };
            assert!(detail.contains(&format!("({code})")), "{detail}");
            assert!(detail.contains(text), "{detail}");
            assert!(detail.contains("00000000-0000-0000-0000-000000000002 generation 1"));
            assert!(detail.contains(c.head));
            assert!(detail.contains("Next: "), "{detail}");
            if let Some(reference) = reference {
                assert!(detail.contains(&format!("via {reference}")), "{detail}");
            }
        }
    }
}
