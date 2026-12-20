use super::*;
use aq_admission::TaskRevision;
use aq_profiles::roles::{StartupError, StartupInput, StartupText, assemble_startup};
use aq_role_settings::{
    refusals::{self, OfferRefusal, RefusedTask},
    startup::CEILING_MAX,
};

#[cfg(feature = "test-support")]
const OWNER_GATE_FORMAT: u32 = 222;

pub(crate) struct StartupGate<'a> {
    pub task: &'a TaskRevision,
    pub project: Uuid,
    pub project_revision: u64,
    pub predecessor: Option<Uuid>,
    pub environment: &'a str,
    pub harness: &'a str,
    pub execution_profile: &'a str,
    pub profile_limit: u64,
    pub ceiling: u64,
}

impl StartupGate<'_> {
    fn fingerprint(&self, input: &StartupInput<'_>) -> Result<[u8; 32]> {
        // Bind every supplied part and both limits. Equal byte lengths alone
        // say nothing about whether the owner saw this revision of the gate.
        let bytes = serde_json::to_vec(&json!([
            "startup_over_limit",
            self.task,
            self.project,
            self.project_revision,
            self.predecessor,
            self.environment,
            self.harness,
            self.execution_profile,
            self.profile_limit,
            self.ceiling,
            input.platform,
            input.role.role_md,
            input.role.rules_md,
            input.project_notes,
            input.repository_notes,
            input.task,
            input.task_thread,
            input.reporting,
        ]))
        .map_err(|_| AppError::Internal)?;
        Ok(Sha256::digest(bytes).into())
    }

    async fn approved<'a>(
        &self,
        db: impl sqlx::PgExecutor<'a>,
        fingerprint: &[u8; 32],
    ) -> Result<bool> {
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM owner_gate_decisions d
             JOIN owner_gate_replies r ON r.decision_id=d.id AND r.disposition='released'
             WHERE d.task_id=$1 AND d.subject_digest=$2)",
        )
        .bind(self.task.task_id)
        .bind(fingerprint.as_slice())
        .fetch_one(db)
        .await
        .map_err(crate::error::db)
    }

    async fn observe(
        &self,
        state: &AppState,
        fingerprint: &[u8; 32],
        refusal: &OfferRefusal,
        (bytes, limit): (u64, u64),
    ) -> Result<()> {
        let pool = &state.store.pool;
        let kept = aq_role_settings::settings(pool)
            .await
            .map_err(crate::role_settings::error)?
            .limits
            .refusals_kept;
        let mut tx = pool.begin().await.map_err(crate::error::db)?;
        let task = self.task.task_id;
        let now = (state.clock)().timestamp_millis();
        // Serialize competing observations of this task, including its first
        // refusal. Old worker polls cannot replace a newer task revision.
        sqlx::query(
            "SELECT pg_advisory_xact_lock(hashtextextended('owner_gate/refusal/' || $1, 0))",
        )
        .bind(task.to_string())
        .execute(&mut *tx)
        .await
        .map_err(crate::error::db)?;
        let existing: Option<(i64, i64, Vec<u8>)> = sqlx::query_as(
            "SELECT d.project_revision,d.task_version,d.subject_digest FROM task_offer_refusals r
             JOIN owner_gate_decisions d ON d.id=r.owner_gate_decision WHERE r.task_id=$1",
        )
        .bind(task)
        .fetch_optional(&mut *tx)
        .await
        .map_err(crate::error::db)?;
        let task_version = i64::try_from(self.task.version).map_err(|_| AppError::Internal)?;
        let content_revision =
            i64::try_from(self.task.content_revision).map_err(|_| AppError::Internal)?;
        let project_revision =
            i64::try_from(self.project_revision).map_err(|_| AppError::Internal)?;
        if existing.is_some_and(|(project, version, digest)| {
            project > project_revision || version > task_version || digest == fingerprint
        }) {
            return Ok(());
        }
        refusals::record_in(
            &mut tx,
            RefusedTask {
                task,
                project: self.project,
            },
            refusal,
            now,
            kept,
        )
        .await
        .map_err(crate::role_settings::error)?;
        // A concurrent approval may have committed while the refusal was
        // being checked. Do not create another prompt for those same bytes.
        if self.approved(&mut *tx, fingerprint).await? {
            return Ok(());
        }
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO owner_gate_decisions
                (id,project_id,project_revision,workspace_id,task_id,task_version,task_content_revision,predecessor_id,
                 subject_digest,kind,input_bytes,limit_bytes,created_at_ms)
             VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,'startup_over_limit',$10,$11,$12)",
        )
        .bind(id)
        .bind(self.project)
        .bind(project_revision)
        .bind(self.task.workspace_id)
        .bind(task)
        .bind(task_version)
        .bind(content_revision)
        .bind(self.predecessor)
        .bind(fingerprint.as_slice())
        .bind(bytes as i64)
        .bind(limit as i64)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(crate::error::db)?;
        sqlx::query("UPDATE task_offer_refusals SET owner_gate_decision=$2 WHERE task_id=$1")
            .bind(task)
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(crate::error::db)?;
        tx.commit().await.map_err(crate::error::db)
    }
}

