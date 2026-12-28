//! Git LFS L9b: aq-git's authenticated source exchange on its Git HTTP socket
//! (`git.lfs.source_exchange: "verified_range_v1"`).
//!
//! The server stages a worker's checkpoint bundle, asks aq-git to import it
//! as a candidate (`POST /<repository>/aq-lfs/candidate`), streams the
//! objects it lists as missing (`PUT /<repository>/aq-lfs/objects/<sha256>`)
//! and records the accepted import. Every one of those requests, and the push
//! of the accepted head, carries the same scope: the import operation as
//! `AQ-Operation`, the attempt, the binding generation, the range base as
//! `AQ-Base`, the task ref and the try ref. aq-git's receive hook admits a
//! scoped push of exactly the accepted commit and refuses any other LFS push.
use super::*;

/// The identity one candidate exchange keeps from staging to push. The
/// server derives every field from its own attempt state and records it with
/// the staged import (`lfs_checkpoint_imports`); nothing comes from the node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scope {
    pub attempt: Uuid,
    /// The import operation: `AQ-Operation` of every exchange and the push.
    pub operation: Uuid,
    pub binding_generation: u64,
    /// The range base, sent as `AQ-Base`.
    pub base: String,
    pub task_ref: String,
    pub try_ref: Option<String>,
}

/// The ref update a push makes, as the grant proxy read it.
pub(crate) struct PushKey<'a> {
    pub attempt: Uuid,
    pub repository: Uuid,
    pub task_ref: &'a str,
    pub try_ref: Option<&'a str>,
    pub head: &'a str,
}

/// The scope of an accepted candidate exchange of the pushing attempt whose
/// exact source is the pushed head, under the same task and try refs. Without
/// one the push keeps its ordinary per-request grant.
pub(crate) async fn accepted(pool: &PgPool, key: &PushKey<'_>) -> Result<Option<Scope>, Refusal> {
    let row: Option<(Uuid, i64, String, String, Option<String>)> = sqlx::query_as(
        "SELECT import_operation_id,binding_generation,base,task_ref,try_ref
         FROM lfs_checkpoint_imports
         WHERE attempt_id=$1 AND repository_id=$2 AND task_ref=$3
           AND try_ref IS NOT DISTINCT FROM $4 AND head=$5 AND state='accepted'
         ORDER BY accepted_at_ms,import_operation_id LIMIT 1",
    )
    .bind(key.attempt)
    .bind(key.repository)
    .bind(key.task_ref)
    .bind(key.try_ref)
    .bind(key.head)
    .fetch_optional(pool)
    .await
    .map_err(|_| Refusal::Unavailable)?;
    Ok(
        row.map(|(operation, generation, base, task_ref, try_ref)| Scope {
            attempt: key.attempt,
            operation,
            binding_generation: generation as u64,
            base,
            task_ref,
            try_ref,
        }),
    )
}

/// One source exchange request to aq-git's Git HTTP socket at
/// `/<repository>/aq-lfs/<route>` under `scope`, with the standard grant
/// headers, the scope headers and `headers`. Returns aq-git's response; the
/// caller checks its status, identity and body.
pub async fn send<B>(
    socket: &Path,
    (repository, route): (Uuid, &str),
    method: Method,
    (scope, max_push_bytes): (&Scope, u64),
    headers: &[(&'static str, String)],
    body: B,
    deadline: Instant,
) -> Result<Response<Incoming>, Refusal>
where
    B: Body<Data = Bytes> + Send + 'static,
    B::Error: Into<BoxError>,
{
    let mut out = Request::builder()
        .method(method)
        .uri(format!("/{repository}/aq-lfs/{route}"))
        .header(header::HOST, "aq-git")
        .header("aq-repository", repository.to_string())
        .header("aq-base", &scope.base)
        .header("aq-task-ref", &scope.task_ref)
        .header("aq-max-push-bytes", max_push_bytes.to_string())
        .header("aq-operation", scope.operation.to_string())
        .header("aq-attempt", scope.attempt.to_string())
        .header(
            "aq-binding-generation",
            scope.binding_generation.to_string(),
        );
    if let Some(try_ref) = &scope.try_ref {
        out = out.header("aq-try-ref", try_ref);
    }
    for (name, value) in headers {
        out = out.header(*name, value);
    }
    let request = out
        .body(body)
        .map_err(|_| Refusal::BadRequest("invalid source exchange request"))?;
    exchange(socket, request, deadline).await
}
