//! Snapshot the facts named by mail through the supervisor's own read authority.
use super::*;
use std::collections::BTreeSet;

fn named_ids(body: &str) -> Vec<Uuid> {
    let mut seen = BTreeSet::new();
    body.split(|c: char| !c.is_ascii_hexdigit() && c != '-')
        .filter_map(|word| Uuid::parse_str(word).ok())
        .filter(|id| !id.is_nil() && seen.insert(*id))
        .take(32)
        .collect()
}

fn work_request(project: Uuid, task: Uuid) -> Vec<u8> {
    serde_json::to_vec(&json!({"params":{"project_id":project,"task_id":task}}))
        .expect("serialize task work request")
}

pub(super) fn project_work(project: Uuid, work: &Value, latest: Value) -> Value {
    let reasons = work["readiness"]["reasons"]
        .as_array()
        .into_iter()
        .flatten()
        .chain(work["delivery_holds"].as_array().into_iter().flatten())
        .map(|reason| {
            json!({"code":reason["code"], "hold_reason":reason["hold_reason"],
                "wake_condition":reason["wake_condition"]})
        })
        .collect::<Vec<_>>();
    let mut snapshot = json!({"project_id":project,"task_id":work["task_id"],
        "task_state":work["task_state"],"version":work["version"],
        "readiness":work["readiness"]["state"],"holds":reasons,
        "latest":latest});
    // A delivery hold masks dependency progress. Keep this bounded even for a
    // large fan-in. Graph's counts include prerequisites outside our scope.
    let readiness = &work["readiness"];
    if readiness["state"] == "held"
        && let Some(blockers) = readiness["blockers"].as_array()
    {
        let mut open = blockers.iter().filter(|b| b["satisfied"] != true);
        let counts = readiness.get("blocker_counts").cloned().unwrap_or_else(|| {
            let pending = open.clone().count();
            json!({"total":blockers.len().to_string(),"unsatisfied":pending.to_string()})
        });
        snapshot["prerequisites"] = json!({
            "coverage_complete":readiness["complete"] == true,
            "total":counts["total"],"unsatisfied":counts["unsatisfied"],
            "first_visible_pending_id":open.next().map(|b| &b["id"]),
            "hierarchy_pending":readiness.get("hierarchy").is_some(),
        });
    }
    if let Some(extension) = work.get("hold_extension") {
        snapshot["hold_extension"] = extension.clone();
    }
    snapshot
}

pub(super) fn add_context(
    page: &mut mail_inbox::Page,
    index: usize,
    context: Value,
    remaining: &mut usize,
) {
    let previous = page.messages[index].get("task_context").cloned();
    let cost = terminal_json(&context).len() + if previous.is_some() { 1 } else { 2 };
    if cost > *remaining {
        return;
    }
    let mut items = previous.clone().unwrap_or_else(|| json!([]));
    items.as_array_mut().expect("context array").push(context);
    page.messages[index]["task_context"] = items;
    // Keep space for the mail body as well as the continuation envelope.
    if inline_input(Uuid::nil(), page, 0).len() + 256 > INLINE_BODY_BYTES {
        if let Some(previous) = previous {
            page.messages[index]["task_context"] = previous;
        } else {
            page.messages[index]
                .as_object_mut()
                .unwrap()
                .remove("task_context");
        }
    } else {
        *remaining -= cost;
    }
}

