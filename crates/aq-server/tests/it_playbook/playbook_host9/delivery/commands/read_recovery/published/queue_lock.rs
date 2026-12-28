//! Task 36719f1d: a new result of a task whose pull request is in the merge
//! queue at an older head. In production (task ab649eb5, PR #1142) the queue
//! held head 618ed1b8 while delivery dispatched five publications of the new
//! head c75c398d under lease 618ed1b8. GitHub refused each push; they were
//! recorded as `remote_rejected`/`unreachable` only, and the task was held
//! `branch_publication_refused` until the global supervisor dequeued #1142.
//!
//! Real here, as in the parent modules: the driver's quanta, the engine on
//! protected PostgreSQL, the host's delivery commands, the operation runner,
//! the retained-publication fence and the delivery store. Synthetic: Graph,
//! the result port, central Git and the forge ([`super::Fake`]), whose pull
//! request #7 can be queued at its head (`queued`).
use super::*;
use aq_delivery::{ChecksState, queue_lock::PR_IN_MERGE_QUEUE, queue_withdrawals};

/// The forge's log lines that begin with `prefix`.
fn logged(r: &Recovery, prefix: &str) -> Vec<String> {
    let log = r.fake.log.lock().unwrap();
    log.iter()
        .filter(|l| l.starts_with(prefix))
        .cloned()
        .collect()
}

