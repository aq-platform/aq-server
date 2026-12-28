use super::*;

impl OverviewRead<'_> {
    pub(super) async fn reviews(&self) -> Result<Contribution> {
        let (_, runtime, user) = self.request.parts();
        let projects = &self.projects;
        let truncated = self.truncated;
        let owner = runtime.reviews.as_ref().ok_or(Error::Unavailable)?;
        let mut c = Contribution::default();
        let mut n = 0;
        let mut more = truncated;
        for p in projects {
            let page = owner
                .inbox_lean(
                    user.id,
                    &crate::reviews::InboxQuery {
                        project_id: Some(p.label.id),
                        state: crate::reviews::InboxState::Open,
                        order: crate::reviews::InboxOrder::Decision,
                        limit: 25,
                        cursor: None,
                    },
                )
                .await?;
            let page_partial = page.next_cursor.is_some();
            more |= page_partial;
            c.sources.push(source(
                "reviews",
                Some(p.label.clone()),
                SourceSample {
                    at: page.server_time_ms,
                    count: page.items.len(),
                    truncated: page_partial || truncated,
                },
                None,
            )?);
            for item in page.items {
                n += add_decision(&mut c, &p.label, item)?;
            }
        }
        self.empty_source(&mut c, "reviews", None)?;
        // This is the observed eligible-decision count, never a claim about questions.
        c.needs_you = Some(total(n, more));
        Ok(c)
    }

    pub(super) async fn results(&self, mounted: bool) -> Result<Contribution> {
        if !mounted {
            return Err(Error::Unavailable);
        }
        let mut transaction = tx(&self.request.runtime).await?;
        // Newest current revisions, as the Results feed lists them; the linked
        // detail read validates the exact revision.
        let rows = sqlx::query("SELECT p.report_id,p.report_revision,p.project_id,p.task_id,p.submitted_at_ms,t.title AS task_title,convert_from(r.report_bytes,'UTF8')::jsonb->>'outcome' AS outcome FROM result_revision_pins p JOIN profiled_result_reports r USING(report_id) LEFT JOIN result_task_projection t ON t.project_id=p.project_id AND t.task_id=p.task_id WHERE p.project_id=ANY($1) AND NOT EXISTS(SELECT 1 FROM profiled_result_reports n WHERE n.supersedes=p.report_id) ORDER BY p.submitted_at_ms DESC,p.report_id DESC LIMIT 26")
            .bind(&self.ids).fetch_all(&mut *transaction).await?;
        transaction.commit().await?;
        let mut c = Contribution::default();
        let (state, _, user) = self.request.parts();
        let reader = state
            .agent_access
            .as_ref()
            .map(|_| crate::agent_access::human::ReadRuntime::with_pool(state.store.pool.clone()));
        let outcomes = futures_util::future::join_all(rows.iter().take(25).map(|row| async {
            let mut title: Option<String> = row.get("task_title");
            if title.as_deref().is_none_or(|t| t.trim().is_empty())
                && let Some(reader) = &reader
            {
                let read = crate::agent_access::human::task_brief(
                    state,
                    reader,
                    user,
                    row.get("project_id"),
                    row.get("task_id"),
                );
                title = tokio::time::timeout(Duration::from_millis(300), read)
                    .await
                    .ok()
                    .and_then(|r| r.ok())
                    .and_then(|b| b.title);
            }
            self.result(row, title)
        }))
        .await;
        for outcome in outcomes {
            c.outcomes.push(outcome?);
        }
        let mut s = source(
            "results",
            None,
            SourceSample {
                at: stamp(&self.request.state)?,
                count: c.outcomes.len(),
                truncated: self.truncated,
            },
            None,
        )?;
        // Older results are not missing from a list of recent ones; only the count is a sample.
        s.total = total(c.outcomes.len(), self.truncated || rows.len() > 25);
        c.sources.push(s);
        Ok(c)
    }

    fn result(&self, row: &sqlx::postgres::PgRow, title: Option<String>) -> Result<RecentOutcome> {
        let at = u64::try_from(row.get::<i64, _>("submitted_at_ms"));
        Ok(RecentOutcome {
            subject: TitledRef {
                kind: "result".into(),
                id: row.get("report_id"),
                revision: Some(digest(&row.get::<String, _>("report_revision"))?),
                title: title
                    .filter(|t| !t.trim().is_empty())
                    .unwrap_or_else(|| "Task process result".into()),
            },
            project: self
                .labels
                .get(&row.get::<Uuid, _>("project_id"))
                .cloned()
                .ok_or(Error::Unavailable)?,
            outcome: format!("process_{}", row.get::<String, _>("outcome")),
            at: timestamp(at.map_err(|_| Error::Unavailable)?)?,
        })
    }

    pub(super) async fn settlements(&self) -> Result<Contribution> {
        let (state, runtime, user) = self.request.parts();
        let projects = &self.projects;
        let truncated = self.truncated;
        let mut c = Contribution::default();
        let Some(reviews) = &runtime.reviews else {
            c.sources
                .push(unavailable("settlement", "review_owner_not_mounted"));
            return Ok(c);
        };
        let owner = settlement::Service::new(state.clone(), reviews.as_ref().clone());
        let mut transaction = tx(runtime).await?;
        let ids: Vec<String> = projects.iter().map(|p| p.label.id.to_string()).collect();
        let rows=sqlx::query("SELECT s.operation_id,s.receipt_digest,l.execution_spec#>>'{lifecycle,project_id}' AS project FROM profiled_settlement_evaluations s JOIN profiled_launches l USING(attempt_id) WHERE s.actor_id=$1 AND l.execution_spec#>>'{lifecycle,project_id}'=ANY($2) ORDER BY s.created_at_ms DESC,s.operation_id LIMIT 26").bind(user.id).bind(ids).fetch_all(&mut *transaction).await?;
        transaction.commit().await?;
        for row in rows.iter().take(25) {
            let receipt = owner.lookup(user, row.get("operation_id")).await?;
            let project = projects
                .iter()
                .find(|p| p.label.id.to_string() == row.get::<String, _>("project"))
                .ok_or(Error::Unavailable)?;
            // Owner lookup verifies this immutable evaluation's retained receipt digest.
            // Acceptance does not establish Graph task completion.
            let outcome = match receipt.disposition {
                settlement::EvaluationDisposition::Accepted => "settlement_accepted",
                settlement::EvaluationDisposition::Rejected => "settlement_rejected",
                settlement::EvaluationDisposition::Stale => "settlement_stale",
                settlement::EvaluationDisposition::NeedsReconciliation => {
                    "settlement_needs_reconciliation"
                }
            };
            c.outcomes.push(RecentOutcome {
                subject: TitledRef {
                    kind: "settlement_evaluation".into(),
                    id: receipt.operation_id,
                    revision: Some(digest(&row.get::<String, _>("receipt_digest"))?),
                    title: "Settlement evaluation".into(),
                },
                project: project.label.clone(),
                outcome: outcome.into(),
                at: timestamp(receipt.recorded_at_ms)?,
            });
        }
        c.sources.push(source(
            "settlement",
            None,
            SourceSample {
                at: stamp(state)?,
                count: rows.len().min(25),
                truncated: truncated || rows.len() > 25,
            },
            None,
        )?);
        Ok(c)
    }

    pub(super) async fn operations(&self) -> Result<Contribution> {
        let (state, runtime, user) = self.request.parts();
        let scope = self.scope;
        let labels = &self.labels;
        let truncated = self.truncated;
        let mut transaction = tx(runtime).await?;
        let rows: Vec<Uuid> = sqlx::query_scalar("SELECT operation_id FROM dashboard_operations WHERE principal_id=$1 AND retired_at IS NULL AND disposition IN ('pending','unknown') AND acknowledged_at IS NULL AND ($2::uuid IS NULL OR scope->>'project_id'=$2::text) ORDER BY created_at,operation_id LIMIT 101").bind(user.id).bind(scope.project()).fetch_all(&mut *transaction).await?;
        transaction.commit().await?;
        let mut c = Contribution::default();
        for id in rows.iter().take(MEMBERS) {
            let op = actions::journal::lookup(&runtime.pool, user.id, *id)
                .await
                .map_err(|_| Error::Unavailable)?;
            if let Some(item) = pending_operation(op, labels)? {
                c.attention.push(item);
            }
        }
        c.sources.push(source(
            "operations",
            None,
            SourceSample {
                at: stamp(state)?,
                count: c.attention.len(),
                truncated: truncated || rows.len() > MEMBERS,
            },
            None,
        )?);
        Ok(c)
    }
}

