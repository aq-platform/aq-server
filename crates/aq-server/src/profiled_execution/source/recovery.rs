//! A replacement's retained base whose retention handle central aq-git no longer holds (task
//! be0615fc: central aq-git was replaced and lost the predecessor's export). The base is the
//! predecessor's exact verified commit, so AQ retains that commit again under a handle derived
//! from the predecessor's export ([`Request::recovered_base_handle`]) and checks the new handle
//! holds exactly that commit id. A commit central aq-git no longer has is fetched once from the
//! predecessor's task branch on the remote, whose history contains the base it started from.
//! A base that is in neither place is [`SourceFailure::RetainedSourceUnrecoverable`]: the
//! replacement assessment then holds the task as [`aq_machine_control::fresh::SOURCE_HOLD`],
//! which an owner fresh retry releases. A handle that still actively holds another commit is a
//! changed or forged base and stays [`SourceFailure::RetainedObjectMismatch`]; it is never
//! retained again.
use super::super::source_exports::Request;
use super::*;
use aq_delivery::{
    commands::{GitPort as _, GitTarget, SocketGit},
    offer_source::ReadError,
    source_checks::{commit_matches, retention_holds},
    source_transport::RetentionRecord,
};

/// The replacement whose base may be retained again: its predecessor and the handle
/// ([`Request::recovered_base_handle`]) that retains the base if the predecessor's handle lost it.
#[derive(Clone, Copy, Debug)]
pub(super) struct Recovery {
    pub predecessor: Uuid,
    pub handle: Uuid,
}
impl Recovery {
    pub(super) fn of(predecessor: Uuid, export: &Request) -> Self {
        Self {
            predecessor,
            handle: export.recovered_base_handle(),
        }
    }
}

/// What a retention handle shows for the exact commit it should hold.
enum Held {
    Holds(Value),
    /// Released, inactive, empty, or unknown to aq-git.
    Lost,
    /// Still active, holding other commits: a changed or forged base.
    Changed,
}

async fn held(
    state: &AppState,
    repository: Repository,
    handle: Uuid,
    hex: &str,
) -> Result<Held, AppError> {
    let runtime = state
        .source_retention
        .as_ref()
        .ok_or(Failure(SourceFailure::GitServiceUnavailable))?;
    let params = json!({"handle_id": handle, "limit": 1});
    let socket = &runtime.config.git_socket;
    match aq_delivery::offer_source::read(socket, repository, "retention.inspect", params).await {
        Ok(record) if retention_holds(&record, handle, repository, hex) => Ok(Held::Holds(record)),
        Ok(record) if lost(&record, handle, repository) => Ok(Held::Lost),
        Ok(_) => Ok(Held::Changed),
        // aq-git refused: the handle is unknown to it.
        Err(ReadError::Failed) => Ok(Held::Lost),
        Err(ReadError::Unreachable) => Err(Failure(SourceFailure::GitServiceUnavailable)),
        Err(ReadError::Busy) => Err(Failure(SourceFailure::GitReadBusy)),
    }
}

/// A record of `handle` that retains nothing any more. Any other record is not recovered.
fn lost(record: &Value, handle: Uuid, repository: Repository) -> bool {
    let r = RetentionRecord(record);
    let active =
        record["generation"].as_u64().is_some_and(|g| g > 0) && record["state"] == "active";
    let refs = record["refs"]
        .as_array()
        .is_some_and(|refs| !refs.is_empty());
    r.matches_handle(handle, repository.id, repository.generation)
        && !(active && r.unreleased() && refs)
}

/// Whether the predecessor's export handle lost its base. A replacement then exports that base
/// again instead of reusing an export central aq-git no longer has. A read that fails keeps
/// the export: the source recheck refuses it as before.
pub(crate) async fn export_lost(state: &AppState, export: &Request) -> bool {
    let repository = Repository {
        id: export.repository_id,
        generation: export.binding_generation,
    };
    let held = held(state, repository, export.operation_id, &export.base.hex).await;
    matches!(held, Ok(Held::Lost))
}

/// The inspections of a replacement's exact base and the handle that holds it.
pub(super) struct Inspected {
    pub commit: Value,
    pub retention: Value,
    pub handle: Uuid,
    /// The evidence of a base retained again, when the original handle lost it.
    pub recovered: Option<Value>,
}

/// [`Selected::inspect`] for a replacement's retained base held by `handle`.
pub(super) async fn inspect(
    reader: Observer<'_>,
    recovery: Recovery,
    handle: Uuid,
    hex: &str,
) -> Result<Inspected, AppError> {
    reader.waiting_for("retention.inspect");
    match held(reader.state, reader.repository(), handle, hex).await? {
        Held::Holds(retention) => Ok(Inspected {
            commit: commit(reader, hex)
                .await?
                .ok_or(Failure(SourceFailure::CommitMismatch))?,
            retention,
            handle,
            recovered: None,
        }),
        Held::Changed => Err(Failure(SourceFailure::RetainedObjectMismatch)),
        Held::Lost => recover(reader, recovery, handle, hex).await,
    }
}

/// The inspection of commit `hex` in central aq-git; None when aq-git does not have it.
async fn commit(reader: Observer<'_>, hex: &str) -> Result<Option<Value>, AppError> {
    reader.waiting_for("inspect");
    let params = json!({"oid": {"algorithm": "sha1", "hex": hex}});
    match read(reader.state, reader.repository(), "inspect", params).await {
        Ok(inspected) if commit_matches(&inspected, hex) => Ok(Some(inspected)),
        Ok(_) | Err(Failure(SourceFailure::GitOperationFailed)) => Ok(None),
        Err(error) => Err(error),
    }
}

