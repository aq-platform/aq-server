//! A merge into a base branch that requires GitHub's merge queue: enqueue the
//! pull request at the expected head (GraphQL `enqueuePullRequest`), then
//! report its place until GitHub merges it or takes it out. Nothing is kept
//! between looks: the pull request's queue entry and its last queue event
//! say where it is.
use super::merge::MergeTarget;
use super::*;
use chrono::{DateTime, Utc};

const LOOK: &str = "query($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,name:$name){pullRequest(number:$number){id headRefOid isMergeQueueEnabled mergeQueueEntry{state position} timelineItems(last:1,itemTypes:[ADDED_TO_MERGE_QUEUE_EVENT,REMOVED_FROM_MERGE_QUEUE_EVENT]){nodes{__typename ... on AddedToMergeQueueEvent{createdAt} ... on RemovedFromMergeQueueEvent{reason createdAt beforeCommit{oid}}}}}}}";
const ENQUEUE: &str = "mutation($id:ID!,$head:GitObjectID!){enqueuePullRequest(input:{pullRequestId:$id,expectedHeadOid:$head}){mergeQueueEntry{state position}}}";
const DEQUEUE: &str =
    "mutation($id:ID!){dequeuePullRequest(input:{id:$id}){mergeQueueEntry{state}}}";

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
    created_at: DateTime<Utc>,
    /// On a removal for failed checks, the merge group commit the queue tested.
    #[serde(default)]
    before_commit: Option<Commit>,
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
    Removed(&'a str, Option<&'a str>),
}
impl QueuedPull {
    // shortcut: compares GitHub's clock with the host's; a removal within the
    // skew after acceptance reads as older and is enqueued again (the deadline
    // still ends it). Keep the enqueue time durably if that ever shows up.
    fn since(&self, since_ms: i64) -> Since<'_> {
        match self.timeline_items.nodes.last() {
            Some(event) if event.created_at.timestamp_millis() >= since_ms => {
                let group = event.before_commit.as_ref().map(|c| c.oid.as_str());
                match (event.kind.as_str(), event.reason.as_deref()) {
                    ("RemovedFromMergeQueueEvent", reason) => {
                        Since::Removed(reason.unwrap_or(""), group)
                    }
                    _ => Since::Added,
                }
            }
            _ => Since::Nothing,
        }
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
            queued.since(self.queue.since_ms),
        ) {
            (true, _) if self.queue.give_up => self.dequeue(s, &queued.id).await?,
            (true, _) | (false, Since::Added) => MergeOutcome::Queued,
            (false, Since::Removed(reason, group)) => self.removed(s, reason, group).await?,
            (false, Since::Nothing) if self.queue.give_up => MergeOutcome::NotMergeable {
                message: "the merge queue wait ended before it was enqueued".into(),
            },
            (false, Since::Nothing) => {
                let enqueue = json!({"id": queued.id, "head": self.head});
                match s.graphql::<Value>(ENQUEUE, enqueue).await {
                    Ok(response) => {
                        observation.queue_entry = response
                            .pointer("/enqueuePullRequest/mergeQueueEntry")
                            .filter(|entry| entry.is_object())
                            .map(queue_entry);
                        MergeOutcome::Queued
                    }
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
