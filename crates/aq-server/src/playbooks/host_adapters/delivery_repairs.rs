//! Repair work owns its own attempt. Its only publication is a leased advance
//! of the original result's open pull request.
use super::*;
use aq_delivery::{
    admission_holds::{Revision, Task},
    commands::{self as delivery, Delivery, DeliveryTarget, TaskOperation, repair::Failure},
};
use aq_playbook_domain::delivery_runs::DeliveryOps;
use serde::Deserialize;
use sqlx::types::Json;

#[derive(Deserialize)]
struct Candidate {
    original_task: Uuid,
    original_result: Uuid,
    attempt_id: Uuid,
    project_id: Uuid,
    workspace_id: Uuid,
    repository_id: Uuid,
    repository_generation: i64,
    pull_request: i64,
    failing_head: String,
    failure: Failure,
}

#[derive(Deserialize)]
struct Repair {
    repair_task: Uuid,
    original_task: Uuid,
    original_result: Uuid,
    project_id: Uuid,
    repository_id: Uuid,
    repository_generation: i64,
    pull_request: i64,
    failing_head: String,
    failure: Failure,
    graph_request: Value,
    linked: bool,
    repair_result: Option<Uuid>,
    published_head: Option<String>,
    finished: bool,
}

pub(crate) fn supported(_state: &crate::AppState) -> bool {
    #[cfg(feature = "test-support")]
    {
        const FORMAT: u32 = 306;
        if _state.store.fixture_profile.is_some_and(|v| v < FORMAT) {
            return false;
        }
    }
    true
}

fn identity(repository: Uuid, pr: i64, head: &str) -> Uuid {
    Uuid::new_v5(
        &repository,
        format!("aq.delivery.repair/{pr}/{head}").as_bytes(),
    )
}

fn graph_request(id: Uuid, candidate: &Candidate, node: &Value, log: &str) -> Value {
    let task = candidate.original_task;
    let branch = delivery::task_branch(task);
    let pr = candidate.pull_request;
    let head = &candidate.failing_head;
    let names = candidate.failure.names.join(", ");
    let requirements = node["body"].as_str().unwrap_or_default();
    let body = format!(
        "Repair the failing checks on existing PR #{pr}. Work on {branch} from {head}. \
         Integrate current main if needed. Keep the original task's requirements and tests. \
         Commit the fix and report the exact checks run. AQ publishes the repair to this PR.\n\n\
         Original task {task}.\n\n{requirements}\n\n\
         Failed checks ({}) on {head}: {names}.",
        candidate.failure.source,
    );
    json!({
        "idempotency_key": format!("aq-delivery-repair-{id}"),
        "reason": "Repair failed delivery checks",
        "operations": [{
            "op":"create_node", "id":id, "kind":"task", "task_state":"active",
            "title":format!("Repair failing checks on PR #{pr}"),
            "body":aq_playbook_domain::delivery_store::with_log(body, log),
            "acceptance_criteria":node["acceptance_criteria"].as_str().unwrap_or_default(),
            "labels":["bugfix", "delivery-repair"],
            "metadata":{"aq:project_id":candidate.project_id,"aq:delivery_repair_of":task,
                        "aq:repair_content_revision":node["content_revision"]}
        }, {
            "op":"add_edge", "id":Uuid::new_v5(&id, b"blocks"),
            "edge_type":"blocks", "source":id, "target":task,
            "description":"Delivery waits for the repair on its existing pull request",
            "source_revision":null, "target_revision":null
        }],
    })
}

