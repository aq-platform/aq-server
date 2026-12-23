//! Host catalog 2.15.0's self-healing commands (task 3924b7cf):
//! `server.deploy`, `worker.rollout.start`, `worker.slot.release`,
//! `worker.slot.recover` and `owner.escalate`.
//!
//! Each is the supervisor command of the same purpose, run for a sealed
//! playbook: the grant must name the command's capability, the owner must
//! have turned its Setting on (`global.supervisor_limits.playbook_*`, off by
//! default and owner-write only), and the namespace's owner must still be an
//! owner. The effect then runs as that owner through the same server code as
//! the owner's request, so every check of that command still applies (for a
//! deploy or rollout also `server_deploy_enabled`). Each answers at once.
//!
//! The effect row is the audit receipt: it commits after the effect with the
//! answer, under the intent's stable operation id, which is also the server
//! operation's, rollout's or worker job's id. The effect is idempotent by that
//! id, so a dispatch that lost its answer runs it again and gets the same one.
use super::*;
use aq_playbook_host::{
    OWNER_ESCALATE, SERVER_DEPLOY, WORKER_ROLLOUT_START, WORKER_SLOT_RECOVER, WORKER_SLOT_RELEASE,
};
use aq_role_settings::supervisor::SupervisorLimits;

/// The longest `detail` a refusal carries (the catalog's bound).
const DETAIL_BYTES: usize = 1024;

fn requested(operation: Uuid) -> HostResult {
    host_result("requested", json!({"operation_id": operation.to_string()}))
}

fn refused(reason: &str, detail: &str) -> HostResult {
    let mut end = detail.len().min(DETAIL_BYTES);
    while !detail.is_char_boundary(end) {
        end -= 1;
    }
    host_result(
        "refused",
        json!({"reason": reason, "detail": &detail[..end]}),
    )
}

/// The owner Setting `name` needs, by its field in `supervisor_limits`.
pub(crate) fn setting(name: &str) -> Option<&'static str> {
    Some(match name {
        SERVER_DEPLOY => "playbook_server_deploy_enabled",
        WORKER_ROLLOUT_START => "playbook_worker_rollout_enabled",
        WORKER_SLOT_RELEASE => "playbook_slot_release_enabled",
        WORKER_SLOT_RECOVER => "playbook_slot_recover_enabled",
        OWNER_ESCALATE => "playbook_owner_escalate_enabled",
        _ => return None,
    })
}

/// Whether the owner turned on the Setting `name` needs.
fn enabled(limits: &SupervisorLimits, name: &str) -> bool {
    1 == match name {
        SERVER_DEPLOY => limits.playbook_server_deploy_enabled,
        WORKER_ROLLOUT_START => limits.playbook_worker_rollout_enabled,
        WORKER_SLOT_RELEASE => limits.playbook_slot_release_enabled,
        WORKER_SLOT_RECOVER => limits.playbook_slot_recover_enabled,
        OWNER_ESCALATE => limits.playbook_owner_escalate_enabled,
        _ => 0,
    }
}

fn id(input: &Value, field: &str) -> Option<Uuid> {
    input[field]
        .as_str()
        .and_then(|id| Uuid::parse_str(id).ok())
        .filter(|id| !id.is_nil())
}

fn slot(input: &Value) -> Option<u32> {
    input["slot"]
        .as_u64()
        .and_then(|slot| u32::try_from(slot).ok())
        .filter(|slot| (1..=1024).contains(slot))
}

fn server_answer(answer: crate::server_control::PlaybookAnswer) -> HostResult {
    match answer {
        crate::server_control::PlaybookAnswer::Requested(operation) => requested(operation),
        crate::server_control::PlaybookAnswer::Refused(reason, detail) => refused(reason, &detail),
    }
}

/// The owner route's refusal as the catalog's reason.
fn worker_answer(result: aq_manual_sessions::Result<Uuid>) -> Result<HostResult> {
    use axum::http::StatusCode;
    match result {
        Ok(operation) => Ok(requested(operation)),
        Err(aq_manual_sessions::Error(status, message)) => match status {
            StatusCode::BAD_REQUEST => Ok(refused("invalid_request", message)),
            StatusCode::FORBIDDEN | StatusCode::NOT_FOUND => Ok(refused("unknown_node", message)),
            StatusCode::CONFLICT => Ok(refused("conflict", message)),
            _ => Err(Error::Unknown),
        },
    }
}

