//! A merge into a base branch that requires GitHub's merge queue: enqueue the
//! pull request at the expected head (GraphQL `enqueuePullRequest`), then
<<<<<<< HEAD
//! report its place until GitHub merges it or takes it out. Recovery supplies
//! the removal it last handled so a delayed snapshot cannot admit it again.
=======
//! report its place until GitHub merges it or takes it out. The one thing
//! kept between looks is GitHub's enqueue time for this operation's own
//! enqueue (`QueueWait::enqueued_at_ms`, recorded by the caller); otherwise
//! the pull request's queue entry and its last queue event say where it is.
>>>>>>> refs/remotes/central/main
use super::merge::MergeTarget;
use super::*;
use crate::policy::{QueueRemoval, RemovalProvenance};
use chrono::{DateTime, Utc};

<<<<<<< HEAD
const LOOK: &str = "query($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,name:$name){pullRequest(number:$number){id state headRefOid baseRefName baseRefOid isMergeQueueEnabled mergeQueueEntry{state} timelineItems(last:3,itemTypes:[ADDED_TO_MERGE_QUEUE_EVENT,REMOVED_FROM_MERGE_QUEUE_EVENT]){nodes{__typename ... on AddedToMergeQueueEvent{id createdAt} ... on RemovedFromMergeQueueEvent{id reason createdAt actor{login} beforeCommit{oid}}}}}}}";
const ENQUEUE: &str = "mutation($id:ID!,$head:GitObjectID!){enqueuePullRequest(input:{pullRequestId:$id,expectedHeadOid:$head}){mergeQueueEntry{state}}}";
=======
const LOOK: &str = "query($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,name:$name){pullRequest(number:$number){id headRefOid isMergeQueueEnabled mergeQueueEntry{state position headCommit{oid}} timelineItems(last:1,itemTypes:[ADDED_TO_MERGE_QUEUE_EVENT,REMOVED_FROM_MERGE_QUEUE_EVENT]){nodes{__typename ... on AddedToMergeQueueEvent{createdAt} ... on RemovedFromMergeQueueEvent{reason createdAt actor{login ... on Bot{databaseId} ... on User{databaseId}} beforeCommit{oid}}}}}}}";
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

