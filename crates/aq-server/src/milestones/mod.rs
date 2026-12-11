//! Milestone policies and attempt-bound executive presentations.
pub mod present;
pub mod settings;
use crate::{AppState, error::AppError};
use aq_dashboard_contract::feedback_contract::CapturePolicy;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

pub async fn policy(
    pool: &PgPool,
    project: Uuid,
    task: Uuid,
) -> Result<Option<CapturePolicy>, AppError> {
    // A store held at an earlier migration has no milestones.
    let present: bool = sqlx::query_scalar(
        "SELECT to_regprocedure('current_capture_policy(uuid,uuid)') IS NOT NULL",
    )
    .fetch_one(pool)
    .await
    .map_err(crate::error::db)?;
    if !present {
        return Ok(None);
    }
    let value: Option<serde_json::Value> =
        sqlx::query_scalar("SELECT current_capture_policy($1,$2)")
            .bind(project)
            .bind(task)
            .fetch_one(pool)
            .await
            .map_err(crate::error::db)?;
    value
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_| AppError::Internal)
}

pub fn startup(policy: Option<&CapturePolicy>) -> String {
    let Some(policy) = policy else {
        return String::new();
    };
    let mut text = String::from(
        "\nMilestone hand-in: before your closing message run `aq result present`. Write a short headline and a two or three sentence summary for a high-level executive: what is now possible and why it matters; no file names, commit IDs or test names. Supply an optional HTTPS demo_url and files naming their requirement_id. Text is last-write-wins; media accumulate. Required captures:\n",
    );
    if policy.requirements.is_empty() {
        text.push_str("Summary only; no captures required.\n");
    }
    for r in &policy.requirements {
        text.push_str(&format!(
            "- {}: {} {} — {}\n",
            r.id, r.count, r.kind, r.scenario
        ));
    }
    text
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub requirement_bytes: usize,
    pub headline_chars: usize,
    pub summary_chars: usize,
    pub demo_url_chars: usize,
    pub media_count: usize,
    pub image_bytes: usize,
    pub video_bytes: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            requirement_bytes: 128,
            headline_chars: 120,
            summary_chars: 1200,
            demo_url_chars: 2048,
            media_count: 8,
            image_bytes: 1_048_576,
            video_bytes: 4_194_304,
        }
    }
}
impl Limits {
    pub fn valid(&self) -> bool {
        (1..=128).contains(&self.requirement_bytes)
            && self.headline_chars > 0
            && self.summary_chars > 0
            && self.demo_url_chars > 0
            && self.media_count > 0
            && self.media_count <= aq_result_media::MAX_REPORT_ARTIFACTS
            && self.image_bytes > 0
            && self.image_bytes <= aq_result_media::MAX_INPUT_BYTES
            && self.video_bytes > 0
            && self.video_bytes <= aq_result_media::MAX_CLIP_BYTES
    }
    pub async fn load(pool: &PgPool) -> Result<Self, AppError> {
        let value =
            sqlx::query_scalar("SELECT value FROM result_presentation_settings WHERE singleton")
                .fetch_one(pool)
                .await
                .map_err(crate::error::db)?;
        serde_json::from_value(value).map_err(|_| AppError::Internal)
    }
}

pub async fn presentation(
    state: &AppState,
    report: Uuid,
) -> Result<Option<serde_json::Value>, AppError> {
    sqlx::query_scalar("SELECT jsonb_build_object('headline',headline,'summary',summary,'demo_url',demo_url,'media',COALESCE((SELECT jsonb_agg(convert_from(m.receipt_bytes,'UTF8')::jsonb ORDER BY m.operation_id) FROM result_media_intents m WHERE m.report_id=$1 AND m.state='retained'),'[]'::jsonb)) FROM result_presentations WHERE report_id=$1")
        .bind(report).fetch_optional(&state.store.pool).await.map_err(crate::error::db)
}

/// Serialize presentations with recording without reversing the result owner's
/// node/launch lock order.
pub(crate) async fn fence(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    attempt: Uuid,
) -> Result<(), AppError> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
        .bind(format!("result.present:{attempt}"))
        .execute(&mut **tx)
        .await
        .map_err(crate::error::db)?;
    Ok(())
}
