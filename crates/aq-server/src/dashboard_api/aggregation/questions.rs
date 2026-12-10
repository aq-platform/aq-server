//! Open owner questions (`question.list`, `/api/questions/decisions`), the
//! ones agents and supervisors ask, as attention entries the owner answers.
use super::*;

/// Pending questions of the listed projects, oldest asked first, with the
/// choices and recommendation of a supervisor's escalation of the current
/// revision, when one was recorded.
const OPEN: &str = "SELECT q.decision_id,q.decision_revision,q.project_id,q.task_id,q.question,q.created_at_ms,q.options,e.choices AS escalated,e.recommended_choice FROM question_decisions q LEFT JOIN owner_decision_escalations e ON e.decision_id=q.decision_id AND e.revision=q.decision_revision AND e.subject_kind='question' WHERE q.state='pending' AND q.project_id=ANY($1) ORDER BY q.created_at_ms,q.decision_id LIMIT 101";

impl OverviewRead<'_> {
    pub(super) async fn questions(&self, mounted: bool) -> Result<Contribution> {
        if !mounted {
            return Err(Error::Unavailable);
        }
        let state = &self.request.state;
        let mut transaction = tx(&self.request.runtime).await?;
        let rows = sqlx::query(OPEN)
            .bind(&self.ids)
            .fetch_all(&mut *transaction)
            .await?;
        transaction.commit().await?;
        let mut c = Contribution::default();
        for row in rows.iter().take(MEMBERS) {
            c.attention.push(question(row, &self.labels)?);
        }
        c.sources.push(source(
            "questions",
            None,
            SourceSample {
                at: stamp(state)?,
                count: c.attention.len(),
                truncated: self.truncated || rows.len() > MEMBERS,
            },
            None,
        )?);
        Ok(c)
    }
}

fn question(
    row: &sqlx::postgres::PgRow,
    labels: &BTreeMap<Uuid, ProjectRef>,
) -> Result<AttentionItem> {
    let project = labels
        .get(&row.get::<Uuid, _>("project_id"))
        .cloned()
        .ok_or(Error::Unavailable)?;
    let text: String = row.get("question");
    let options = row
        .get::<Option<Value>, _>("options")
        .and_then(|v| {
            serde_json::from_value::<Vec<crate::agent_access::questions::ChoiceOption>>(v).ok()
        })
        .map(|options| options.into_iter().map(|o| o.label).collect());
    let escalated = row
        .get::<Option<Value>, _>("escalated")
        .and_then(|v| serde_json::from_value::<Vec<String>>(v).ok());
    let subject = reference(
        "question",
        row.get("decision_id"),
        Revision(row.get::<i64, _>("decision_revision").to_string()).into(),
    );
    let since = u64::try_from(row.get::<i64, _>("created_at_ms"))
        .map_err(|_| Error::Unavailable)
        .and_then(timestamp)?;
    let mut item = attention(
        AttentionKind::Question,
        subject.clone(),
        Some(project),
        AttentionDescription {
            title: "Question waiting for your answer",
            reason: &text,
            since: Some(since),
        },
    );
    item.impact = "The task waits for your answer".into();
    item.action = Some(ActionDescriptor {
        kind: "question.answer".into(),
        label: "Answer".into(),
        subject,
    });
    item.question = Some(AttentionQuestion {
        task_id: row.get("task_id"),
        text,
        choices: options.or(escalated).unwrap_or_default(),
        recommended_choice: row.get("recommended_choice"),
    });
    Ok(item)
}
