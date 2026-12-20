//! Retain the pre-write proof and forge receipts in the supervisor action log.
use super::*;

pub(super) trait Journal {
    async fn pending(&self, repo: u64) -> Result<Vec<Pending>>;
    async fn claim(
        &self,
        id: Uuid,
        repo: &str,
        run: &RunKey,
        evidence: Value,
        force: bool,
    ) -> Result<bool>;
    async fn update(&self, id: Uuid, patch: Value) -> Result<()>;
}

#[derive(Deserialize)]
pub(super) struct Pending {
    pub id: Uuid,
    pub run: RunKey,
    normal: Option<Receipt>,
    force: Option<Receipt>,
    force_evidence: Option<Value>,
}

impl Pending {
    pub fn force_ready(&self) -> bool {
        self.force_evidence.is_none()
            && self.normal.as_ref().is_some_and(|receipt| {
                receipt.accepted() && Utc::now() - receipt.recorded_at >= FORCE_AFTER
            })
    }

    pub fn receipts(&self) -> Value {
        json!({"normal":self.normal, "force":self.force})
    }
}

pub(super) struct Audit<'a> {
    pub pool: &'a PgPool,
    pub actor: Uuid,
    pub project: Option<Uuid>,
}

impl Journal for Audit<'_> {
    async fn pending(&self, repo: u64) -> Result<Vec<Pending>> {
        let rows: Vec<Value> = sqlx::query_scalar(
            "SELECT target || jsonb_build_object('id',audit_id) FROM command_audit
             WHERE caller_kind='supervisor' AND caller_id=$1 AND command='gh.queue-cleanup.cancel'
               AND target->>'repository_id'=$2 AND NOT (target ? 'terminal')
             ORDER BY recorded_at_ms,audit_id LIMIT 1001",
        )
        .bind(self.actor)
        .bind(repo.to_string())
        .fetch_all(self.pool)
        .await?;
        ensure!(
            rows.len() <= 1000,
            "too many outstanding cancellation receipts"
        );
        Ok(rows
            .into_iter()
            .map(serde_json::from_value)
            .collect::<serde_json::Result<_>>()?)
    }

    async fn claim(
        &self,
        id: Uuid,
        repo: &str,
        run: &RunKey,
        evidence: Value,
        force: bool,
    ) -> Result<bool> {
        let changed = if force {
            sqlx::query(
                "UPDATE command_audit SET target=target || jsonb_build_object('force_evidence',$3::jsonb)
                 WHERE audit_id=$1 AND caller_id=$2 AND NOT (target ? 'force_evidence' OR target ? 'terminal')",
            ).bind(id).bind(self.actor).bind(evidence).execute(self.pool).await?
        } else {
            let target = json!({
                "repository":repo, "repository_id":run.repository.id.to_string(),
                "run":run, "url":format!("https://github.com/{repo}/actions/runs/{}", run.id),
                "normal_evidence":evidence,
            });
            sqlx::query(
                "INSERT INTO command_audit(audit_id,recorded_at_ms,caller_kind,caller_id,project_id,command,target,decision,request_id)
                 VALUES($1,$2,'supervisor',$3,$4,'gh.queue-cleanup.cancel',$5,'allow',$1)
                 ON CONFLICT(audit_id) DO NOTHING",
            ).bind(id).bind(Utc::now().timestamp_millis()).bind(self.actor).bind(self.project)
                .bind(target).execute(self.pool).await?
        };
        Ok(changed.rows_affected() == 1)
    }

    async fn update(&self, id: Uuid, patch: Value) -> Result<()> {
        let result = sqlx::query("UPDATE command_audit SET target=target || $3::jsonb WHERE audit_id=$1 AND caller_id=$2")
            .bind(id).bind(self.actor).bind(patch).execute(self.pool).await?;
        ensure!(
            result.rows_affected() == 1,
            "cancellation audit entry is unavailable"
        );
        Ok(())
    }
}
