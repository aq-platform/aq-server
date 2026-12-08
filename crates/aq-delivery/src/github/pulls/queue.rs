//! A merge into a base branch that requires GitHub's merge queue: enqueue the
//! pull request at the expected head (GraphQL `enqueuePullRequest`), then
//! report its place until GitHub merges it or takes it out. Recovery supplies
//! the removal it last handled so a delayed snapshot cannot admit it again.
use super::merge::MergeTarget;
use super::*;
use chrono::{DateTime, Utc};

<<<<<<< HEAD
const LOOK: &str = "query($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,name:$name){pullRequest(number:$number){id state headRefOid baseRefName baseRefOid isMergeQueueEnabled mergeQueueEntry{state} timelineItems(last:3,itemTypes:[ADDED_TO_MERGE_QUEUE_EVENT,REMOVED_FROM_MERGE_QUEUE_EVENT]){nodes{__typename ... on AddedToMergeQueueEvent{id createdAt} ... on RemovedFromMergeQueueEvent{id reason createdAt beforeCommit{oid}}}}}}}";
=======
const LOOK: &str = "query($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,name:$name){pullRequest(number:$number){id isMergeQueueEnabled mergeQueueEntry{state} timelineItems(last:1,itemTypes:[ADDED_TO_MERGE_QUEUE_EVENT,REMOVED_FROM_MERGE_QUEUE_EVENT]){nodes{__typename ... on AddedToMergeQueueEvent{createdAt} ... on RemovedFromMergeQueueEvent{reason createdAt actor{login} beforeCommit{oid}}}}}}}";
>>>>>>> refs/remotes/central/main
const ENQUEUE: &str = "mutation($id:ID!,$head:GitObjectID!){enqueuePullRequest(input:{pullRequestId:$id,expectedHeadOid:$head}){mergeQueueEntry{state}}}";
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
    merge_queue_entry: Option<Value>,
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
struct Actor {
    login: String,
}
#[derive(Deserialize)]
struct Commit {
    oid: String,
}
/// The pull request's last queue event, when it happened at or after `since_ms`.
enum Since<'a> {
    Nothing,
    Added,
    /// The removal's reason and the merge group commit it names.
<<<<<<< HEAD
    Removed(&'a QueueEvent),
=======
    Removed(&'a str, Option<&'a str>, Option<&'a str>),
>>>>>>> refs/remotes/central/main
}
impl QueuedPull {
    // shortcut: compares GitHub's clock with the host's; a removal within the
    // skew after acceptance reads as older and is enqueued again (the deadline
    // still ends it). Keep the enqueue time durably if that ever shows up.
    fn since(&self, since_ms: i64) -> Since<'_> {
        match self.timeline_items.nodes.last() {
            Some(event) if event.created_at.timestamp_millis() >= since_ms => {
<<<<<<< HEAD
                match event.kind.as_str() {
                    "RemovedFromMergeQueueEvent" => Since::Removed(event),
=======
                let group = event.before_commit.as_ref().map(|c| c.oid.as_str());
                match (event.kind.as_str(), event.reason.as_deref()) {
                    ("RemovedFromMergeQueueEvent", reason) => Since::Removed(
                        reason.unwrap_or(""),
                        group,
                        event.actor.as_ref().map(|a| a.login.as_str()),
                    ),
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
        let (_, failed) = checks::evaluate(&required, &reported);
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
            queued.since(self.queue.since_ms),
        ) {
            // A live entry may belong to a newer enqueue than this operation.
            (true, _) | (false, Since::Added) => MergeOutcome::Queued,
<<<<<<< HEAD
            (false, Since::Removed(event)) => self.removed(s, event).await?,
=======
            (false, Since::Removed("manual", _, actor)) => MergeOutcome::QueueRemovedManually {
                actor: actor.map(str::to_owned),
            },
            (false, Since::Removed(reason, group, _)) => self.removed(s, reason, group).await?,
>>>>>>> refs/remotes/central/main
            (false, Since::Nothing) if self.queue.give_up => MergeOutcome::NotMergeable {
                message: "the merge queue wait ended before it was enqueued".into(),
            },
            (false, Since::Nothing) => self.enqueue(s, &queued.id).await?,
        };
        Ok(Some(outcome))
    }
<<<<<<< HEAD

    async fn recovery_queue(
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
    async fn dequeue(&self, s: &Session<'_>, id: &str) -> GitHubResult<MergeOutcome> {
        match s.graphql::<Value>(DEQUEUE, json!({"id": id})).await {
            Ok(_) => Ok(MergeOutcome::NotMergeable {
                message: "the merge queue did not merge it before the deadline".into(),
            }),
            // GitHub is merging it already: the next look sees the merge.
            Err(GitHubApiError::Invalid { .. }) => Ok(MergeOutcome::Queued),
            Err(e) => Err(e),
        }
    }
    async fn removed(&self, s: &Session<'_>, event: &QueueEvent) -> GitHubResult<MergeOutcome> {
        Ok(match event.reason.as_deref().unwrap_or("") {
=======
    async fn removed(
        &self,
        s: &Session<'_>,
        reason: &str,
        group: Option<&str>,
    ) -> GitHubResult<MergeOutcome> {
        Ok(match reason {
>>>>>>> refs/remotes/central/main
            // The queue records the merge before the pull request reads merged.
            "merged" => MergeOutcome::Queued,
            "merge_conflict" => MergeOutcome::Conflict,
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