>>>>>>> refs/remotes/central/main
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
    head_ref_oid: Option<String>,
    merge_queue_entry: Option<QueueEntrySnapshot>,
    timeline_items: Timeline,
    state: Option<String>,
    head_ref_oid: Option<String>,
    base_ref_name: Option<String>,
    base_ref_oid: Option<String>,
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
    fn at_head(&self, head: &str) -> Option<QueueEntry> {
        self.head_commit
            .as_ref()
            .filter(|commit| commit.oid == head)?;
        Some(QueueEntry {
            position: self
                .position
                .filter(|position| *position > 0)
                .map(|p| p as u64),
        })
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
<<<<<<< HEAD
    Removed(&'a QueueEvent),
=======
    /// The removal's reason, the merge group commit it names, its actor and
    /// when GitHub recorded it.
    Removed {
        reason: &'a str,
        group: Option<&'a str>,
        actor: Option<&'a Actor>,
        at_ms: i64,
    },
>>>>>>> refs/remotes/central/main
}
impl QueuedPull {
    /// The last queue event that belongs to this operation. Once the
    /// operation has enqueued, the bound is GitHub's own enqueue time for it
    /// (`enqueued_at_ms`), compared with GitHub's event times: neither a
    /// restart nor host clock skew moves it. Before that, the bound is the
    /// host's acceptance time (`since_ms`); a removal within the skew after
    /// acceptance then reads as older and is enqueued again. GitHub reports
    /// whole seconds, and the enqueue's own event may carry the second
    /// before the entry's time, so the recorded bound allows one second.
    fn since(&self, queue: &QueueWait) -> Since<'_> {
        let bound = queue
            .enqueued_at_ms
            .map_or(queue.since_ms, |at| at.saturating_sub(1000));
        match self.timeline_items.nodes.last() {
<<<<<<< HEAD
            Some(event) if event.created_at.timestamp_millis() >= since_ms => {
                match event.kind.as_str() {
                    "RemovedFromMergeQueueEvent" => Since::Removed(event),
=======
            Some(event) if event.created_at.timestamp_millis() >= bound => {
                match (event.kind.as_str(), event.reason.as_deref()) {
                    ("RemovedFromMergeQueueEvent", reason) => Since::Removed {
                        reason: reason.unwrap_or(""),
                        group: event.before_commit.as_ref().map(|c| c.oid.as_str()),
                        actor: event.actor.as_ref(),
                        at_ms: event.created_at.timestamp_millis(),
                    },
>>>>>>> refs/remotes/central/main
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

    pub(super) fn can_refresh(&self, pr: &PullRequest, removal: &QueueRemoval) -> bool {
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
    fn after(&self, anchor: &QueueRemoval, last: &QueueEvent) -> bool {
        let nodes = &self.timeline_items.nodes;
        let earlier = &nodes[..nodes.len() - 1];
        if last.created_at.timestamp_millis() < anchor.created_at_ms {
            return false;
        }
        let anchor_index = earlier.iter().position(|event| event.is(anchor));
        if last.reason.as_deref() != Some("invalid_merge_commit") {
            return anchor_index.is_some()
                || last.created_at.timestamp_millis() > anchor.created_at_ms;
        }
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
    fn is(&self, removal: &QueueRemoval) -> bool {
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

impl Session<'_> {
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

    async fn graphql<T: DeserializeOwned>(&self, query: &str, variables: Value) -> GitHubResult<T> {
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
        pull: &WirePull,
        observation: &mut MergeObservation,
    ) -> GitHubResult<Option<MergeOutcome>> {
        let queued = s.queue_look(self.repo, pull.number).await?;
        if !queued.is_merge_queue_enabled {
            return Ok(None);
        }
        if let QueueAction::Observe(anchor) | QueueAction::Enqueue(anchor) = self.queue.action {
            return self.recovery_queue(s, queued, anchor).await.map(Some);
        }
        let outcome = match (
            queued.merge_queue_entry.is_some(),
            queued.since(&self.queue),
        ) {
            // A live entry may belong to a newer enqueue than this operation.
            // It stays in the queue past the deadline: a runner backlog
            // holding the merge group is no reason to take it out.
            (true, _) | (false, Since::Added) => MergeOutcome::Queued,
<<<<<<< HEAD
            (false, Since::Removed(event)) => self.removed(s, event).await?,
            (false, Since::Nothing) if self.queue.give_up => MergeOutcome::NotMergeable {
                message: "the merge queue wait ended before it was enqueued".into(),
            },
            (false, Since::Nothing) => self.enqueue(s, &queued.id).await?,
=======
            (
                false,
                Since::Removed {
                    reason: "manual",
                    actor,
                    at_ms,
                    ..
                },
            ) => MergeOutcome::QueueRemovedManually {
                removal: manual_removal(&self.queue, actor, at_ms),
            },
            (false, Since::Removed { reason, group, .. }) => self.removed(s, reason, group).await?,
            (false, Since::Nothing) if self.queue.give_up => MergeOutcome::NotMergeable {
                message: "the merge queue wait ended before it was enqueued".into(),
            },
            (false, Since::Nothing) => {
                let enqueue = json!({"id": queued.id, "head": self.head});
                match s.graphql::<Enqueued>(ENQUEUE, enqueue).await {
                    Ok(answer) => self.enqueued(answer, observation),
                    // For example a required check has not concluded on the
                    // head yet: that waits, any other refusal does not.
                    Err(GitHubApiError::Invalid { message }) => {
                        self.refused(s, message, observation).await
                    }
                    Err(e) => return Err(e),
                }
            }
>>>>>>> refs/remotes/central/main
        };
        if outcome == MergeOutcome::Queued
            && queued.head_ref_oid.as_deref() == Some(self.head)
            && let Some(entry) = queued.merge_queue_entry.as_ref()
        {
            observation.queue_entry = entry.at_head(self.head);
        }
        Ok(Some(outcome))
    }
<<<<<<< HEAD

    async fn recovery_queue(
=======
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
    async fn removed(
>>>>>>> refs/remotes/central/main
        &self,
        s: &Session<'_>,
        queued: QueuedPull,
        anchor: &QueueRemoval,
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
                QueueAction::Enqueue(_) if !self.queue.give_up => self.enqueue(s, &queued.id).await,
                _ => Ok(MergeOutcome::QueueReady),
            };
        }
        if event.kind == "RemovedFromMergeQueueEvent" && queued.after(anchor, event) {
            return self.removed(s, event).await;
        }
        Ok(waiting)
    }

    async fn enqueue(&self, s: &Session<'_>, id: &str) -> GitHubResult<MergeOutcome> {
        let enqueue = json!({"id": id, "head": self.head});
        match s.graphql::<Value>(ENQUEUE, enqueue).await {
            Ok(_) => Ok(MergeOutcome::Queued),
            Err(GitHubApiError::Invalid { message }) => Ok(self.refused(s, message).await),
            Err(e) => Err(e),
        }
    }
    async fn removed(&self, s: &Session<'_>, event: &QueueEvent) -> GitHubResult<MergeOutcome> {
        Ok(match event.reason.as_deref().unwrap_or("") {
            // The queue records the merge before the pull request reads merged.
            "merged" => MergeOutcome::Queued,
            "merge_conflict" => MergeOutcome::Conflict,
            "manual" => MergeOutcome::QueueRemovedManually {
                actor: event.actor.as_ref().map(|actor| actor.login.clone()),
            },
            // GitHub could not build the merge group commit; the head itself is fine.
            "invalid_merge_commit" => MergeOutcome::InvalidMergeCommit(QueueRemoval {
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