impl Service {
    pub(in crate::playbooks) async fn collect_delivery_repairs(
        &self,
        owner: &RuntimeOwner,
    ) -> Result<()> {
        let Some(host) = self.host.as_deref() else {
            return Ok(());
        };
        if !self.profile.is_delivery() {
            return Ok(());
        }
        if !supported(&host.state) {
            return Ok(());
        }
        let now = self.now()?;
        let project = (!(self.installation_routing || cfg!(feature = "scoped_playbooks")))
            .then_some(self.namespace.project_id);
        let limits = aq_role_settings::delivery_limits(&self.pool)
            .await
            .map_err(|_| Error::Unknown)?
            .0;
        let mut tx = self.tx().await?;
        self.runtime(&self.namespace_locked(&mut tx).await?, owner)?;
        let repair: Option<Json<Repair>> = sqlx::query_scalar(
            "SELECT to_jsonb(r) FROM delivery_repairs r
             JOIN delivery_decisions d ON d.result_id=r.original_result AND d.decision='held'
             JOIN profiled_result_heads h ON h.report_id=d.result_id
             JOIN execution_attempts a ON a.attempt_id=h.attempt_id AND a.holds_task
             JOIN project_execution_bindings b ON b.project_id=r.project_id
             WHERE ($1::uuid IS NULL OR r.project_id=$1) AND NOT r.escalated
               AND b.paused IS NULL AND b.deleted IS NULL AND b.binding->'enabled'='true'::jsonb
               AND NOT EXISTS (SELECT 1 FROM task_holds_current t WHERE t.task_id=r.original_task
                               AND t.reason NOT IN ('returns_exhausted','delivery_policy_held','delivery_result_held'))
               AND r.checked_at_ms<=$2 AND r.failure_on_repair IS NULL
             ORDER BY r.checked_at_ms,r.created_at_ms LIMIT 1 FOR UPDATE OF r SKIP LOCKED",
        )
        .bind(project)
        .bind(now.saturating_sub(limits.github_poll_interval_ms as i64))
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(Json(repair)) = &repair {
            sqlx::query("UPDATE delivery_repairs SET checked_at_ms=$2 WHERE repair_task=$1")
                .bind(repair.repair_task)
                .bind(now)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        if let Some(Json(repair)) = repair {
            let result = self
                .advance_repair(host, repair, now, limits.check_log_bytes)
                .await;
            if let Err(error) = result {
                tracing::warn!(?error, "delivery repair will be rechecked");
            }
        }
        let sql = include_str!("delivery_repairs.sql").replace(
            "{same_binding}",
            &aq_delivery::binding_refs::refs_only_sql(
                "g.repository_id",
                "(l.execution_spec#>>'{source,repository_binding_generation}')::bigint",
                "(b.binding->>'repository_binding_generation')::bigint",
            ),
        );
        let direct: Vec<Json<Candidate>> = sqlx::query_scalar(&sql)
            .bind(project)
            .bind(now.saturating_sub(limits.github_poll_interval_ms as i64))
            .fetch_all(&self.pool)
            .await?;
        let rechecked: Vec<Json<Candidate>> = sqlx::query_scalar(
            "SELECT to_jsonb(candidate) FROM (
             SELECT r.original_task,r.original_result,a.attempt_id,r.project_id,r.repository_id,
                    r.repository_generation,r.pull_request,r.published_head AS failing_head,
                    r.failure_on_repair AS failure,(b.binding->>'graph_workspace_id')::uuid AS workspace_id
             FROM delivery_repairs r JOIN delivery_decisions d ON d.result_id=r.original_result
             JOIN profiled_result_heads h ON h.report_id=d.result_id
             JOIN execution_attempts a ON a.attempt_id=h.attempt_id AND a.holds_task
             JOIN project_execution_bindings b ON b.project_id=r.project_id
             WHERE ($1::uuid IS NULL OR r.project_id=$1)
               AND d.decision='held' AND r.finished AND r.failure_on_repair IS NOT NULL AND NOT r.escalated
               AND b.paused IS NULL AND b.deleted IS NULL AND b.binding->'enabled'='true'::jsonb
               AND NOT EXISTS (SELECT 1 FROM delivery_repairs next
                   WHERE next.repository_id=r.repository_id AND next.pull_request=r.pull_request
                     AND (next.failing_head=r.published_head OR NOT next.finished OR next.escalated))
             ORDER BY r.checked_at_ms LIMIT 32) candidate",
        ).bind(project).fetch_all(&self.pool).await?;
        for Json(candidate) in rechecked.into_iter().chain(direct) {
            sqlx::query(
                "UPDATE delivery_pull_requests SET repair_checked_at_ms=$4
                         WHERE task_id=$1 AND number=$2 AND checks_head=$3",
            )
            .bind(candidate.original_task)
            .bind(candidate.pull_request)
            .bind(&candidate.failing_head)
            .bind(now)
            .execute(&self.pool)
            .await?;
            if candidate.failure.is_test_failure() {
                match self
                    .reserve_repair(host, candidate, now, limits.repair_attempt_limit)
                    .await
                {
                    Ok(true) => break,
                    Ok(false) => {}
                    Err(error) => tracing::warn!(?error, "delivery repair reservation deferred"),
                }
            }
        }
        Ok(())
    }

