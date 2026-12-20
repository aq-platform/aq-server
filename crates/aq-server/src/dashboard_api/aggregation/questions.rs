//! Open owner questions (`question.list`, `/api/questions/decisions`), the
//! ones agents and supervisors ask, as attention entries the owner answers.
use super::*;

/// Pending questions of the listed projects, oldest asked first, with the
/// choices and recommendation of a supervisor's escalation of the current
/// revision, when one was recorded.
// Sample visible questions first so dismissed reminders cannot fill the
// bounded window. Only explicit inbox dismissals affect the Decisions badge.
fn open() -> String {
    let dismissed = crate::agent_access::questions::inbox::dismissed("$2");
    format!("SELECT q.decision_id,q.decision_revision,q.project_id,q.task_id,q.question,q.created_at_ms,q.options,e.choices AS escalated,e.recommended_choice FROM
    (SELECT * FROM question_decisions WHERE state='pending' AND project_id=ANY($1) AND NOT {dismissed}) q
    LEFT JOIN owner_decision_escalations e ON e.decision_id=q.decision_id AND e.revision=q.decision_revision AND e.subject_kind='question' ORDER BY EXISTS (
    SELECT 1 FROM dashboard_attention_dismissals d WHERE d.principal_id=$2
    AND d.attention_id='question:'||q.decision_id::text||':'||q.project_id::text
    AND d.expected_revision=q.decision_revision::text
), q.created_at_ms,q.decision_id LIMIT 101")
}

impl OverviewRead<'_> {
    pub(super) async fn questions(&self, mounted: bool) -> Result<Contribution> {
        if !mounted {
            return Err(Error::Unavailable);
        }
        let state = &self.request.state;
        let mut transaction = tx(&self.request.runtime).await?;
        let rows = sqlx::query(&open())
            .bind(&self.ids)
            .bind(self.request.user.id)
            .fetch_all(&mut *transaction)
            .await?;
        transaction.commit().await?;
        let mut c = Contribution::default();
        let mut skipped = false;
        for row in rows.iter().take(MEMBERS) {
            // One unreadable row degrades that entry, never the whole list.
            match question(row, &self.labels) {
                Ok(item) => c.attention.push(item),
                Err(error) => {
                    skipped = true;
                    let decision = row.try_get::<Uuid, _>("decision_id").ok();
                    tracing::warn!(?decision, %error, "overview skipped an unreadable owner question");
                }
            }
        }
        c.sources.push(source(
            "questions",
            None,
            SourceSample {
                at: stamp(state)?,
                count: c.attention.len(),
                truncated: self.truncated || rows.len() > MEMBERS,
            },
            skipped.then_some("unreadable_questions_skipped"),
        )?);
        Ok(c)
    }
}

/// Why one question row could not become an attention entry.
#[derive(Debug)]
enum Unreadable {
    Column(sqlx::Error),
    UnknownProject,
    Time,
}
impl std::fmt::Display for Unreadable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Column(error) => write!(f, "column: {error}"),
            Self::UnknownProject => f.write_str("project not in this read"),
            Self::Time => f.write_str("created_at_ms out of range"),
        }
    }
}
impl From<sqlx::Error> for Unreadable {
    fn from(error: sqlx::Error) -> Self {
        Self::Column(error)
    }
}

/// Every column is read fallibly: a NULL or malformed value refuses this one
/// row. Columns that may be NULL (`task_id` for a supervisor's question about
/// no task, `options`, the escalation's columns) are read as options, and an
/// unparsable JSON value counts as absent.
fn question(
    row: &sqlx::postgres::PgRow,
    labels: &BTreeMap<Uuid, ProjectRef>,
) -> std::result::Result<AttentionItem, Unreadable> {
    let project = labels
        .get(&row.try_get::<Uuid, _>("project_id")?)
        .cloned()
        .ok_or(Unreadable::UnknownProject)?;
    let text: String = row.try_get("question")?;
    let options = row
        .try_get::<Option<Value>, _>("options")?
        .and_then(|v| {
            serde_json::from_value::<Vec<crate::agent_access::questions::ChoiceOption>>(v).ok()
        })
        .map(|options| options.into_iter().map(|o| o.label).collect());
    let escalated = row
        .try_get::<Option<Value>, _>("escalated")?
        .and_then(|v| serde_json::from_value::<Vec<String>>(v).ok());
    let subject = reference(
        "question",
        row.try_get("decision_id")?,
        Revision(row.try_get::<i64, _>("decision_revision")?.to_string()).into(),
    );
    let since = u64::try_from(row.try_get::<i64, _>("created_at_ms")?)
        .ok()
        .and_then(|ms| timestamp(ms).ok())
        .ok_or(Unreadable::Time)?;
    let task_id: Option<Uuid> = row.try_get("task_id")?;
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
    item.impact = if task_id.is_some() {
        "The task waits for your answer"
    } else {
        "The asker waits for your answer"
    }
    .into();
    item.action = Some(ActionDescriptor {
        kind: "question.answer".into(),
        label: "Answer".into(),
        subject,
    });
    item.question = Some(AttentionQuestion {
        task_id,
        text,
        choices: options.or(escalated).unwrap_or_default(),
        recommended_choice: row.try_get("recommended_choice")?,
    });
    Ok(item)
}
