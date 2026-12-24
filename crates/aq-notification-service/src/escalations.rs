//! Owner-required supervisor escalations (`supervisor.owner_escalate`). The
//! global supervisor names a decision that only the owner can make; AQ records
//! one durable notification episode per exact decision revision, and the
//! notification store delivers it to the project's Discord route with the same
//! retry, rate-limit and restart recovery as every other notification. The
//! answers expose a missing route and failed or uncertain deliveries, and keep
//! the Discord message ID that a reply refers to. Transport acceptance is
//! never an owner answer or approval.
use super::{Error, Result, policy::Policy};
use aq_notifications::{
    escalation::{Context, OwnerEscalation},
    policy::Kind,
};
use serde_json::{Value, json};
use sqlx::Row;
use uuid::Uuid;

/// Whether an owner notification of `project` can leave AQ: `configured`
/// (an enabled route to an available destination), `destination_unavailable`
/// (a route whose protected endpoint is missing or disabled) or `missing`.
async fn route_state(policy: &Policy, project: Uuid, workspace: Uuid) -> Result<&'static str> {
    let row = sqlx::query("SELECT count(*) FILTER (WHERE r.enabled) AS enabled,count(*) FILTER (WHERE r.enabled AND d.available AND NOT d.disabled) AS usable FROM notification_routes r JOIN users u ON u.id=r.recipient_user_id AND u.role='owner' LEFT JOIN notification_destinations d ON d.endpoint_key=r.endpoint_key AND d.endpoint_revision=r.endpoint_revision WHERE r.project_id=$1 AND r.workspace_id=$2")
        .bind(project).bind(workspace).fetch_one(&policy.service().pool).await?;
    Ok(
        match (row.get::<i64, _>("enabled"), row.get::<i64, _>("usable")) {
            (_, usable) if usable > 0 => "configured",
            (enabled, _) if enabled > 0 => "destination_unavailable",
            _ => "missing",
        },
    )
}

/// One delivery as the supervisor needs it, and the overall state: `accepted`
/// when any route's transport accepted, else `failed`, `unknown`, `pending`,
/// or `not_routed` when no delivery exists.
fn deliveries(inspected: &Value) -> (Vec<Value>, &'static str) {
    let mut items = Vec::new();
    let mut states = Vec::new();
    for item in inspected["deliveries"].as_array().into_iter().flatten() {
        let status = &item["status"];
        let state = match status["kind"].as_str().unwrap_or_default() {
            "accepted_by_transport" => "accepted",
            "permanently_failed" | "suppressed" => "failed",
            "delivery_unknown" => "unknown",
            _ => "pending",
        };
        states.push(state);
        items.push(json!({
            "delivery_id": item["delivery_id"],
            "route_id": item["route_id"],
            "state": state,
            "status": status,
            "attempts": item["attempts"],
            "transport_message_id": status.get("message_id"),
        }));
    }
    let overall = ["accepted", "failed", "unknown", "pending"]
        .into_iter()
        .find(|s| states.contains(s))
        .unwrap_or("not_routed");
    (items, overall)
}

async fn owner_id(policy: &Policy) -> Result<Uuid> {
    sqlx::query_scalar("SELECT id FROM users WHERE role='owner' ORDER BY created_at,id LIMIT 1")
        .fetch_optional(&policy.service().pool)
        .await?
        .ok_or(Error::NotFound)
}

/// The interactive Discord prompt of an escalation bound to an actual AQ
/// decision: `sent` with the message a reply refers to, `failed` after an
/// unsuccessful delivery, else `pending`. Null for a notification-only one.
async fn interactive(policy: &Policy, decision: Uuid, revision: u64) -> Result<Value> {
    let revision = i64::try_from(revision).map_err(|_| Error::Invalid)?;
    let row = sqlx::query("SELECT EXISTS(SELECT 1 FROM owner_decision_escalations WHERE decision_id=$1 AND revision=$2) AS bound,(SELECT min(message_id) FROM owner_gate_discord_prompts WHERE decision_id=$1 AND revision=$2) AS message_id,(SELECT failures FROM owner_decision_prompt_failures WHERE decision_id=$1 AND revision=$2) AS failures")
        .bind(decision).bind(revision).fetch_one(&policy.service().pool).await?;
    if !row.get::<bool, _>("bound") {
        return Ok(Value::Null);
    }
    let message: Option<String> = row.get("message_id");
    let failures: Option<i64> = row.get("failures");
    let state = match (&message, failures) {
        (Some(_), _) => "sent",
        (None, Some(_)) => "failed",
        (None, None) => "pending",
    };
    Ok(json!({"state": state, "message_id": message, "failures": failures.unwrap_or(0)}))
}