impl Controller {
    pub(super) async fn add_task_context(
        &self,
        page: &mut mail_inbox::Page,
        limits: &SupervisorLimits,
    ) -> Result<()> {
        let mut remaining = limits.wake_task_context_max_bytes as usize;
        let token = zeroize::Zeroizing::new(crate::config::protected_read(
            &self.config.root.join("session/supervisor.credential"),
            65536,
        )?);
        let origin = crate::tool::origin(&self.config.server_origin)?;
        let own_project: Option<Uuid> = sqlx::query_scalar(
            "SELECT project_id FROM supervisor_conversation_ids WHERE conversation_id=$1",
        )
        .bind(self.config.conversation_id)
        .fetch_one(&self.pool)
        .await?;
        let mut seen = BTreeSet::new();
        for index in 0..page.messages.len() {
            let ids = named_ids(page.messages[index]["body"].as_str().unwrap_or_default());
            for task in ids {
                if remaining < 256 || !seen.insert(task) {
                    continue;
                }
                // Resolve task IDs only, not arbitrary UUIDs such as report IDs.
                let project: Option<Uuid> = sqlx::query_scalar(
                    "SELECT (l.execution_spec#>>'{lifecycle,project_id}')::uuid \
                     FROM execution_attempts a JOIN profiled_launches l USING(attempt_id) \
                     WHERE a.task_id=$1 ORDER BY \
                     COALESCE((a.state#>>'{offer,binding,assignment_generation}')::bigint, \
                     (a.state#>>'{offer,attempt,generation}')::bigint) DESC NULLS LAST LIMIT 1",
                )
                .bind(task)
                .fetch_optional(&self.pool)
                .await?
                .flatten();
                let Some(project) = own_project.or(project) else {
                    continue;
                };
                let request = work_request(project, task);
                // Scope/refusal checks are identical to an explicit task.work call.
                let Ok((reply, true)) =
                    crate::tool::execute_at(&origin, &token, "task.work", None, &request).await
                else {
                    continue;
                };
                let work = &reply["data"];
                if work["task_id"] != json!(task) {
                    continue;
                }
                let latest: Option<Value> = sqlx::query_scalar(
                    "SELECT jsonb_build_object('attempt_id',a.attempt_id, \
                     'attempt_state',COALESCE(h.state->>'status',a.state->>'status'), \
                     'result_id',r.report_id,'result_state',CASE WHEN r.report_id IS NOT NULL \
                     THEN COALESCE(s.disposition,'retained') END, \
                     'delivery_state',d.decision,'delivery_reason',d.reason, \
                     'pull_request_state',p.state,'checks_state',p.checks_state) \
                     FROM execution_attempts a JOIN profiled_launches l USING(attempt_id) \
                     LEFT JOIN profiled_authority_hot h USING(attempt_id) \
                     LEFT JOIN profiled_result_heads r USING(attempt_id) \
                     LEFT JOIN profiled_auto_settlements s ON s.report_id=r.report_id \
                     LEFT JOIN delivery_decisions d ON d.result_id=r.report_id \
                     LEFT JOIN delivery_pull_requests p ON p.task_id=a.task_id \
                     WHERE a.task_id=$1 AND l.execution_spec#>>'{lifecycle,project_id}'=$2 ORDER BY \
                     COALESCE((a.state#>>'{offer,binding,assignment_generation}')::bigint, \
                     (a.state#>>'{offer,attempt,generation}')::bigint) DESC NULLS LAST LIMIT 1",
                ).bind(task).bind(project.to_string()).fetch_optional(&self.pool).await?;
                let context = project_work(project, work, latest.unwrap_or(Value::Null));
                add_context(page, index, context, &mut remaining);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_read_uses_the_registered_command_envelope() {
        let project = Uuid::from_u128(1);
        let task = Uuid::from_u128(2);
        let request: aq_command_registry::CommandRequest =
            serde_json::from_slice(&work_request(project, task)).unwrap();
        let registry = aq_server::commands::registry();
        let command = registry.get("task.work").unwrap();
        assert!(
            command
                .route(aq_command_registry::Principal::Supervisor)
                .is_some()
        );
        let forwarded = command
            .forward(command.owner.as_ref().unwrap(), &request, None)
            .unwrap();
        assert_eq!(
            forwarded.uri,
            format!("/api/human/projects/{project}/tasks/{task}/work")
        );
        assert_eq!(request.params["project_id"], json!(project));
        assert_eq!(request.params["task_id"], json!(task));
    }

    #[test]
    fn named_tasks_are_deduplicated_and_bounded() {
        let id = Uuid::from_u128(1);
        assert_eq!(named_ids(&format!("task {id}, ({id})")), vec![id]);
        let many = (1..100)
            .map(|n| Uuid::from_u128(n).to_string())
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(named_ids(&many).len(), 32);
    }
}
