//! Process-local `repo.retain_ref` state for each followed scope.
//!
//! aq-git can refuse a retain before it journals the operation, for example
//! with `overloaded` at socket admission. Such a refusal carries no operation
//! state, and aq-git's `operation.show` cannot find the operation afterwards.
//! Without this state each offer minted a new operation, retried it once after
//! 50 ms and gave up, so every poll of every node repeated the same refusal
//! (b47d6b62). The follower now keeps three things here:
//!
//! * a busy **park** per scope: after the bounded retry budget is spent, the
//!   scope refuses at once, without a new Git operation, until its backoff ends
//!   or a retain of the scope succeeds (the readiness change). The next attempt
//!   replays the parked operation ID, as aq-git's `safe_same_operation` advice
//!   allows;
//! * the bounded aq-git error code and operation state of the latest refusal;
//! * a short journal of recent retain operations, so `operation.show` can
//!   answer for an operation ID that appeared in scheduling diagnostics.
//!
//! Nothing here holds adapter messages, details, remote URLs or credentials.
//! The state is per boot, like the server's diagnostic ring.
use super::Scope;
use crate::{DeliveryError, OperationStatus};
use serde::Serialize;
use std::{
    collections::{BTreeMap, VecDeque},
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};
use uuid::Uuid;

/// How long one refresh retries a busy retain before it parks the scope. The
/// offer path holds a task claim and an assembler while it waits.
pub const BUSY_BUDGET: Duration = Duration::from_secs(5);
/// The first delay between busy retries; it doubles up to [`MAX_RETRY_DELAY`].
pub const FIRST_RETRY_DELAY: Duration = Duration::from_millis(50);
pub const MAX_RETRY_DELAY: Duration = Duration::from_secs(1);
/// The first park after a spent busy budget; each further spent budget doubles
/// it up to [`MAX_PARK_MS`].
pub const FIRST_PARK_MS: u64 = 2_000;
pub const MAX_PARK_MS: u64 = 60_000;
/// Bounds of the process-local maps. Past them the oldest entries go first.
const MAX_SCOPES: usize = 1024;
const MAX_OPERATIONS: usize = 1024;

/// The bounded part of an aq-git refusal: its error code (only
/// `[a-z0-9_]{1,64}`) and the operation state the response carried.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GitRefusal {
    pub code: Option<String>,
    /// `pending`, `complete` or `failed`; `None` when the response omitted it.
    pub operation_state: Option<&'static str>,
}

impl GitRefusal {
    /// The refusal an aq-git error response carried, if `error` is one.
    pub fn of(error: &DeliveryError) -> Option<Self> {
        match error {
            DeliveryError::GitReadBusy {
                code,
                operation_state,
                ..
            }
            | DeliveryError::GitReadRefused {
                code,
                operation_state,
                ..
            } => Some(Self {
                code: code.clone().filter(|code| bounded_code(code)),
                operation_state: operation_state.as_ref().map(state_name),
            }),
            _ => None,
        }
    }

    fn busy(&self) -> DeliveryError {
        DeliveryError::GitReadBusy {
            code: self.code.clone(),
            operation_state: match self.operation_state {
                Some("pending") => Some(OperationStatus::Pending),
                Some("complete") => Some(OperationStatus::Complete),
                Some("failed") => Some(OperationStatus::Failed),
                _ => None,
            },
            failure_class: None,
        }
    }
}

pub fn bounded_code(code: &str) -> bool {
    (1..=64).contains(&code.len())
        && code
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

pub fn state_name(state: &OperationStatus) -> &'static str {
    match state {
        OperationStatus::Pending => "pending",
        OperationStatus::Complete => "complete",
        OperationStatus::Failed => "failed",
    }
}

/// A scope that refuses retains until `until_ms` and then replays `operation_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Park {
    pub operation_id: Uuid,
    pub refusal: GitRefusal,
    /// Spent busy budgets in a row, including this one.
    pub failures: u32,
    pub parked_at_ms: u64,
    pub until_ms: u64,
}

impl Park {
    /// The error a parked scope answers with: the refusal Git last returned.
    pub fn error(&self) -> DeliveryError {
        self.refusal.busy()
    }
}

/// What the follower last knew about one retain operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RetainState {
    /// Sent to aq-git, no answer yet.
    Reading,
    /// aq-git refused it as busy; the follower retries the same operation.
    Busy,
    /// The busy budget is spent; the scope is parked and replays this operation later.
    Parked,
    /// aq-git refused it terminally.
    Refused,
    /// Transport, protocol, database or expiry failure (see `failure`).
    Failed,
    /// Retained and recorded.
    Complete,
}