    async fn reserve_repair(
        &self,
        host: &HostPorts,
        candidate: Candidate,
        now: i64,
        limit: u64,
    ) -> Result<bool> {
        let c = &candidate;
        let mut tx = self.tx().await?;
        let task = Task {
            project: c.project_id,
            task: c.original_task,
        };
        task.lock(&mut tx).await?;
        if !aq_playbook_domain::delivery_store::active_for_attempt(
            &mut tx,
            (self.namespace.namespace_id, self.namespace.generation),
            c.attempt_id,
        )
        .await?
            || !repair_allowed(
                &mut tx,
                task,
                c.original_result,
                c.pull_request,
                &c.failing_head,
            )
            .await?
        {
            return Ok(false);
        }
        let Some(target) = target(
            host,
            &mut tx,
            (c.project_id, c.repository_id, c.repository_generation),
        )
        .await?
        else {
            return Ok(false);
        };
        let Some(commands) = host.delivery_ops.commands().await else {
            return Ok(false);
        };
        let number = c.pull_request as u64;
        let Some(pr) = commands
            .repair_pr(&target, task.task, number)
            .await
            .map_err(|_| Error::Unknown)?
        else {
            return Ok(false);
        };
        if pr.pull_request.head_sha != c.failing_head {
            return Ok(false);
        }
        if c.failure.source == "pr_checks" {
            let Some(failure) = commands
                .repair_checks(
                    &target,
                    (number, &c.failing_head),
                    c.failure.required.as_deref(),
                    0,
                )
                .await
                .map_err(|_| Error::Unknown)?
            else {
                return Ok(false);
            };
            if failure.names != c.failure.names {
                return Ok(false);
            }
        }
        let attempts: Vec<(Uuid, String, bool, bool)> = sqlx::query_as(
            "SELECT repair_task,failing_head,finished,escalated FROM delivery_repairs
             WHERE repository_id=$1 AND pull_request=$2 ORDER BY created_at_ms DESC FOR UPDATE",
        )
        .bind(c.repository_id)
        .bind(c.pull_request)
        .fetch_all(&mut *tx)
        .await?;
        match next_action(&attempts, &c.failing_head, limit) {
            Next::Wait => return Ok(false),
            Next::Escalate(last) => {
                self.repair_decision(
                    host,
                    task,
                    last,
                    number,
                    "Automatic repair attempts exhausted.",
                )
                .await?;
                sqlx::query("UPDATE delivery_repairs SET escalated=TRUE WHERE repair_task=$1")
                    .bind(last)
                    .execute(&mut *tx)
                    .await?;
            }
            Next::Create => {
                let Some(node) = host.graph.node(c.workspace_id, task.task).await? else {
                    return Ok(false);
                };
                if !active(&node) {
                    return Ok(false);
                }
                let id = identity(c.repository_id, c.pull_request, &c.failing_head);
                let request = graph_request(id, c, &node, &c.failure.log);
                sqlx::query(
                    "INSERT INTO delivery_repairs(repair_task,original_task,original_result,project_id,
                         repository_id,repository_generation,pull_request,failing_head,failure,graph_request,created_at_ms)
                     VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11) ON CONFLICT DO NOTHING",
                ).bind(id).bind(task.task).bind(c.original_result).bind(c.project_id).bind(c.repository_id)
                    .bind(c.repository_generation).bind(c.pull_request).bind(&c.failing_head)
                    .bind(sqlx::types::Json(&c.failure)).bind(request).bind(now).execute(&mut *tx).await?;
            }
        }
        tx.commit().await?;
        Ok(true)
    }

    async fn advance_repair(
        &self,
        host: &HostPorts,
        repair: Repair,
        now: i64,
        log_bytes: u64,
    ) -> Result<()> {
        let task = Task {
            project: repair.project_id,
            task: repair.original_task,
        };
        let mut tx = self.tx().await?;
        task.lock(&mut tx).await?;
        let Json(repair): Json<Repair> = sqlx::query_scalar(
            "SELECT to_jsonb(r) FROM delivery_repairs r WHERE r.repair_task=$1 AND NOT r.escalated",
        )
        .bind(repair.repair_task)
        .fetch_one(&mut *tx)
        .await?;
        let r = &repair;
        let head = r.published_head.as_deref().unwrap_or(&r.failing_head);
        if !repair_allowed(&mut tx, task, r.original_result, r.pull_request, head).await? {
            return Ok(());
        }
        let Some(target) = target(
            host,
            &mut tx,
            (r.project_id, r.repository_id, r.repository_generation),
        )
        .await?
        else {
            return Ok(());
        };
        let Some(commands) = host.delivery_ops.commands().await else {
            return Ok(());
        };
        let number = r.pull_request as u64;
        let Some(pr) = commands
            .repair_pr(&target, task.task, number)
            .await
            .map_err(|_| Error::Unknown)?
        else {
            return Ok(());
        };
        let workspace: Uuid = sqlx::query_scalar(
            "SELECT (binding->>'graph_workspace_id')::uuid FROM project_execution_bindings WHERE project_id=$1",
        ).bind(r.project_id).fetch_one(&mut *tx).await?;
        let Some(node) = host.graph.node(workspace, task.task).await? else {
            return Ok(());
        };
        let pin = &r.graph_request["operations"][0]["metadata"]["aq:repair_content_revision"];
        let (Some(before), Some(current)) = (pin.as_u64(), node["content_revision"].as_u64())
        else {
            return Ok(());
        };
        // Graph checkpoints both endpoints exactly once when creating the blocks
        // edge. The recorded link accounts for that change, never a later edit.
        let after_link = before.checked_add(1) == Some(current);
        if !active(&node) || (r.linked && !after_link) {
            return Ok(());
        }
        if !r.linked {
            if pr.pull_request.head_sha != r.failing_head {
                return Ok(());
            }
            if current == before {
                let (status, _) = host
                    .graph
                    .mutate(workspace, r.graph_request.clone())
                    .await?;
                if !(200..300).contains(&status) {
                    return Err(Error::Conflict);
                }
            } else if !after_link
                || !host
                    .graph
                    .mutation_recorded(workspace, &r.graph_request)
                    .await?
            {
                // The server may have stopped after Graph committed the mutation.
                // A revision bump alone cannot stand in for its receipt.
                return Ok(());
            }
            sqlx::query("UPDATE delivery_repairs SET linked=TRUE WHERE repair_task=$1")
                .bind(r.repair_task)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            return Ok(());
        }
        if r.finished {
            if pr.pull_request.head_sha == head
                && let Some(failure) = commands
                    .repair_checks(
                        &target,
                        (number, head),
                        r.failure.required.as_deref(),
                        log_bytes,
                    )
                    .await
                    .map_err(|_| Error::Unknown)?
                && failure.is_test_failure()
            {
                sqlx::query(
                    "UPDATE delivery_repairs SET failure_on_repair=$2 WHERE repair_task=$1",
                )
                .bind(r.repair_task)
                .bind(sqlx::types::Json(failure))
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
            return Ok(());
        }
        if let Some(result) = r.repair_result {
            tx.commit().await?;
            if matches!(
                self.settlement.complete(result).await?,
                aq_playbook_domain::delivery_decisions::Settled::Completed
            ) {
                use aq_playbook_domain::delivery_decisions::{self, Decision};
                let mut tx = self.tx().await?;
                delivery_decisions::record(
                    &mut tx,
                    &Decision {
                        task: r.repair_task,
                        result,
                        decision: "completed",
                        reason: None,
                        detail: None,
                        update_from_main: None,
                    },
                    now,
                )
                .await?;
                sqlx::query("UPDATE delivery_repairs SET finished=TRUE WHERE repair_task=$1")
                    .bind(r.repair_task)
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await?;
            }
            return Ok(());
        }
        let reported: Option<(Uuid, Option<String>, bool)> = sqlx::query_as(
            "SELECT h.report_id,p.head,convert_from(report.report_bytes,'UTF8')::jsonb->>'outcome'='success'
             FROM execution_attempts a JOIN profiled_authority_hot ah USING(attempt_id)
             JOIN nodes n ON n.id=a.node_id AND n.revoked_at IS NULL
             JOIN profiled_result_heads h USING(attempt_id)
             JOIN profiled_result_reports report ON report.report_id=h.report_id
             LEFT JOIN delivery_pushed_results p ON p.report_id=h.report_id
                  AND p.attempt_id=a.attempt_id AND p.task_ref=$2
             WHERE a.task_id=$1 AND a.holds_task AND ah.state#>>'{stop,kind}'='stopped'
               AND ah.state->'revoked'='false'::jsonb AND ah.state->>'cancellation_id' IS NULL
             FOR UPDATE OF a",
        ).bind(r.repair_task).bind(delivery::task_branch(task.task)).fetch_optional(&mut *tx).await?;
        let Some((result, candidate, success)) = reported else {
            return Ok(());
        };
        let Some(candidate) = candidate.filter(|head| success && *head != r.failing_head) else {
            self.repair_decision(
                host,
                task,
                r.repair_task,
                number,
                "The repair ended without a successful push.",
            )
            .await?;
            sqlx::query("UPDATE delivery_repairs SET escalated=TRUE WHERE repair_task=$1")
                .bind(r.repair_task)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            return Ok(());
        };
        if pr.pull_request.head_sha != r.failing_head && pr.pull_request.head_sha != candidate {
            return Ok(());
        }
        self.publish_repair(
            &mut tx,
            (&commands, &target),
            r,
            result,
            &candidate,
            (&pr.pull_request.base_sha, now),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn repair_decision(
        &self,
        host: &HostPorts,
        task: Task,
        repair: Uuid,
        pr: u64,
        reason: &str,
    ) -> Result<()> {
        let state = &host.state;
        let policy =
            crate::notifications::policy::Policy::new(crate::notifications::api::service(state));
        let keep = "Keep delivery held".to_owned();
        let request = aq_notifications::escalation::OwnerEscalation {
            project_id: task.project,
            task_id: Some(task.task),
            task_title: None,
            decision_id: Uuid::new_v5(&repair, b"owner-decision"),
            revision: 1,
            decision: format!("{reason} Decide how to proceed with PR #{pr}."),
            choices: vec![
                keep.clone(),
                "Review the PR and resolve delivery manually".into(),
            ],
            recommended_choice: keep,
            rationale: None,
            resolved: false,
        };
        crate::owner_gates::escalate(state, &policy, request)
            .await
            .map_err(|_| Error::Unknown)?;
        Ok(())
    }

    async fn publish_repair(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        (commands, target): (&Delivery, &DeliveryTarget),
        repair: &Repair,
        result: Uuid,
        candidate: &str,
        (base, now): (&str, i64),
    ) -> Result<()> {
        let r = repair;
        let socket = self
            .host
            .as_deref()
            .and_then(|host| host.state.source_retention.as_ref())
            .map(|retention| &retention.config.git_socket)
            .ok_or(Error::Unknown)?;
        if !aq_delivery::main_sync::commit_contains(socket, &target.git, &r.failing_head, candidate)
            .await
            .map_err(|_| Error::Unknown)?
        {
            return Err(Error::Conflict);
        }
        let patch = aq_delivery::diff_patch::read(
            socket,
            aq_delivery::diff_patch::Repository {
                repository_id: r.repository_id,
                binding_generation: target.git.binding_generation,
            },
            aq_delivery::diff_patch::CommitRange {
                base: &r.failing_head,
                target: candidate,
            },
            aq_delivery::diff_patch::MAX_PATCH_BYTES,
        )
        .await
        .map_err(|_| Error::Unknown)?;
        let paths = delivery::repair::test_changes(&patch.bytes);
        if !paths.is_empty() {
            let message = format!(
                "AQ delivery repair {} at `{candidate}` changed possible test coverage. Review the removed, modified or skipped tests and CI in these paths.\n\n    {}",
                r.repair_task,
                paths.join("\n    "),
            );
            commands
                .flag_repair(target, r.pull_request as u64, r.repair_task, &message)
                .await
                .map_err(|_| Error::Unknown)?;
            let author = aq_task_comments::Author::System {
                component: "delivery-repair".into(),
            };
            for task_id in [r.original_task, r.repair_task] {
                let thread = aq_task_comments::Thread {
                    project_id: r.project_id,
                    task_id,
                };
                let at = chrono::DateTime::from_timestamp_millis(now).ok_or(Error::Invalid)?;
                aq_task_comments::add_in_tx(
                    tx,
                    Uuid::new_v5(&r.repair_task, task_id.as_bytes()),
                    thread,
                    &author,
                    &message,
                    at,
                )
                .await
                .map_err(|_| Error::Unknown)?;
            }
        }
        let publication = TaskOperation::new(
            Uuid::new_v5(&r.repair_task, b"publish"),
            target,
            r.original_task,
        );
        let delivery::Step::Done(answer) = commands
            .branch_publish(publication, Some(&r.failing_head), Some(candidate))
            .await
        else {
            return Err(Error::Unknown);
        };
        if answer.outcome != "published" || answer.output["head"] != candidate {
            return Err(Error::Conflict);
        }
        // Keep the original pushed result immutable. Delivery reads the new head
        // through the same recorded advance used for branch refreshes.
        let original: String =
            sqlx::query_scalar("SELECT head FROM delivery_pushed_results WHERE report_id=$1")
                .bind(r.original_result)
                .fetch_one(&mut **tx)
                .await?;
        sqlx::query(
            "INSERT INTO delivery_branch_refreshes(task_id,project_id,repository_id,result_head,from_head,base_head,
                    merged_head,repair_head,refreshes,queued_at_ms,seen_at_ms,requested_at_ms)
             VALUES($1,$2,$3,$4,$5,$6,$7,$7,1,$8,$8,$8)
             ON CONFLICT(task_id) DO UPDATE SET project_id=$2,repository_id=$3,result_head=$4,from_head=$5,
                base_head=$6,merged_head=$7,repair_head=$7,seen_at_ms=$8,requested_at_ms=$8",
        ).bind(r.original_task).bind(r.project_id).bind(r.repository_id).bind(original)
            .bind(&r.failing_head).bind(base).bind(candidate).bind(now).execute(&mut **tx).await?;
        sqlx::query(
            "UPDATE delivery_repairs SET repair_result=$2,published_head=$3 WHERE repair_task=$1",
        )
        .bind(r.repair_task)
        .bind(result)
        .bind(candidate)
        .execute(&mut **tx)
        .await?;
        sqlx::query(
            "UPDATE delivery_pull_requests SET checks_state='pending',checks_head=$3,
                checks_failed='[]'::jsonb,checks_log_head=NULL,checks_log_tail=NULL,updated_at_ms=$4
             WHERE task_id=$1 AND number=$2 AND state='open'",
        )
        .bind(r.original_task)
        .bind(r.pull_request)
        .bind(candidate)
        .bind(now)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }
}

fn active(node: &Value) -> bool {
    node["kind"] == "task"
        && node["deleted"] != true
        && node["retired"] != true
        && node["task_state"] == "active"
}

pub(super) async fn unfinished(db: &mut sqlx::PgConnection, result: Uuid) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM delivery_repairs WHERE original_result=$1 AND NOT finished)",
    )
    .bind(result)
    .fetch_one(db)
    .await?)
}

