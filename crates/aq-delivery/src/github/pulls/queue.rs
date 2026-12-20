//! A merge into a base branch that requires GitHub's merge queue: enqueue the
//! pull request at the expected head (GraphQL `enqueuePullRequest`), then
//! report its place until GitHub merges it or takes it out. The caller keeps
//! GitHub's time for its own enqueue and the invalid removal anchoring any
//! recovery. The live entry and timeline show how that admission progressed.
use super::merge::MergeTarget;
use super::*;
use crate::policy::{QueueRemoval, RemovalProvenance};
use chrono::{DateTime, Utc};

const LOOK: &str = "query($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,name:$name){pullRequest(number:$number){id state isDraft headRefOid baseRefName baseRefOid baseRef{name prefix repository{nameWithOwner} target{oid}} isMergeQueueEnabled mergeQueueEntry{state position headCommit{oid}} timelineItems(last:3,itemTypes:[ADDED_TO_MERGE_QUEUE_EVENT,REMOVED_FROM_MERGE_QUEUE_EVENT]){nodes{__typename ... on AddedToMergeQueueEvent{id createdAt} ... on RemovedFromMergeQueueEvent{id reason createdAt actor{login ... on Bot{databaseId} ... on User{databaseId}} beforeCommit{oid}}}}}}}";
const ENQUEUE: &str = "mutation($id:ID!,$head:GitObjectID!){enqueuePullRequest(input:{pullRequestId:$id,expectedHeadOid:$head}){mergeQueueEntry{state position enqueuedAt headCommit{oid}}}}";
const ENTRY: &str = "query($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,name:$name){pullRequest(number:$number){id merged mergeQueueEntry{state}}}}";
const DEQUEUE: &str =
    "mutation($id:ID!){dequeuePullRequest(input:{id:$id}){mergeQueueEntry{state}}}";