pub(crate) async fn resolve_startup(
    state: &AppState,
    gate: StartupGate<'_>,
    input: &StartupInput<'_>,
    execution: &aq_profiles::roles::Execution,
    limit: u64,
) -> Result<StartupText> {
    let error = match assemble_startup(input, limit) {
        Ok(text) => return Ok(text),
        Err(error) => error,
    };
    let Some(refusal) = refusals::of_startup(&error, execution, gate.ceiling, gate.environment)
    else {
        return Err(AppError::Conflict("startup admission refused".into()));
    };
    #[cfg(feature = "test-support")]
    let supported = state
        .store
        .fixture_profile
        .is_none_or(|profile| profile >= OWNER_GATE_FORMAT);
    #[cfg(not(feature = "test-support"))]
    let supported = true;
    if let StartupError::OverLimit { bytes, limit, .. } = error
        && supported
        && bytes <= CEILING_MAX
    {
        let fingerprint = gate.fingerprint(input)?;
        if gate
            .approved(&state.store.pool, &fingerprint)
            .await
            .unwrap_or(false)
        {
            return assemble_startup(input, bytes).map_err(|_| AppError::Internal);
        }
        if gate
            .observe(state, &fingerprint, &refusal, (bytes, limit))
            .await
            .is_ok()
        {
            return Err(AppError::Conflict(refusal.refusal()));
        }
    }
    Err(crate::role_settings::offer_refused(state, gate.task.task_id, gate.project, &refusal).await)
}

#[cfg(feature = "test-support")]
pub async fn fixture_startup(
    state: &AppState,
    revision: &TaskRevision,
    project: Uuid,
    task_text: &str,
) -> Result<usize> {
    use aq_profiles::roles::{default_documents, parse_execution, parse_role};
    let docs = default_documents();
    let doc = |label| &docs.iter().find(|d| d.label == label).unwrap().text;
    let role = parse_role(doc("roles/developer.md")).unwrap();
    let execution = parse_execution(doc("execution/sandbox.md")).unwrap();
    let input = StartupInput {
        platform: "Fixture platform",
        role: &role,
        project_notes: None,
        repository_notes: None,
        task: task_text,
        task_thread: None,
        reporting: None,
    };
    let gate = StartupGate {
        task: revision,
        project,
        project_revision: 1,
        predecessor: None,
        environment: "fixture",
        harness: "codex",
        execution_profile: &execution.id,
        profile_limit: execution.limits.startup_context_bytes,
        ceiling: 4096,
    };
    resolve_startup(state, gate, &input, &execution, 4096)
        .await
        .map(|text| text.rendered.len())
}