impl Policy {
    /// Records the escalation (or its resolution) and answers the outcome with
    /// the route and delivery state. A retry of the same revision replays.
    pub async fn escalate_to_owner(&self, request: OwnerEscalation) -> Result<Value> {
        self.escalate_to_owner_linked(request, None, None).await
    }

    /// [`Self::escalate_to_owner`] with the AQ link of the actual decision,
    /// when the escalation names one; else the task's or project's link.
    pub async fn escalate_to_owner_linked(
        &self,
        request: OwnerEscalation,
        decision_link: Option<String>,
        decision_detail: Option<&str>,
    ) -> Result<Value> {
        let request = request.normalized(crate::scrub)?;
        let row = sqlx::query("SELECT binding->>'name' AS name,(binding->>'graph_workspace_id')::uuid AS workspace_id FROM project_execution_bindings WHERE project_id=$1 AND binding->>'enabled'='true'")
            .bind(request.project_id).fetch_optional(&self.service().pool).await?.ok_or(Error::NotFound)?;
        let workspace: Uuid = row.get("workspace_id");
        let name: Option<String> = row.get("name");
        let origin = self.service().public_origin.trim_end_matches('/');
        let link = match (decision_link, request.task_id) {
            (Some(link), _) => link,
            (None, Some(task)) => format!(
                "{origin}/api/human/projects/{}/tasks/{task}",
                request.project_id
            ),
            (None, None) => format!("{origin}/api/projects/{}", request.project_id),
        };
        let context = Context {
            workspace_id: workspace,
            project_name: name.as_deref().unwrap_or_default(),
            link: &link,
        };
        let event = request.event_with_detail(&context, decision_detail)?;
        let observed = self.observe(event).await?;
        let mut answer = self
            .owner_escalation(request.decision_id, request.revision)
            .await?;
        answer["outcome"] = observed["outcome"].clone();
        Ok(answer)
    }

    /// The escalation's episode, notification and delivery state.
    pub async fn owner_escalation(&self, decision: Uuid, revision: u64) -> Result<Value> {
        if decision.is_nil() || revision == 0 || revision > i64::MAX as u64 {
            return Err(Error::Invalid);
        }
        let subject = format!("{decision}@{revision}");
        let row = sqlx::query("SELECT project_id,workspace_id,open,request->>'message_id' AS message_id FROM notification_episodes WHERE kind=$1 AND subject=$2 ORDER BY opened_at_ms DESC LIMIT 1")
            .bind(Kind::OwnerEscalation.as_str()).bind(&subject).fetch_optional(&self.service().pool).await?.ok_or(Error::NotFound)?;
        let (project, workspace): (Uuid, Uuid) = (row.get("project_id"), row.get("workspace_id"));
        let message: Option<Uuid> = row
            .get::<Option<String>, _>("message_id")
            .and_then(|m| m.parse().ok());
        let route = route_state(self, project, workspace).await?;
        let (items, delivery, external) = match message {
            Some(message) => {
                let inspected = self
                    .service()
                    .inspect(owner_id(self).await?, message)
                    .await?;
                let (items, delivery) = deliveries(&inspected);
                (items, delivery, inspected["external_state"].clone())
            }
            None => (Vec::new(), "not_routed", Value::Null),
        };
        let interactive = interactive(self, decision, revision).await?;
        let attention = match (route, delivery) {
            // The bot's own prompt reached the owner's channel.
            _ if interactive["state"] == "sent" => None,
            _ if interactive["state"] == "failed" => Some("interactive_delivery_failed"),
            (_, "accepted") => None,
            (_, "failed") => Some("delivery_failed"),
            (_, "unknown") => Some("delivery_unknown"),
            ("missing", _) => Some("route_missing"),
            ("destination_unavailable", _) => Some("destination_unavailable"),
            (_, "not_routed") => Some("not_routed"),
            _ => None,
        };
        Ok(json!({
            "decision_id": decision,
            "revision": revision,
            "project_id": project,
            "open": row.get::<bool, _>("open"),
            "message_id": message,
            "external_state": external,
            "route": route,
            "delivery": delivery,
            "deliveries": items,
            "attention": attention,
            "interactive": interactive,
            "approval": "none",
        }))
    }
}