#[derive(Deserialize)]
struct EntryLook {
    repository: Option<EntryRepository>,
}
#[derive(Deserialize)]
struct EntryRepository {
    #[serde(rename = "pullRequest")]
    pull_request: Option<EntryPull>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EntryPull {
    id: String,
    merged: bool,
    merge_queue_entry: Option<Value>,
}

/// `dequeuePullRequest` for pull request `number` when it has a queue entry:
/// `true` when an entry was removed, `false` when it had none.
pub(super) async fn dequeue(
    s: &Session<'_>,
    repo: &GitHubRepository,
    number: u64,
) -> GitHubResult<bool> {
    let variables = json!({"owner": repo.owner, "name": repo.name, "number": number});
    let look: EntryLook = s.graphql(ENTRY, variables).await?;
    let pull = look
        .repository
        .and_then(|r| r.pull_request)
        .ok_or(GitHubApiError::NotFound)?;
    if pull.merged {
        return Err(GitHubApiError::Invalid {
            message: "the pull request is already merged".into(),
        });
    }
    if pull.merge_queue_entry.is_none() {
        return Ok(false);
    }
    s.graphql::<Value>(DEQUEUE, json!({"id": pull.id})).await?;
    Ok(true)
}

#[derive(Deserialize)]
struct Look {
    repository: Option<Repository>,
}
#[derive(Deserialize)]
struct Repository {
    #[serde(rename = "pullRequest")]
    pull_request: Option<QueuedPull>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct QueuedPull {
    id: String,
    is_merge_queue_enabled: bool,
    is_draft: bool,
    head_ref_oid: Option<String>,
    merge_queue_entry: Option<QueueEntrySnapshot>,
    timeline_items: Timeline,
    state: Option<String>,
    base_ref_name: Option<String>,
    base_ref_oid: Option<String>,
    base_ref: Option<BaseRef>,
}
#[derive(Deserialize)]
struct BaseRef {
    name: String,
    prefix: String,
    repository: BaseRepository,
    target: Option<Commit>,
}
#[derive(Deserialize)]
struct BaseRepository {
    #[serde(rename = "nameWithOwner")]
    name_with_owner: String,
}
#[derive(Deserialize)]
struct Timeline {
    nodes: Vec<QueueEvent>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueueEvent {
    id: Option<String>,
    #[serde(rename = "__typename")]
    kind: String,
    #[serde(default)]
    reason: Option<String>,
    actor: Option<Actor>,
    created_at: DateTime<Utc>,
    /// On a removal for failed checks, the merge group commit the queue tested.
    #[serde(default)]
    before_commit: Option<Commit>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Actor {
    login: String,
    #[serde(default)]
    database_id: Option<u64>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Enqueued {
    enqueue_pull_request: Option<EnqueuedEntry>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EnqueuedEntry {
    merge_queue_entry: Option<QueueEntrySnapshot>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueueEntrySnapshot {
    enqueued_at: Option<DateTime<Utc>>,
    head_commit: Option<Commit>,
    position: Option<i64>,
}
impl QueueEntrySnapshot {
    /// The merge group commit the queue is testing for this entry: its head
    /// commit once that is no longer the pull request head itself.
    fn group(&self, head: &str) -> Option<&str> {
        let commit = self.head_commit.as_ref()?.oid.as_str();
        (commit != head).then_some(commit)
    }

    fn at_head(&self, head: &str) -> Option<QueueEntry> {
        self.head_commit
            .as_ref()
            .filter(|commit| commit.oid == head)?;
        Some(self.entry())
    }

    fn entry(&self) -> QueueEntry {
        QueueEntry {
            position: self.position.filter(|p| *p > 0).map(|p| p as u64),
        }
    }
}
#[derive(Deserialize)]
struct Commit {
    oid: String,
}
/// The pull request's last queue event, when it happened at or after the
/// operation's bound.
enum Since<'a> {
    Nothing,
    Added,
    Removed(&'a QueueEvent),
}
impl QueuedPull {
    // baseRefOid describes the PR and can lag a newer commit on the branch.
    // Resolve the live tip from the same repository and exact branch instead.
    async fn migration_order(
        &self,
        s: &Session<'_>,
        repo: &GitHubRepository,
        head: &str,
    ) -> GitHubResult<Option<MergeOutcome>> {
        let unavailable = || GitHubApiError::Protocol("unconfirmed target branch tip".into());
        let branch = self.base_ref.as_ref().ok_or_else(unavailable)?;
        if branch.prefix != "refs/heads/"
            || branch.name.is_empty()
            || self.base_ref_name.as_deref() != Some(branch.name.as_str())
            || !branch
                .repository
                .name_with_owner
                .eq_ignore_ascii_case(&format!("{}/{}", repo.owner, repo.name))
        {
            return Err(unavailable());
        }
        let tip = &branch.target.as_ref().ok_or_else(unavailable)?.oid;
        if commit_sha(tip).is_err() || tip.bytes().all(|b| b == b'0') {
            return Err(unavailable());
        }
        let queue = self.is_merge_queue_enabled.then_some(branch.name.as_str());
        // The PR exists. A missing catalog is already handled by checking
        // the commit's root. A remaining 404 leaves migration order unknown.
        match s.migration_order(head, tip, queue, repo).await {
            Err(GitHubApiError::NotFound) => Err(GitHubApiError::Protocol(
                "GitHub could not confirm migration inputs at these revisions".into(),
            )),
            result => result,
        }
    }

    // Match the independent REST observation to the live GraphQL PR. As
    // with confirm_enqueue, headCommit can be null or the group commit.
    pub(super) fn membership(&self, head: &str, base: &str) -> Option<QueueEntry> {
        if self.is_draft || !self.is_merge_queue_enabled || !self.at(head, base) {
            return None;
        }
        self.merge_queue_entry
            .as_ref()
            .map(QueueEntrySnapshot::entry)
    }

    fn validate_enqueue(&self, head: &str) -> GitHubResult<()> {
        if self.is_draft {
            return Err(GitHubApiError::PullRequestDraft);
        }
        if self.head_ref_oid.as_deref() != Some(head) {
            return Err(GitHubApiError::Invalid {
                message: "the pull request head changed".into(),
            });
        }
        if self.state.as_deref() != Some("OPEN") || !self.is_merge_queue_enabled {
            return Err(GitHubApiError::Invalid {
                message: "the pull request must be open and target a branch with a merge queue"
                    .into(),
            });
        }
        Ok(())
    }

    /// The last queue event that belongs to this operation. Once the
    /// operation has enqueued, the bound is GitHub's own enqueue time for it
    /// (`enqueued_at_ms`), compared with GitHub's event times: neither a
    /// restart nor host clock skew moves it. Before that, the bound is the
    /// host's acceptance time (`since_ms`); a removal within the skew after
    /// acceptance then reads as older and is enqueued again. GitHub reports
    /// whole seconds, and the enqueue's own event may carry the second
    /// before the entry's time, so the recorded bound allows one second.
    fn since(&self, queue: &QueueWait<'_>) -> Since<'_> {
        let bound = queue
            .enqueued_at_ms
            .map_or(queue.since_ms, |at| at.saturating_sub(1000));
        match self.timeline_items.nodes.last() {
            Some(event) if event.created_at.timestamp_millis() >= bound => {
                match event.kind.as_str() {
                    "RemovedFromMergeQueueEvent" => Since::Removed(event),
                    _ => Since::Added,
                }
            }
            _ => Since::Nothing,
        }
    }

    fn at(&self, head: &str, base: &str) -> bool {
        self.state.as_deref() == Some("OPEN")
            && self.head_ref_oid.as_deref() == Some(head)
            && self.base_ref_name.as_deref() == Some(base)
    }

    pub(super) fn can_refresh(&self, pr: &PullRequest, removal: &InvalidQueueRemoval) -> bool {
        self.is_merge_queue_enabled
            && self.at(&pr.head_sha, &pr.base_branch)
            && self.base_ref_oid.as_deref() == Some(&pr.base_sha)
            && self.merge_queue_entry.is_none()
            && self
                .timeline_items
                .nodes
                .last()
                .is_some_and(|event| event.is(removal))
    }

    // An invalid removal counts as a repeated failure only after a distinct
    // admission. The removal ID and GitHub's timeline order also cover
    // events that share a timestamp and older snapshots that arrive late.
    fn after(&self, anchor: &InvalidQueueRemoval, last: &QueueEvent) -> bool {
        let nodes = &self.timeline_items.nodes;
        let earlier = &nodes[..nodes.len() - 1];
        if last.created_at.timestamp_millis() < anchor.created_at_ms {
            return false;
        }
        if last.reason.as_deref() != Some("invalid_merge_commit") {
            // Preserve a reported failure or manual removal even if GitHub
            // leaves the same-second anchor out of this timeline page.
            return true;
        }
        let anchor_index = earlier.iter().position(|event| event.is(anchor));
        earlier.iter().enumerate().rev().any(|(index, event)| {
            event.kind == "AddedToMergeQueueEvent"
                && event.created_at <= last.created_at
                && anchor_index.map_or_else(
                    || event.created_at.timestamp_millis() > anchor.created_at_ms,
                    |anchor| index > anchor,
                )
        })
    }
}

impl QueueEvent {
    fn is(&self, removal: &InvalidQueueRemoval) -> bool {
        self.reason.as_deref() == Some("invalid_merge_commit")
            && self.id.as_deref() == Some(&removal.id)
    }
}

/// What the evidence shows about a manual removal. Only AQ's own App (by
/// user ID, never by login) taking out the entry this operation recorded it
/// enqueued, at or before the removal, is AQ's; anything else stays unknown.
fn manual_removal(queue: &QueueWait, actor: Option<&Actor>, at_ms: i64) -> QueueRemoval {
    let actor_id = actor.and_then(|a| a.database_id);
    let provenance = match (queue.enqueued_at_ms, queue.aq_actor_id, actor_id) {
        (Some(enqueued_at_ms), Some(aq), Some(id)) if aq == id && enqueued_at_ms <= at_ms => {
            RemovalProvenance::AqOperation { enqueued_at_ms }
        }
        _ => RemovalProvenance::Unknown,
    };
    QueueRemoval {
        actor: actor.map(|a| a.login.clone()),
        actor_id,
        removed_at_ms: at_ms,
        provenance,
    }
}

// Preserve quota holds and head races; permission refusals from either the
// lookup or mutation have the same operator-facing code.
fn enqueue_error(error: GitHubApiError) -> GitHubApiError {
    match error {
        GitHubApiError::Status { status: 403, .. } => GitHubApiError::AppPermissionMissing,
        other => other,
    }
}

impl Session<'_> {
    pub(super) async fn enqueue(
        &self,
        repo: &GitHubRepository,
        pr: u64,
        head: &str,
    ) -> GitHubResult<bool> {
        let pull = self.queue_look(repo, pr).await.map_err(enqueue_error)?;
        pull.validate_enqueue(head)?;
        if pull.merge_queue_entry.is_some() {
            self.confirm_enqueue(&pull, pr, head)
                .await
                .map_err(enqueue_error)?;
            return Ok(false);
        }
        // Replays above only observe an existing entry. Apply the same live
        // catalog check as delivery immediately before a new operator enqueue.
        if let Some(outcome) = pull
            .migration_order(self, repo, head)
            .await
            .map_err(enqueue_error)?
        {
            let message = match outcome {
                MergeOutcome::MigrationOrderConflict { message } => message,
                MergeOutcome::EnqueueDeferred => {
                    "Wait for the earlier migration in the merge queue, then retry.".into()
                }
                _ => "Could not confirm migration order for this head.".into(),
            };
            return Err(GitHubApiError::Invalid { message });
        }
        let answer = self
            .enqueue_at_head(&pull.id, head)
            .await
            .map_err(enqueue_error)?;
        if answer
            .enqueue_pull_request
            .and_then(|entry| entry.merge_queue_entry)
            .and_then(|entry| entry.at_head(head))
            .is_none()
        {
            // headCommit can be absent while GitHub builds the merge group,
            // or identify that group rather than the PR's source commit.
            let fresh = self.queue_look(repo, pr).await.map_err(enqueue_error)?;
            if fresh.id != pull.id {
                return Err(GitHubApiError::Protocol(
                    "GitHub returned a different pull request during enqueue readback".into(),
                ));
            }
            self.confirm_enqueue(&fresh, pr, head)
                .await
                .map_err(enqueue_error)?;
        }
        Ok(true)
    }

    /// Explicit operator enqueue only. The entry is associated with this PR
    /// by the fresh GraphQL lookup; REST independently proves its source head.
    /// An existing but unproven entry must never cause a second mutation.
    async fn confirm_enqueue(&self, queued: &QueuedPull, pr: u64, head: &str) -> GitHubResult<()> {
        queued.validate_enqueue(head)?;
        if queued.merge_queue_entry.is_none() {
            return Err(GitHubApiError::Protocol(
                "GitHub did not confirm a merge queue entry for the pull request".into(),
            ));
        }
        if queued
            .merge_queue_entry
            .as_ref()
            .and_then(|entry| entry.at_head(head))
            .is_some()
        {
            return Ok(());
        }
        let pull = self.pull(pr).await?;
        if pull.draft == Some(true) {
            return Err(GitHubApiError::PullRequestDraft);
        }
        if pull.head.sha != head {
            return Err(GitHubApiError::Invalid {
                message: "the pull request head changed".into(),
            });
        }
        if pull.state()? != PullRequestState::Open {
            return Err(GitHubApiError::Invalid {
                message: "the pull request must be open".into(),
            });
        }
        if pull.draft.is_none() {
            return Err(GitHubApiError::Protocol(
                "GitHub did not independently confirm a non-draft pull request".into(),
            ));
        }
        Ok(())
    }

    async fn enqueue_at_head(&self, id: &str, head: &str) -> GitHubResult<Enqueued> {
        self.graphql(ENQUEUE, json!({"id": id, "head": head})).await
    }

    pub(super) async fn queue_look(
        &self,
        repo: &GitHubRepository,
        pr: u64,
    ) -> GitHubResult<QueuedPull> {
        let variables = json!({"owner": repo.owner, "name": repo.name, "number": pr});
        let look: Look = self.graphql(LOOK, variables).await?;
        look.repository
            .and_then(|r| r.pull_request)
            .ok_or(GitHubApiError::NotFound)
    }

    pub(super) async fn graphql<T: DeserializeOwned>(
        &self,
        query: &str,
        variables: Value,
    ) -> GitHubResult<T> {
        self.app
            .client()
            .graphql(query, variables, Auth::Installation(&self.token))
            .await
    }
    /// The failed required checks of the merge group commit `group` that the
    /// queue tested and took the pull request out for, and that commit.
    async fn merge_group_failures(
        &self,
        base: &str,
        group: Option<&str>,
    ) -> GitHubResult<(Vec<String>, Option<String>)> {
        let Some(group) = group else {
            return Ok((vec![], None));
        };
        let group = commit_sha(group)
            .map_err(|_| GitHubApiError::Protocol("merge group head is not an object id".into()))?;
        let required = self.required_checks(base).await?;
        let reported = self.reported_checks(group).await?;
        let (_, failed, _) = checks::evaluate(&required, &reported);
        Ok((failed, Some(group.to_owned())))
    }
}

impl MergeTarget<'_> {
    /// One look at an open pull request at the expected head that does not
    /// conflict: `None` when its base branch has no merge queue.
    pub(super) async fn through_queue(
        &self,
        s: &Session<'_>,
        queued: &QueuedPull,
        observation: &mut MergeObservation,
    ) -> GitHubResult<Option<MergeOutcome>> {
        if !queued.is_merge_queue_enabled {
            return Ok(None);
        }
        let outcome = match self.queue.action {
            QueueAction::Observe(anchor) | QueueAction::Enqueue(anchor) => {
                self.recovery_queue(s, queued, anchor, observation).await?
            }
            QueueAction::Normal => match (
                queued.merge_queue_entry.is_some(),
                queued.since(&self.queue),
            ) {
                // A live entry stays in the queue past the deadline, unless its
                // merge group's required checks already failed (P37).
                (true, _) => self.failed_group(s, queued).await?,
                (false, Since::Added) => MergeOutcome::Queued,
                (false, Since::Removed(event)) => self.removed(s, event).await?,
                (false, Since::Nothing) if self.queue.give_up => MergeOutcome::NotMergeable {
                    message: "the merge queue wait ended before it was enqueued".into(),
                },
                (false, Since::Nothing) => self.enqueue(s, queued, observation).await?,
            },
        };
        if outcome == MergeOutcome::Queued
            && queued.head_ref_oid.as_deref() == Some(self.head)
            && let Some(entry) = queued.merge_queue_entry.as_ref()
        {
            observation.queue_entry = entry.at_head(self.head);
            observation.queue_membership = queued.membership(self.head, self.base);
        }
        Ok(Some(outcome))
    }
    /// A live entry whose merge group has a failed required check: the
    /// queue cannot merge it, so take it out now instead of waiting for
    /// GitHub to, and answer as a `failed_checks` removal does.
    async fn failed_group(
        &self,
        s: &Session<'_>,
        queued: &QueuedPull,
    ) -> GitHubResult<MergeOutcome> {
        let group = queued
            .merge_queue_entry
            .as_ref()
            .and_then(|entry| entry.group(self.head));
        let (names, merge_group) = s.merge_group_failures(self.base, group).await?;
        if names.is_empty() {
            return Ok(MergeOutcome::Queued);
        }
        s.graphql::<Value>(DEQUEUE, json!({"id": queued.id}))
            .await?;
        Ok(MergeOutcome::ChecksFailed { names, merge_group })
    }
    /// GitHub's enqueue time for the entry it made at exactly the expected
    /// head; without one the entry is waited on but nothing is recorded.
    fn enqueued(&self, answer: Enqueued, observation: &mut MergeObservation) -> MergeOutcome {
        let entry = answer
            .enqueue_pull_request
            .and_then(|e| e.merge_queue_entry);
        let Some(entry) = entry else {
            return MergeOutcome::Queued;
        };
        observation.queue_entry = entry.at_head(self.head);
        match entry.enqueued_at {
            Some(at) if observation.queue_entry.is_some() => MergeOutcome::Enqueued {
                enqueued_at_ms: at.timestamp_millis(),
            },
            _ => MergeOutcome::Queued,
        }
    }
    async fn recovery_queue(
        &self,
        s: &Session<'_>,
        queued: &QueuedPull,
        anchor: &InvalidQueueRemoval,
        observation: &mut MergeObservation,
    ) -> GitHubResult<MergeOutcome> {
        if queued.merge_queue_entry.is_some() {
            return Ok(MergeOutcome::Queued);
        }
        let waiting = match self.queue.action {
            QueueAction::Enqueue(_) => MergeOutcome::EnqueueDeferred,
            _ => MergeOutcome::Queued,
        };
        if !queued.at(self.head, self.base) {
            return Ok(waiting);
        }
        let Some(event) = queued.timeline_items.nodes.last() else {
            return Ok(waiting);
        };
        if event.is(anchor) {
            return match self.queue.action {
                QueueAction::Enqueue(_) if !self.queue.give_up => {
                    self.enqueue(s, queued, observation).await
                }
                _ => Ok(MergeOutcome::QueueReady),
            };
        }
        if event.kind == "RemovedFromMergeQueueEvent" && queued.after(anchor, event) {
            return self.removed(s, event).await;
        }
        Ok(waiting)
    }

    pub(super) async fn check_order(
        &self,
        s: &Session<'_>,
        queued: &QueuedPull,
        observation: &MergeObservation,
    ) -> GitHubResult<Option<MergeOutcome>> {
        if let Some(head) = queued.head_ref_oid.as_deref()
            && head != self.head
        {
            return Ok(Some(self.moved(head)));
        }
        if queued
            .base_ref_name
            .as_deref()
            .is_some_and(|base| base != self.base)
        {
            return Ok(Some(MergeOutcome::NotMergeable {
                message: "the pull request changed base before merge".into(),
            }));
        }
        if !observation.verify_migrations {
            return Ok(None);
        }
        queued.migration_order(s, self.repo, self.head).await
    }

    async fn enqueue(
        &self,
        s: &Session<'_>,
        queued: &QueuedPull,
        observation: &mut MergeObservation,
    ) -> GitHubResult<MergeOutcome> {
        if let Some(outcome) = self.check_order(s, queued, observation).await? {
            return Ok(outcome);
        }
        if !observation.reserve_dispatch().await? {
            return Ok(MergeOutcome::Queued);
        }
        match s.enqueue_at_head(&queued.id, self.head).await {
            Ok(answer) => Ok(self.enqueued(answer, observation)),
            Err(GitHubApiError::Invalid { message }) => {
                // The mutation pins the head. A refusal can mean it moved
                // after the queue snapshot, while the admission checks ran.
                if let Some(pull) = &observation.pull
                    && let Ok(current) = s.pull(pull.number).await
                    && current.head.sha != self.head
                {
                    observation.pull = current.pull().ok();
                    return Ok(self.moved(&current.head.sha));
                }
                Ok(self.refused(s, message, observation).await)
            }
            Err(e) => Err(e),
        }
    }
    async fn removed(&self, s: &Session<'_>, event: &QueueEvent) -> GitHubResult<MergeOutcome> {
        Ok(match event.reason.as_deref().unwrap_or("") {
            // The queue records the merge before the pull request reads merged.
            "merged" => MergeOutcome::Queued,
            "merge_conflict" => MergeOutcome::Conflict,
            "manual" => MergeOutcome::QueueRemovedManually {
                removal: manual_removal(
                    &self.queue,
                    event.actor.as_ref(),
                    event.created_at.timestamp_millis(),
                ),
            },
            // GitHub could not build the merge group commit; the head itself is fine.
            "invalid_merge_commit" => MergeOutcome::InvalidMergeCommit(InvalidQueueRemoval {
                id: event
                    .id
                    .clone()
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| {
                        GitHubApiError::Protocol(
                            "invalid merge commit removal lacks a queue event ID".into(),
                        )
                    })?,
                created_at_ms: event.created_at.timestamp_millis(),
            }),
            "failed_checks" => {
                let group = event.before_commit.as_ref().map(|c| c.oid.as_str());
                let (names, merge_group) = s.merge_group_failures(self.base, group).await?;
                MergeOutcome::ChecksFailed { names, merge_group }
            }
            other => MergeOutcome::NotMergeable {
                message: format!("removed from the merge queue: {other}"),
            },
        })
    }
}