impl Recovery {
    /// An earlier result of the task was published at `lease`, and its pull
    /// request #7 is open on the forge at head `queued`, in the merge queue.
    async fn queued_at(&self, lease: &str, queued: &str) {
        let pool = self.h.pool().await;
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SET LOCAL session_replication_role=replica")
            .execute(&mut *tx)
            .await
            .unwrap();
        let op = Uuid::new_v4();
        sqlx::query("INSERT INTO playbook_host_operations(operation_id,namespace_id,generation,intent_id,command_name,subject_id,subject_revision,request,status,output,created_at_ms,completed_at_ms)
                     VALUES($1,$2,1,$3,'branch.publish',$4,3,'{}','published',$5,$6,$6)")
            .bind(op).bind(self.h.service.namespace.namespace_id).bind(op.to_string())
            .bind(self.task.to_string()).bind(json!({"head":lease})).bind(self.h.clock() - 1)
            .execute(&mut *tx).await.unwrap();
        sqlx::query("INSERT INTO delivery_pull_requests(task_id,number,url,state,mergeable,checks_state,updated_at_ms)
                     VALUES($1,7,'https://example.test/pr/7','open','unknown','none',$2)")
            .bind(self.task).bind(self.h.clock().max(1))
            .execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        *self.fake.pr_head.lock().unwrap() = queued.to_owned();
        *self.fake.queued.lock().unwrap() = true;
    }

    /// Runs the driver, one GitHub poll interval per round, until `done`
    /// holds or `rounds` have passed; whether it held.
    async fn rounds(&self, rounds: usize, done: impl Fn(&Self) -> bool) -> bool {
        let poll = aq_role_settings::delivery::DeliveryLimits::default().github_poll_interval_ms;
        for _ in 0..rounds {
            for _ in 0..10 {
                self.driver.quantum().await.unwrap();
            }
            if done(self) {
                return true;
            }
            self.h.later(poll as i64);
        }
        done(self)
    }

    /// The recorded delivery hold of the original result: reason and detail.
    async fn hold(&self) -> Option<(Option<String>, Option<String>)> {
        sqlx::query_as(
            "SELECT reason,detail FROM delivery_decisions WHERE result_id=$1 AND decision='held'",
        )
        .bind(self.original.result_id)
        .fetch_optional(&self.h.pool().await)
        .await
        .unwrap()
    }

    /// Announce the held result again, as often as a long wait would.
    async fn announce_again(&self, times: usize) {
        let repeat =
            aq_role_settings::delivery::DeliveryLimits::default().decision_repeat_ms as i64;
        for _ in 0..times {
            self.h.later(repeat + 1);
            for _ in 0..20 {
                self.driver.quantum().await.unwrap();
            }
        }
    }
}

/// Criterion 2: the queued head is the head AQ last published for the task,
/// so the new result supersedes it. Delivery dequeues it itself, records the
/// withdrawal, publishes the new head under the same lease and goes on to the
/// normal checks and merge; its own dequeue fences nothing.
#[tokio::test]
async fn a_superseded_queued_head_is_dequeued_before_the_new_result_is_published_and_merged() {
    let r = opening().await;
    let (stale, new) = (oid('6'), oid('a'));
    r.queued_at(&stale, &stale).await;
    *r.fake.pr_follows_push.lock().unwrap() = true;
    *r.fake.checks.lock().unwrap() = (ChecksState::Passed, vec![]);

    let merged = r.rounds(30, |r| !logged(r, "merge ").is_empty()).await;
    assert!(merged, "{:?}", r.fake.log.lock().unwrap());
    let log = r.fake.log.lock().unwrap().clone();
    let dequeued = log.iter().position(|l| l == "dequeue 7").unwrap();
    let pushed = log.iter().position(|l| l.starts_with("publish ")).unwrap();
    assert!(dequeued < pushed, "{log:?}");
    assert_eq!(logged(&r, "dequeue "), ["dequeue 7"]);
    let branch = aq_delivery::commands::task_branch(r.task);
    assert_eq!(r.pushes(), [format!("publish {branch} lease {stale}")]);
    assert_eq!(logged(&r, "merge "), [format!("merge squash {new}")]);

    // Audited as AQ's own withdrawal of the stale head, under the publication.
    let pool = r.h.pool().await;
    let publication = r.publications().await.last().unwrap().operation;
    let (operation, head, number, reason): (Uuid, String, i64, String) = sqlx::query_as(
        "SELECT operation_id,head,pull_request,reason FROM delivery_queue_withdrawals WHERE task_id=$1",
    )
    .bind(r.task)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (operation, head.as_str(), number, reason.as_str()),
        (
            publication,
            stale.as_str(),
            7,
            queue_withdrawals::SUPERSEDED
        )
    );
    let comments: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM task_comments WHERE task_id=$1 AND body LIKE '%supersedes that head%'",
    )
    .bind(r.task)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(comments, 1);
    // Not an owner or supervisor dequeue: nothing fences the new head.
    let interventions: i64 = sqlx::query_scalar("SELECT count(*) FROM pull_request_interventions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(interventions, 0);
    let mut db = pool.acquire().await.unwrap();
    let project = r.original.project_id;
    let fenced = aq_delivery::pull_request_interventions::enqueue_blocked(
        &mut db,
        project,
        7,
        r.task,
        Some(&new),
    );
    assert!(!fenced.await.unwrap());
    assert!(r.hold().await.is_none());
    r.driver.stop().await.unwrap();
}

/// Criteria 1 and 4: the queued head is not one AQ published, so delivery
/// does not dequeue it by itself. It sends no push, holds the result with a
/// typed hold naming the pull request, both heads and the remedy, and keeps
/// sending none while the pull request stays queued. Once a supervisor
/// dequeues it, the hold ends by itself and the result is published once.
#[tokio::test]
async fn a_pull_request_queued_at_another_head_holds_the_result_without_a_push() {
    let r = opening().await;
    let (lease, queued, new) = (oid('5'), oid('6'), oid('a'));
    r.queued_at(&lease, &queued).await;

    r.rounds(15, |_| false).await;
    assert!(r.pushes().is_empty(), "{:?}", r.fake.log.lock().unwrap());
    assert!(logged(&r, "dequeue ").is_empty());
    assert!(r.dispatched(r.original.result_id).await.is_empty());
    let (reason, detail) = r.hold().await.expect("held");
    assert_eq!(reason.as_deref(), Some(PR_IN_MERGE_QUEUE));
    let detail = detail.unwrap();
    for named in [
        "#7",
        &queued,
        &new,
        "pull_request.dequeue",
        "result.publication.redispatch",
    ] {
        assert!(detail.contains(named), "{named}: {detail}");
    }
    let publications = r.publications().await;
    let first = publications.first().unwrap();
    assert_eq!(first.status, "refused");
    assert_eq!(
        first.request["answer_note"],
        format!("publication_not_dispatched: {PR_IN_MERGE_QUEUE}")
    );
    let wait = r.task_read().await;
    assert_eq!(wait["hold_reason"], PR_IN_MERGE_QUEUE);
    assert_eq!(wait["wake_condition"], "pull_request_left_merge_queue");
    assert!(
        wait["message"].as_str().unwrap().contains(&queued),
        "{wait}"
    );

    // No retry storm: announced again and again, still no push.
    r.announce_again(3).await;
    assert!(r.pushes().is_empty(), "{:?}", r.fake.log.lock().unwrap());
    assert!(r.dispatched(r.original.result_id).await.is_empty());
    assert_eq!(
        r.hold().await.and_then(|(reason, _)| reason).as_deref(),
        Some(PR_IN_MERGE_QUEUE)
    );

    // The supervisor dequeued the pull request: the hold ends by itself.
    *r.fake.queued.lock().unwrap() = false;
    let mut published = false;
    for _ in 0..4 {
        r.announce_again(1).await;
        published = !r.pushes().is_empty();
        if published {
            break;
        }
    }
    assert!(published, "{:?}", r.task_read().await);
    assert_eq!(r.pushes().len(), 1);
    assert_eq!(r.dispatched(r.original.result_id).await.len(), 1);
    r.driver.stop().await.unwrap();
}

/// Criteria 3 and 4: the queue took the pull request after delivery looked.
/// The remote refuses the push; the publication record keeps the class
/// `merge_queue_locked` next to the unchanged `remote_rejected` note, the
/// result is held with the named cause, and no further push is sent.
#[tokio::test]
async fn a_push_refused_by_the_merge_queue_is_classified_and_not_repeated() {
    let r = opening().await;
    let (stale, new) = (oid('6'), oid('a'));
    r.queued_at(&stale, &stale).await;
    // The check before dispatch reads no queue entry; the classification does.
    *r.fake.queue_hidden.lock().unwrap() = 1;
    *r.fake.push_rejected.lock().unwrap() = true;

    let pushed = r.rounds(10, |r| !r.pushes().is_empty()).await;
    assert!(pushed, "{:?}", r.fake.log.lock().unwrap());
    r.rounds(5, |_| false).await;
    let refused: Vec<_> = r
        .publications()
        .await
        .into_iter()
        .filter(|p| p.request["answer_note"] == "remote_rejected")
        .collect();
    assert_eq!(refused.len(), 1, "{:?}", r.publications().await);
    assert_eq!(refused[0].status, "refused");
    assert_eq!(refused[0].request["rejection_class"], "merge_queue_locked");
    let (reason, detail) = r.hold().await.expect("held");
    assert_eq!(reason.as_deref(), Some(PR_IN_MERGE_QUEUE));
    let detail = detail.unwrap();
    assert!(detail.contains("#7") && detail.contains(&stale) && detail.contains(&new));

    r.announce_again(3).await;
    assert_eq!(r.pushes().len(), 1, "{:?}", r.fake.log.lock().unwrap());
    assert!(logged(&r, "dequeue ").is_empty());
    r.driver.stop().await.unwrap();
}