fn add_decision(
    c: &mut Contribution,
    project: &ProjectRef,
    item: aq_dashboard_contract::review_view::InboxItem,
) -> Result<usize> {
    require_project(project, item.project_id)?;
    c.attention.push(attention(
        AttentionKind::Decision,
        reference(
            "decision",
            item.decision_id,
            Revision(item.decision_revision.to_string()).into(),
        ),
        Some(project.clone()),
        AttentionDescription {
            title: "Waiting decision",
            reason: if item.eligible_owner {
                "An eligible owner can review this pending decision"
            } else {
                "Your requested decision is pending"
            },
            since: None,
        },
    ));
    Ok(usize::from(item.eligible_owner))
}

fn pending_operation(
    op: actions::Operation,
    labels: &BTreeMap<Uuid, ProjectRef>,
) -> Result<Option<AttentionItem>> {
    if !matches!(
        op.disposition,
        actions::Disposition::Pending | actions::Disposition::Unknown
    ) {
        return Ok(None);
    }
    let project = op.scope.project().and_then(|id| labels.get(&id).cloned());
    if op.scope.project().is_some() && project.is_none() {
        return Ok(None);
    }
    let subject = reference(
        "operation",
        op.operation_id,
        digest(
            op.request_digest
                .strip_prefix("sha256:")
                .ok_or(Error::Unavailable)?,
        )?,
    );
    let mut item = attention(
        AttentionKind::UncertainOperation,
        subject.clone(),
        project,
        AttentionDescription {
            title: "Operation awaiting confirmation",
            reason: "Look up the original operation before attempting another action; acknowledge it if its outcome cannot be confirmed",
            since: Some(Timestamp(op.created_at)),
        },
    );
    // Next to the lookup (the subject): `operation.acknowledge`, which removes
    // the entry and records the acknowledgement, the disposition unchanged.
    item.action = Some(ActionDescriptor {
        kind: "operation.acknowledge".into(),
        label: "Acknowledge".into(),
        subject,
    });
    Ok(Some(item))
}

fn require_project(project: &ProjectRef, observed: Uuid) -> Result<()> {
    if project.id != observed {
        return Err(Error::Unavailable);
    }
    Ok(())
}
