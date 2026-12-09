//! A merge into a base branch that requires GitHub's merge queue: enqueue the
//! pull request at the expected head (GraphQL `enqueuePullRequest`), then
//! report its place until GitHub merges it or takes it out. The one thing
//! kept between looks is GitHub's enqueue time for this operation's own
//! enqueue (`QueueWait::enqueued_at_ms`, recorded by the caller); otherwise
//! the pull request's queue entry and its last queue event say where it is.
use super::merge::MergeTarget;
use super::*;
use crate::policy::{QueueRemoval, RemovalProvenance};
use chrono::{DateTime, Utc};

<<<<<<< HEAD
const LOOK: &str = "query($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,name:$name){pullRequest(number:$number){id headRefOid isMergeQueueEnabled mergeQueueEntry{state position} timelineItems(last:1,itemTypes:[ADDED_TO_MERGE_QUEUE_EVENT,REMOVED_FROM_MERGE_QUEUE_EVENT]){nodes{__typename ... on AddedToMergeQueueEvent{createdAt} ... on RemovedFromMergeQueueEvent{reason createdAt beforeCommit{oid}}}}}}}";
const ENQUEUE: &str = "mutation($id:ID!,$head:GitObjectID!){enqueuePullRequest(input:{pullRequestId:$id,expectedHeadOid:$head}){mergeQueueEntry{state position}}}";
=======
const LOOK: &str = "query($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,name:$name){pullRequest(number:$number){id isMergeQueueEnabled mergeQueueEntry{state} timelineItems(last:1,itemTypes:[ADDED_TO_MERGE_QUEUE_EVENT,REMOVED_FROM_MERGE_QUEUE_EVENT]){nodes{__typename ... on AddedToMergeQueueEvent{createdAt} ... on RemovedFromMergeQueueEvent{reason createdAt actor{login ... on Bot{databaseId} ... on User{databaseId}} beforeCommit{oid}}}}}}}";
const ENQUEUE: &str = "mutation($id:ID!,$head:GitObjectID!){enqueuePullRequest(input:{pullRequestId:$id,expectedHeadOid:$head}){mergeQueueEntry{state enqueuedAt headCommit{oid}}}}";
const ENTRY: &str = "query($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,name:$name){pullRequest(number:$number){id merged mergeQueueEntry{state}}}}";
>>>>>>> refs/remotes/central/main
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
struct QueuedPull {
    id: String,
    is_merge_queue_enabled: bool,
    head_ref_oid: Option<String>,
    merge_queue_entry: Option<Value>,
    timeline_items: Timeline,
}
#[derive(Deserialize)]
struct Timeline {
    nodes: Vec<QueueEvent>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueueEvent {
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
    merge_queue_entry: Option<EnqueuedQueueEntry>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EnqueuedQueueEntry {
    enqueued_at: Option<DateTime<Utc>>,
    head_commit: Option<Commit>,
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
    /// The removal's reason, the merge group commit it names, its actor and
    /// when GitHub recorded it.
    Removed {
        reason: &'a str,
        group: Option<&'a str>,
        actor: Option<&'a Actor>,
        at_ms: i64,
    },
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
            Some(event) if event.created_at.timestamp_millis() >= bound => {
                match (event.kind.as_str(), event.reason.as_deref()) {
                    ("RemovedFromMergeQueueEvent", reason) => Since::Removed {
                        reason: reason.unwrap_or(""),
                        group: event.before_commit.as_ref().map(|c| c.oid.as_str()),
                        actor: event.actor.as_ref(),
                        at_ms: event.created_at.timestamp_millis(),
                    },
                    _ => Since::Added,
                }
            }
            _ => Since::Nothing,
        }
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
        let variables =
            json!({"owner": self.repo.owner, "name": self.repo.name, "number": pull.number});
        let look: Look = s.graphql(LOOK, variables).await?;
        let queued = look
            .repository
            .and_then(|r| r.pull_request)
            .ok_or(GitHubApiError::NotFound)?;
        if !queued.is_merge_queue_enabled {
            return Ok(None);
        }
        let outcome = match (
            queued.merge_queue_entry.is_some(),
            queued.since(&self.queue),
        ) {
            // A live entry may belong to a newer enqueue than this operation.
            // It stays in the queue past the deadline: a runner backlog
            // holding the merge group is no reason to take it out.
            (true, _) | (false, Since::Added) => MergeOutcome::Queued,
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
<<<<<<< HEAD
                match s.graphql::<Value>(ENQUEUE, enqueue).await {
                    Ok(response) => {
                        observation.queue_entry = response
                            .pointer("/enqueuePullRequest/mergeQueueEntry")
                            .filter(|entry| entry.is_object())
                            .map(queue_entry);
                        MergeOutcome::Queued
                    }
=======
                match s.graphql::<Enqueued>(ENQUEUE, enqueue).await {
                    Ok(answer) => self.enqueued(answer),
>>>>>>> refs/remotes/central/main
                    // For example a required check has not concluded on the
                    // head yet: that waits, any other refusal does not.
                    Err(GitHubApiError::Invalid { message }) => {
                        self.refused(s, message, observation).await
                    }
                    Err(e) => return Err(e),
                }
            }
        };
        if outcome == MergeOutcome::Queued
            && queued.head_ref_oid.as_deref() == Some(self.head)
            && let Some(entry) = queued.merge_queue_entry.as_ref()
        {
            observation.queue_entry = Some(queue_entry(entry));
        }
        Ok(Some(outcome))
    }
    /// GitHub's enqueue time for the entry it made at exactly the expected
    /// head; without one the entry is waited on but nothing is recorded.
    fn enqueued(&self, answer: Enqueued) -> MergeOutcome {
        let entry = answer
            .enqueue_pull_request
            .and_then(|e| e.merge_queue_entry);
        match entry {
            Some(EnqueuedQueueEntry {
                enqueued_at: Some(at),
                head_commit: Some(head),
            }) if head.oid == self.head => MergeOutcome::Enqueued {
                enqueued_at_ms: at.timestamp_millis(),
            },
            _ => MergeOutcome::Queued,
        }
    }
    async fn removed(
        &self,
        s: &Session<'_>,
        reason: &str,
        group: Option<&str>,
    ) -> GitHubResult<MergeOutcome> {
        Ok(match reason {
            // The queue records the merge before the pull request reads merged.
            "merged" => MergeOutcome::Queued,
            "merge_conflict" => MergeOutcome::Conflict,
            "failed_checks" => {
                let (names, merge_group) = s.merge_group_failures(self.base, group).await?;
                MergeOutcome::ChecksFailed { names, merge_group }
            }
            other => MergeOutcome::NotMergeable {
                message: format!("removed from the merge queue: {other}"),
            },
        })
    }
}

fn queue_entry(entry: &Value) -> QueueEntry {
    QueueEntry {
        position: entry["position"].as_u64().filter(|position| *position > 0),
    }
}