/// The repair published the original branch already. Replay only the
/// original publication and the recorded PR identity, then check normally.
pub(super) async fn replay(
    ops: &ServerDelivery,
    tx: &mut Transaction<'_, Postgres>,
    origin: &aq_playbook_domain::host10::ResultReady,
    command: &str,
) -> Result<Option<delivery::Completion>> {
    if !matches!(command, "branch.publish" | "pull_request.open") {
        return Ok(None);
    }
    if sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM delivery_repairs WHERE repair_task=$1)",
    )
    .bind(origin.task_id)
    .fetch_one(&mut **tx)
    .await?
    {
        return Ok(Some(delivery::Completion::refused("unreachable")));
    }
    let row: Option<(i64, Uuid, i64, String)> = sqlx::query_as(
        "SELECT r.pull_request,r.repository_id,r.repository_generation,p.head
         FROM delivery_repairs r JOIN delivery_pushed_results p ON p.report_id=r.original_result
         WHERE r.original_result=$1 AND r.original_task=$2 AND r.project_id=$3
           AND r.published_head IS NOT NULL
         ORDER BY r.created_at_ms DESC LIMIT 1",
    )
    .bind(origin.result_id)
    .bind(origin.task_id)
    .bind(origin.project_id)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((pr, repository, generation, original_head)) = row else {
        return Ok(None);
    };
    let generation = current_generation(tx, repository, generation).await?;
    let Some(target) = ops.target(origin.project_id).await?.filter(|t| {
        t.git.repository_id == repository && Some(t.git.binding_generation) == generation
    }) else {
        return Ok(Some(delivery::Completion::refused("unreachable")));
    };
    let completion = if command == "branch.publish" {
        delivery::Completion::new("published", json!({"head": original_head}))
    } else {
        let Some(commands) = ops.commands().await else {
            return Err(Error::Unknown);
        };
        let Some(existing) = commands
            .task_pull_request(&target, pr as u64)
            .await
            .map_err(|_| Error::Unknown)?
        else {
            return Ok(Some(delivery::Completion::refused("unreachable")));
        };
        if existing.pull_request.state == aq_delivery::PullRequestState::Closed
            || existing.pull_request.base_branch != target.default_branch
            || format!("refs/heads/{}", existing.head_branch)
                != delivery::task_branch(origin.task_id)
        {
            return Ok(Some(delivery::Completion::refused("unreachable")));
        }
        delivery::Completion::new(
            "opened",
            json!({"number":pr,"url":existing.pull_request.url}),
        )
    };
    Ok(Some(completion))
}