impl Service {
    /// Dispatches one self-healing command. A replay answers what was
    /// retained before anything is read or requested.
    pub(super) async fn self_healing_command(
        &self,
        owner: &RuntimeOwner,
        command: HostIntent<'_>,
    ) -> Result<HostResult> {
        let (tx, stage, _) = self.begin(Some(owner), command).await?;
        match stage.ok_or(Error::Unknown)? {
            Stage::Retained(result) => {
                tx.commit().await?;
                return Ok(result);
            }
            Stage::Pending(_) => return Err(Error::Unknown),
            Stage::Fresh => drop(tx),
        }
        let answer = self.self_healing_effect(command.intent).await?;
        let (tx, stage, identity) = self.begin(Some(owner), command).await?;
        match stage.ok_or(Error::Unknown)? {
            Stage::Retained(result) => {
                tx.commit().await?;
                Ok(result)
            }
            Stage::Pending(_) => Err(Error::Unknown),
            Stage::Fresh => {
                self.settle_fresh(tx, command.retained(&identity), answer)
                    .await
            }
        }
    }

    /// Checks the owner Setting and the owner, then runs the effect.
    async fn self_healing_effect(&self, intent: &Intent) -> Result<HostResult> {
        let name = intent.command.name.as_str();
        let state = &self.ports()?.state;
        let (limits, _) = aq_role_settings::supervisor_limits(&self.pool)
            .await
            .map_err(|_| Error::Unknown)?;
        if !enabled(&limits, name) {
            let setting = setting(name).ok_or(Error::Invalid)?;
            let detail = format!("the owner Setting global.supervisor_limits.{setting} is off");
            return Ok(refused("disabled", &detail));
        }
        let actor = self.namespace.owner_user_id;
        let mut tx = self.tx().await?;
        Self::owner(&mut tx, actor).await?;
        tx.commit().await?;
        let operation = self.operation(intent)?;
        let input = &intent.input;
        let invalid = |what: &str| Ok(refused("invalid_request", &format!("{what} is not valid")));
        match name {
            SERVER_DEPLOY => {
                let (commit, reason) = (text(input, "commit")?, text(input, "reason")?);
                let answer = crate::server_control::playbook_deploy(
                    state,
                    actor,
                    operation,
                    commit.to_owned(),
                    reason.to_owned(),
                )
                .await
                .map_err(|_| Error::Unknown)?;
                Ok(server_answer(answer))
            }
            WORKER_ROLLOUT_START => {
                let Some(canary) = id(input, "canary_node") else {
                    return invalid("canary_node");
                };
                let (revision, reason) = (text(input, "revision")?, text(input, "reason")?);
                let answer = crate::server_control::playbook_rollout(
                    state,
                    actor,
                    operation,
                    canary,
                    revision.to_owned(),
                    reason.to_owned(),
                )
                .await
                .map_err(|_| Error::Unknown)?;
                Ok(server_answer(answer))
            }
            WORKER_SLOT_RELEASE | WORKER_SLOT_RECOVER => {
                let (Some(node), Some(slot)) = (id(input, "node"), slot(input)) else {
                    return invalid("node or slot");
                };
                let job = match name {
                    WORKER_SLOT_RELEASE => aq_manual_sessions::WorkerJob::SlotRelease { slot },
                    _ => match id(input, "archive_id") {
                        Some(archive_id) => {
                            aq_manual_sessions::WorkerJob::SlotRecover { slot, archive_id }
                        }
                        None => return invalid("archive_id"),
                    },
                };
                worker_answer(
                    aq_manual_sessions::order_worker_job(&self.pool, actor, node, operation, job)
                        .await,
                )
            }
            OWNER_ESCALATE => self.owner_escalate(state, input).await,
            _ => Err(Error::Invalid),
        }
    }