/// The task branch the predecessor pushed its work to: its git grant's, else its task's.
pub(super) async fn task_ref(
    state: &AppState,
    predecessor: Uuid,
) -> Result<Option<String>, AppError> {
    let row: Option<(Uuid, Option<String>)> = sqlx::query_as(
        "SELECT a.task_id,g.task_ref FROM execution_attempts a
         LEFT JOIN delivery_git_grants g USING(attempt_id) WHERE a.attempt_id=$1",
    )
    .bind(predecessor)
    .fetch_optional(&state.store.pool)
    .await
    .map_err(|_| Failure(SourceFailure::SourceDatabase))?;
    Ok(row
        .map(|(task, granted)| granted.unwrap_or_else(|| aq_delivery::commands::task_branch(task))))
}

fn git_failure(failure: &aq_delivery::commands::GitFailure) -> SourceFailure {
    match failure.code.as_str() {
        "protocol" => SourceFailure::GitProtocol,
        "transport" => SourceFailure::GitTransport,
        _ => SourceFailure::GitOperationFailed,
    }
}

async fn recover(
    reader: Observer<'_>,
    recovery: Recovery,
    lost: Uuid,
    hex: &str,
) -> Result<Inspected, AppError> {
    let state = reader.state;
    let repository = reader.repository();
    let unrecoverable = || {
        tracing::warn!(predecessor = %recovery.predecessor, %lost, base = hex,
            "replacement base is in neither central aq-git nor the predecessor's task branch");
        Failure(SourceFailure::RetainedSourceUnrecoverable)
    };
    let runtime = state
        .source_retention
        .as_ref()
        .ok_or(Failure(SourceFailure::GitServiceUnavailable))?;
    let deadline = std::time::Duration::from_millis(runtime.config.git_deadline_ms);
    let git = SocketGit::new(&runtime.config.git_socket).waiting(deadline);
    let target = GitTarget {
        repository_id: repository.id,
        binding_generation: repository.generation,
    };
    let mut fetched = Value::Null;
    let commit = match commit(reader, hex).await? {
        Some(commit) => commit,
        None => {
            let Some(reference) = task_ref(state, recovery.predecessor).await? else {
                return Err(unrecoverable());
            };
            // One fetch per lost handle: a replay answers the same retained head.
            let operation = Uuid::new_v5(&recovery.handle, b"aq.replacement-source/fetch");
            reader.waiting_for("repo.retain_ref");
            match git.retain_ref(operation, &target, &reference).await {
                Ok(head) => {
                    fetched = json!({"ref": reference, "head": head.head,
                        "retention_handle": head.retention_handle});
                }
                Err(failure) if failure.transient || failure.code == "protocol" => {
                    return Err(Failure(git_failure(&failure)));
                }
                // The remote has no such branch (or refuses it): nothing to fetch.
                Err(_) => return Err(unrecoverable()),
            }
            commit(reader, hex).await?.ok_or_else(unrecoverable)?
        }
    };
    reader.waiting_for("retain replacement base");
    if let Err(failure) = git
        .retain_replacement_base(&target, recovery.handle, hex)
        .await
    {
        tracing::warn!(predecessor = %recovery.predecessor, code = %failure.code,
            "replacement base could not be retained again");
        return Err(Failure(git_failure(&failure)));
    }
    reader.waiting_for("retention.inspect");
    let params = json!({"handle_id": recovery.handle, "limit": 1});
    let retention = read(state, repository, "retention.inspect", params).await?;
    if !retention_holds(&retention, recovery.handle, repository, hex) {
        return Err(Failure(SourceFailure::RetainedObjectMismatch));
    }
    tracing::info!(predecessor = %recovery.predecessor, %lost, handle = %recovery.handle,
        base = hex, "replacement base retained again under a new handle");
    let recovered = json!({"predecessor": recovery.predecessor, "lost_handle": lost,
        "retention_handle": recovery.handle, "commit": hex, "fetched": fetched});
    Ok(Inspected {
        commit,
        retention,
        handle: recovery.handle,
        recovered: Some(recovered),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_record_that_retains_nothing_is_lost() {
        let (handle, repository) = (Uuid::new_v4(), Uuid::new_v4());
        let repo = Repository {
            id: repository,
            generation: 1,
        };
        let record = |state: &str, release: Value, refs: Value| {
            json!({"version":1,"id":handle,"repository_id":repository,"binding_generation":1,
                "generation":1,"state":state,"refs":refs,"release_operation":release,
                "release_reason":null})
        };
        let other = json!([{"name":"refs/aq-git/transfers/x","oid":"b".repeat(40)}]);
        // An active handle holding another commit is a changed base, never recovered.
        assert!(!lost(
            &record("active", Value::Null, other.clone()),
            handle,
            repo
        ));
        assert!(lost(
            &record("released", Value::Null, other.clone()),
            handle,
            repo
        ));
        assert!(lost(
            &record("active", json!(Uuid::new_v4()), other.clone()),
            handle,
            repo
        ));
        assert!(lost(
            &record("active", Value::Null, json!([])),
            handle,
            repo
        ));
        // A record of another handle or repository is not this handle's.
        assert!(!lost(
            &record("released", Value::Null, other),
            Uuid::new_v4(),
            repo
        ));
    }
}