pub(crate) async fn original_task(
    state: &crate::AppState,
    project: Uuid,
    task: Uuid,
) -> std::result::Result<Option<Uuid>, crate::error::AppError> {
    if !supported(state) {
        return Ok(None);
    }
    sqlx::query_scalar(
        "SELECT original_task FROM delivery_repairs WHERE repair_task=$1 AND project_id=$2",
    )
    .bind(task)
    .bind(project)
    .fetch_optional(&state.store.pool)
    .await
    .map_err(crate::error::db)
}

/// P9: `task` is a repair task, whose grant leases another task's branch, and `node`'s
/// runtime registered under `boot` does not advertise `leased_branch_v1`.
pub(crate) async fn node_lacks_leased_branch(
    state: &crate::AppState,
    task: Uuid,
    (node, boot): (Uuid, Uuid),
) -> std::result::Result<bool, crate::error::AppError> {
    use crate::profiled_execution::git_grant::workspaces::extensions::LEASED_BRANCH;
    if !supported(state) {
        return Ok(false);
    }
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM delivery_repairs WHERE repair_task=$1)
            AND NOT COALESCE((SELECT state#>'{native,request,capabilities}'
                 @> jsonb_build_array(jsonb_build_object('id',$4::text,'version',1))
               FROM execution_nodes WHERE node_id=$2 AND state#>>'{identity,boot_id}'=$3::text),false)",
    )
    .bind(task)
    .bind(node)
    .bind(boot)
    .bind(LEASED_BRANCH)
    .fetch_one(&state.store.pool)
    .await
    .map_err(crate::error::db)
}