    /// `owner.escalate`: the global supervisor's `supervisor.owner_escalate`.
    async fn owner_escalate(&self, state: &crate::AppState, input: &Value) -> Result<HostResult> {
        use crate::notifications::Error as Refusal;
        let (Some(project), Some(decision_id)) = (id(input, "project"), id(input, "decision_id"))
        else {
            return Ok(refused(
                "invalid_request",
                "project or decision_id is not valid",
            ));
        };
        let task = match &input["task"] {
            Value::Null => None,
            _ => match id(input, "task") {
                Some(task) => Some(task),
                None => return Ok(refused("invalid_request", "task is not valid")),
            },
        };
        let revision = input["revision"].as_u64().ok_or(Error::Invalid)?;
        let choices = input["choices"]
            .as_array()
            .ok_or(Error::Invalid)?
            .iter()
            .map(|choice| choice.as_str().map(str::to_owned).ok_or(Error::Invalid))
            .collect::<Result<Vec<_>>>()?;
        let request = aq_notifications::escalation::OwnerEscalation {
            project_id: project,
            task_id: task,
            task_title: None,
            decision_id,
            revision,
            decision: text(input, "decision")?.to_owned(),
            choices,
            recommended_choice: text(input, "recommended_choice")?.to_owned(),
            rationale: input["rationale"].as_str().map(str::to_owned),
            resolved: false,
        };
        if request.choices.len() < 2 {
            return Ok(refused(
                "invalid_request",
                "at least two choices are needed",
            ));
        }
        let policy =
            crate::notifications::policy::Policy::new(crate::notifications::api::service(state));
        match crate::owner_gates::escalate(state, &policy, request).await {
            Ok(_) => Ok(host_result(
                "escalated",
                json!({"decision_id": decision_id.to_string(), "revision": revision}),
            )),
            Err(Refusal::Invalid) => Ok(refused(
                "invalid_request",
                "the decision, choices or recommendation are not valid",
            )),
            Err(Refusal::Conflict | Refusal::NotFound | Refusal::Forbidden) => Ok(refused(
                "conflict",
                "the decision belongs to another project, task or revision",
            )),
            Err(Refusal::Overloaded | Refusal::DispatcherFenced) => Ok(refused(
                "unavailable",
                "owner notifications cannot take the escalation now",
            )),
            Err(Refusal::Unavailable) => Err(Error::Unknown),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_command_has_an_owner_setting_that_is_off_by_default() {
        let limits = SupervisorLimits::default();
        let fields = serde_json::to_value(&limits).unwrap();
        for name in aq_playbook_host::SELF_HEALING_COMMANDS {
            let setting = setting(name).unwrap();
            assert_eq!(fields[setting], 0, "{name}");
            assert!(!enabled(&limits, name), "{name}");
            let mut on = fields.clone();
            on[setting] = 1.into();
            let on: SupervisorLimits = serde_json::from_value(on).unwrap();
            assert!(enabled(&on, name), "{name}");
            // Each Setting turns on exactly its own command.
            for other in aq_playbook_host::SELF_HEALING_COMMANDS {
                assert_eq!(enabled(&on, other), other == name, "{name} {other}");
            }
            assert!(
                aq_settings::OWNER_WRITE_KEYS
                    .contains(&format!("global.supervisor_limits.{setting}").as_str()),
                "{setting} is owner-write"
            );
        }
        assert_eq!(setting("work.read"), None);
    }

    #[test]
    fn a_refusal_detail_is_bounded_on_a_character_boundary() {
        let long = "é".repeat(DETAIL_BYTES);
        let answer = refused("conflict", &long);
        let detail = answer.output["detail"].as_str().unwrap();
        assert!(detail.len() <= DETAIL_BYTES && detail.len() >= DETAIL_BYTES - 1);
        let contract = &aq_playbook_host::catalog_2_15().commands[SERVER_DEPLOY];
        assert!(
            contract.outcomes["refused"]
                .validate(&answer.output)
                .is_ok()
        );
        assert!(
            contract.outcomes["requested"]
                .validate(&requested(Uuid::new_v4()).output)
                .is_ok()
        );
    }
}