/// One retain operation, as `operation.show` reports it to an authorized reader.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RetainOperation {
    pub operation_id: Uuid,
    pub project_id: Uuid,
    pub repository_id: Uuid,
    pub binding_generation: u64,
    pub reference: String,
    pub state: RetainState,
    /// Requests sent to aq-git under this operation ID.
    pub attempts: u32,
    pub refusal: Option<GitRefusal>,
    /// The bounded source failure code of a `failed` operation.
    pub failure: Option<&'static str>,
    pub parked_until_ms: Option<u64>,
    pub head: Option<String>,
    pub started_at_ms: u64,
    pub updated_at_ms: u64,
}

/// A park belongs to one aq-git service (its socket) and one followed scope.
type Key = (PathBuf, Uuid, Uuid, u64, String);

fn key(socket: &Path, scope: &Scope) -> Key {
    (
        socket.to_owned(),
        scope.project_id,
        scope.repository_id,
        scope.binding_generation,
        scope.reference.clone(),
    )
}

#[derive(Default)]
struct State {
    parks: BTreeMap<Key, Park>,
    park_order: VecDeque<Key>,
    operations: BTreeMap<Uuid, RetainOperation>,
    operation_order: VecDeque<Uuid>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn with<T>(f: impl FnOnce(&mut State) -> T) -> T {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    f(state.get_or_insert_with(State::default))
}

/// The park of `scope` at the aq-git service on `socket` while it still
/// refuses at `now_ms`.
pub fn parked(socket: &Path, scope: &Scope, now_ms: u64) -> Option<Park> {
    with(|s| {
        s.parks
            .get(&key(socket, scope))
            .filter(|park| now_ms < park.until_ms && now_ms >= park.parked_at_ms)
            .cloned()
    })
}

/// The park of `scope`, expired or not: the inspection view.
pub fn park(socket: &Path, scope: &Scope) -> Option<Park> {
    with(|s| s.parks.get(&key(socket, scope)).cloned())
}

/// The operation an expired park replays.
pub(super) fn replay(socket: &Path, scope: &Scope) -> Option<Uuid> {
    with(|s| {
        s.parks
            .get(&key(socket, scope))
            .map(|park| park.operation_id)
    })
}

/// Park `scope` after a spent busy budget and return the park.
pub(super) fn park_busy(
    socket: &Path,
    scope: &Scope,
    operation: Uuid,
    refusal: GitRefusal,
    now_ms: u64,
) -> Park {
    with(|s| {
        let key = key(socket, scope);
        let failures = s
            .parks
            .get(&key)
            .map_or(1, |park| park.failures.saturating_add(1));
        let backoff = FIRST_PARK_MS
            .saturating_mul(1u64 << failures.saturating_sub(1).min(16))
            .min(MAX_PARK_MS);
        let park = Park {
            operation_id: operation,
            refusal: refusal.clone(),
            failures,
            parked_at_ms: now_ms,
            until_ms: now_ms.saturating_add(backoff),
        };
        if s.parks.insert(key.clone(), park.clone()).is_none() {
            s.park_order.push_back(key);
            while s.park_order.len() > MAX_SCOPES {
                if let Some(oldest) = s.park_order.pop_front() {
                    s.parks.remove(&oldest);
                }
            }
        }
        update(s, operation, now_ms, |op| {
            op.state = RetainState::Parked;
            op.refusal = Some(refusal);
            op.parked_until_ms = Some(park.until_ms);
        });
        park
    })
}

/// A retain of `scope` succeeded or was refused for good: no park remains.
pub(super) fn clear(socket: &Path, scope: &Scope) {
    with(|s| {
        let key = key(socket, scope);
        if s.parks.remove(&key).is_some() {
            s.park_order.retain(|k| *k != key);
        }
    });
}

/// `operation` is about to be sent to aq-git for `scope`.
pub(super) fn sending(scope: &Scope, operation: Uuid, now_ms: u64) {
    with(|s| {
        if let Some(op) = s.operations.get_mut(&operation) {
            op.state = RetainState::Reading;
            op.attempts = op.attempts.saturating_add(1);
            op.parked_until_ms = None;
            op.updated_at_ms = now_ms;
            return;
        }
        s.operations.insert(
            operation,
            RetainOperation {
                operation_id: operation,
                project_id: scope.project_id,
                repository_id: scope.repository_id,
                binding_generation: scope.binding_generation,
                reference: scope.reference.clone(),
                state: RetainState::Reading,
                attempts: 1,
                refusal: None,
                failure: None,
                parked_until_ms: None,
                head: None,
                started_at_ms: now_ms,
                updated_at_ms: now_ms,
            },
        );
        s.operation_order.push_back(operation);
        while s.operation_order.len() > MAX_OPERATIONS {
            if let Some(oldest) = s.operation_order.pop_front() {
                s.operations.remove(&oldest);
            }
        }
    });
}

/// aq-git answered `operation` with an error, or the follower gave up on it.
pub(super) fn failed(operation: Uuid, error: &DeliveryError, now_ms: u64) {
    with(|s| {
        update(s, operation, now_ms, |op| {
            let refusal = GitRefusal::of(error);
            op.state = match error {
                DeliveryError::GitReadBusy { .. } => RetainState::Busy,
                DeliveryError::GitReadRefused { .. } => RetainState::Refused,
                _ => RetainState::Failed,
            };
            if refusal.is_none() {
                op.failure = Some(super::source_failure(error).code());
            }
            op.refusal = refusal.or(op.refusal.take());
        })
    });
}

/// `operation` retained `head` for its scope.
pub(super) fn completed(operation: Uuid, head: &str, now_ms: u64) {
    with(|s| {
        update(s, operation, now_ms, |op| {
            op.state = RetainState::Complete;
            op.head = Some(head.to_owned());
            op.parked_until_ms = None;
            op.failure = None;
        })
    });
}

fn update(s: &mut State, operation: Uuid, now_ms: u64, f: impl FnOnce(&mut RetainOperation)) {
    if let Some(op) = s.operations.get_mut(&operation) {
        f(op);
        op.updated_at_ms = op.updated_at_ms.max(now_ms);
    }
}

/// A recent retain operation of this boot, for `operation.show`. The caller
/// scopes it to the reader's projects.
pub fn operation(id: Uuid) -> Option<RetainOperation> {
    with(|s| s.operations.get(&id).cloned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOCKET: &str = "/run/aq-git/test.sock";

    fn scope() -> Scope {
        Scope::new(Uuid::new_v4(), Uuid::new_v4(), 1, "refs/heads/main")
    }

    fn overloaded() -> GitRefusal {
        GitRefusal {
            code: Some("overloaded".into()),
            operation_state: None,
        }
    }

    #[test]
    fn a_park_backs_off_replays_its_operation_and_clears_on_success() {
        let (scope, other, operation) = (scope(), scope(), Uuid::new_v4());
        sending(&scope, operation, 1_000);
        let first = park_busy(SOCKET.as_ref(), &scope, operation, overloaded(), 1_000);
        assert_eq!(first.until_ms, 1_000 + FIRST_PARK_MS);
        assert_eq!(
            parked(SOCKET.as_ref(), &scope, 1_000 + FIRST_PARK_MS - 1),
            Some(first)
        );
        // Another project's scope, or another Git service, is unaffected.
        assert_eq!(parked(SOCKET.as_ref(), &other, 1_001), None);
        assert_eq!(parked(Path::new("/elsewhere.sock"), &scope, 1_001), None);
        // An expired park refuses no longer, and its operation is replayed.
        assert_eq!(parked(SOCKET.as_ref(), &scope, 1_000 + FIRST_PARK_MS), None);
        assert_eq!(replay(SOCKET.as_ref(), &scope), Some(operation));
        // A clock that went back does not extend a refusal either.
        assert_eq!(parked(SOCKET.as_ref(), &scope, 999), None);
        let shown = super::operation(operation).unwrap();
        assert_eq!(shown.state, RetainState::Parked);
        assert_eq!(shown.refusal, Some(overloaded()));
        assert_eq!(shown.parked_until_ms, Some(1_000 + FIRST_PARK_MS));

        let mut until = 0;
        for failures in 2..=10 {
            until = park_busy(SOCKET.as_ref(), &scope, operation, overloaded(), 10_000).until_ms;
            assert_eq!(park(SOCKET.as_ref(), &scope).unwrap().failures, failures);
        }
        assert_eq!(until, 10_000 + MAX_PARK_MS);

        completed(operation, &"a".repeat(40), 11_000);
        clear(SOCKET.as_ref(), &scope);
        assert_eq!(park(SOCKET.as_ref(), &scope), None);
        assert_eq!(replay(SOCKET.as_ref(), &scope), None);
        let shown = super::operation(operation).unwrap();
        assert_eq!(shown.state, RetainState::Complete);
        assert_eq!(shown.updated_at_ms, 11_000);
    }

    #[test]
    fn refusals_keep_only_bounded_codes_and_states() {
        let refusal = GitRefusal::of(&DeliveryError::GitReadBusy {
            code: Some("Private Adapter Text".into()),
            operation_state: Some(OperationStatus::Pending),
            failure_class: None,
        })
        .unwrap();
        assert_eq!(refusal.code, None);
        assert_eq!(refusal.operation_state, Some("pending"));
        assert_eq!(GitRefusal::of(&DeliveryError::Transport), None);
        let operation = Uuid::new_v4();
        sending(&scope(), operation, 5);
        failed(operation, &DeliveryError::Transport, 6);
        let shown = super::operation(operation).unwrap();
        assert_eq!(shown.state, RetainState::Failed);
        assert_eq!(shown.failure, Some("source_git_transport"));
    }
}