/// Only the stored repair task can acquire the original task's branch lease.
pub(crate) async fn grant(
    state: &crate::AppState,
    source: &aq_admission::SourceAdmission,
    task: Uuid,
    git: &delivery::SocketGit,
) -> std::result::Result<Option<aq_delivery::git_grant::GitGrant>, crate::error::AppError> {
    use crate::error::{AppError, db};
    if !supported(state) {
        return Ok(None);
    }
    let Some(Json(r)) = sqlx::query_scalar::<_, Json<Repair>>(
        "SELECT to_jsonb(r) FROM delivery_repairs r WHERE repair_task=$1",
    )
    .bind(task)
    .fetch_optional(&state.store.pool)
    .await
    .map_err(db)?
    else {
        return Ok(None);
    };
    let conflict = || {
        AppError::Conflict("delivery repair is paused or its starting revision has changed".into())
    };
    let original = Task {
        project: r.project_id,
        task: r.original_task,
    };
    let mut tx = state.store.pool.begin().await.map_err(db)?;
    original.lock(&mut tx).await.map_err(db)?;
    let available: bool = sqlx::query_scalar(
        "SELECT linked AND NOT escalated AND repair_result IS NULL FROM delivery_repairs WHERE repair_task=$1",
    ).bind(task).fetch_one(&mut *tx).await.map_err(db)?;
    let recorded = current_generation(&mut tx, r.repository_id, r.repository_generation)
        .await
        .map_err(db)?;
    let launched = aq_delivery::binding_refs::current(
        &mut *tx,
        source.repository_id,
        source.repository_binding_generation,
    )
    .await
    .map_err(db)?;
    if !available
        || source.project_id != r.project_id
        || source.repository_id != r.repository_id
        || Some(launched) != recorded
        || !repair_allowed(
            &mut tx,
            original,
            r.original_result,
            r.pull_request,
            &r.failing_head,
        )
        .await
        .map_err(|_| conflict())?
    {
        return Err(conflict());
    }
    let ops = ServerDelivery::new(state.clone());
    let target = ops
        .target(r.project_id)
        .await
        .map_err(|_| conflict())?
        .ok_or_else(conflict)?;
    if target.git.repository_id != r.repository_id || target.git.binding_generation != launched {
        return Err(conflict());
    }
    let commands = ops.commands().await.ok_or_else(conflict)?;
    if commands
        .repair_pr(&target, r.original_task, r.pull_request as u64)
        .await
        .map_err(|_| conflict())?
        .is_none_or(|pr| pr.pull_request.head_sha != r.failing_head)
    {
        return Err(conflict());
    }
    let reference = delivery::task_branch(r.original_task);
    let central = git
        .show_ref(&target.git, &reference)
        .await
        .map_err(|_| conflict())?
        .ok_or_else(conflict)?;
    if central != r.failing_head {
        let socket = state
            .config
            .delivery
            .as_ref()
            .and_then(|config| config.git_http_socket.as_deref())
            .ok_or_else(conflict)?;
        let limits = aq_role_settings::delivery_limits(&state.store.pool)
            .await
            .map_err(|_| conflict())?
            .0;
        commands
            .stage_repair_head(
                TaskOperation::new(Uuid::new_v5(&task, b"stage"), &target, r.original_task),
                socket,
                (&central, &r.failing_head),
                &limits,
            )
            .await
            .map_err(|_| conflict())?;
        if git
            .show_ref(&target.git, &reference)
            .await
            .map_err(|_| conflict())?
            .as_deref()
            != Some(&r.failing_head)
        {
            return Err(conflict());
        }
    }
    tx.commit().await.map_err(db)?;
    Ok(Some(aq_delivery::git_grant::GitGrant {
        endpoint: aq_delivery::git_grant::endpoint(r.repository_id),
        repository_id: r.repository_id,
        base: source.resolved_object.hex.clone(),
        task_ref: reference,
        lease: Some(r.failing_head),
        update_from_main: true,
    }))
}

async fn target(
    host: &HostPorts,
    tx: &mut Transaction<'_, Postgres>,
    (project, repository, generation): (Uuid, Uuid, i64),
) -> Result<Option<DeliveryTarget>> {
    let generation = current_generation(tx, repository, generation).await?;
    Ok(host.delivery_ops.target(project).await?.filter(|t| {
        t.git.repository_id == repository && Some(t.git.binding_generation) == generation
    }))
}

/// The generation the recorded `generation` stands for now (`binding_refs`).
async fn current_generation(
    tx: &mut Transaction<'_, Postgres>,
    repository: Uuid,
    generation: i64,
) -> sqlx::Result<Option<u64>> {
    let Ok(generation) = u64::try_from(generation) else {
        return Ok(None);
    };
    aq_delivery::binding_refs::current(&mut **tx, repository, generation)
        .await
        .map(Some)
}

async fn repair_allowed(
    tx: &mut Transaction<'_, Postgres>,
    task: Task,
    result: Uuid,
    number: i64,
    head: &str,
) -> Result<bool> {
    aq_delivery::pull_request_interventions::lock(tx, task.project, number as u64).await?;
    let enabled: Option<bool> = sqlx::query_scalar(
        "SELECT paused IS NULL AND deleted IS NULL AND binding->'enabled'='true'::jsonb
         FROM project_execution_bindings WHERE project_id=$1 FOR SHARE",
    )
    .bind(task.project)
    .fetch_optional(&mut **tx)
    .await?;
    if enabled != Some(true)
        || aq_delivery::pull_request_interventions::enqueue_blocked(tx, task.project, number as u64, task.task, None).await?
        || !sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (
            SELECT 1 FROM delivery_decisions d JOIN profiled_result_heads h ON h.report_id=d.result_id
            JOIN execution_attempts a ON a.attempt_id=h.attempt_id AND a.holds_task
            JOIN nodes n ON n.id=a.node_id AND n.revoked_at IS NULL
            JOIN profiled_authority_hot ah ON ah.attempt_id=a.attempt_id
            WHERE d.result_id=$1 AND d.task_id=$2 AND d.decision='held'
              AND ah.state->'revoked'='false'::jsonb AND ah.state->>'cancellation_id' IS NULL
              AND NOT EXISTS (SELECT 1 FROM profiled_stopped_dispositions s WHERE s.attempt_id=a.attempt_id)
            FOR UPDATE OF a
        ) AND NOT EXISTS (SELECT 1 FROM task_holds_current h WHERE h.task_id=$2
                          AND h.reason NOT IN ('returns_exhausted','delivery_policy_held','delivery_result_held'))
          AND NOT EXISTS (SELECT 1 FROM playbook_host_operations o WHERE o.subject_id=$2::uuid::text
                          AND o.status='running' AND o.command_name='pull_request.merge')",
    ).bind(result).bind(task.task).fetch_one(&mut **tx).await?
    {
        return Ok(false);
    }
    let revision = Revision {
        result_id: Some(result),
        pull_request: Some(number),
        published_head: Some(head.into()),
    };
    let (publish_blocked, _) = task.gate(tx, &revision, false).await?;
    let queue_paused: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM delivery_admission_active_holds h
           WHERE h.project_id=$1 AND h.task_id=$2 AND h.mode='queue'
             AND NOT EXISTS(SELECT 1 FROM delivery_admission_releases r WHERE r.hold_id=h.hold_id
                           AND r.result_id=$3 AND r.pull_request=$4))",
    )
    .bind(task.project)
    .bind(task.task)
    .bind(result)
    .bind(number)
    .fetch_one(&mut **tx)
    .await?;
    Ok(!publish_blocked && !queue_paused)
}

#[derive(Debug, PartialEq, Eq)]
enum Next {
    Wait,
    Create,
    Escalate(Uuid),
}

fn next_action(attempts: &[(Uuid, String, bool, bool)], head: &str, limit: u64) -> Next {
    if attempts
        .iter()
        .any(|(_, failed, finished, escalated)| failed == head || !finished || *escalated)
    {
        Next::Wait
    } else if attempts.len() as u64 >= limit
        && let Some((last, _, _, _)) = attempts.first()
    {
        Next::Escalate(*last)
    } else {
        Next::Create
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repair_task_and_dependency_fit_the_graph_mutation_contract() {
        let id = Uuid::new_v4();
        let candidate = Candidate {
            original_task: Uuid::new_v4(),
            original_result: Uuid::new_v4(),
            attempt_id: Uuid::new_v4(),
            project_id: Uuid::new_v4(),
            workspace_id: Uuid::new_v4(),
            repository_id: Uuid::new_v4(),
            repository_generation: 1,
            pull_request: 7,
            failing_head: "a".repeat(40),
            failure: Failure {
                source: "pr_checks".into(),
                names: vec!["tests".into()],
                log: "FAIL [0.005s] tests::policy".into(),
                required: None,
            },
        };
        let node = json!({"body":"Keep the existing behavior.","content_revision":1});
        let request = graph_request(id, &candidate, &node, &candidate.failure.log);
        assert!(crate::agent_access::settlement_request_valid(&request));
    }

    #[test]
    fn one_repair_per_failing_head_and_exhaustion_stops_repairing() {
        let first = Uuid::from_u128(1);
        let second = Uuid::from_u128(2);
        assert_eq!(next_action(&[], "a", 2), Next::Create);
        assert_eq!(
            next_action(&[(first, "a".into(), false, false)], "b", 2),
            Next::Wait
        );
        assert_eq!(
            next_action(&[(first, "a".into(), true, false)], "a", 2),
            Next::Wait
        );
        assert_eq!(
            next_action(&[(first, "a".into(), true, false)], "b", 2),
            Next::Create
        );
        let mut attempts = [
            (second, "b".into(), true, false),
            (first, "a".into(), true, false),
        ];
        assert_eq!(next_action(&attempts, "c", 2), Next::Escalate(second));
        assert_eq!(next_action(&attempts, "c", 3), Next::Create);
        attempts[0].3 = true;
        assert_eq!(next_action(&attempts, "c", 3), Next::Wait);
    }
}
