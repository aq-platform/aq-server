use super::{Limits, policy};
use crate::agent_access::dependency_findings;
pub use crate::agent_access::dependency_findings::Finding as DependencyFinding;
use crate::{AppState, error::AppError};
use aq_result_media as media;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct File {
    pub requirement_id: String,
    pub filename: String,
    /// Transport bytes; the sandbox CLI resolves local paths, never the server.
    pub data_base64: String,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Present {
    pub api_version: u32,
    #[serde(default)]
    pub attempt_id: Option<Uuid>,
    pub headline: String,
    pub summary: String,
    pub demo_url: Option<String>,
    #[serde(default)]
    pub files: Vec<File>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependency_findings: Vec<DependencyFinding>,
}
fn invalid(message: impl Into<String>) -> AppError {
    AppError::BadRequest(message.into())
}
impl Limits {
    pub fn request_bytes(&self) -> usize {
        self.media_count
            .saturating_mul(
                self.image_bytes
                    .max(self.video_bytes)
                    .saturating_mul(4)
                    .div_ceil(3)
                    .saturating_add(1024),
            )
            .saturating_add(
                self.headline_chars
                    .saturating_add(self.summary_chars)
                    .saturating_add(self.demo_url_chars)
                    .saturating_mul(6),
            )
            .saturating_add(4096)
    }
}
pub fn validate_text(q: &Present, own: Uuid, limits: &Limits) -> Result<(), AppError> {
    if q.api_version != 1 {
        return Err(invalid("api_version must be 1"));
    }
    if q.attempt_id.is_some_and(|a| a != own) {
        return Err(AppError::Forbidden(
            "an agent may present only for its own attempt".into(),
        ));
    }
    for (value, max, name) in [
        (&q.headline, limits.headline_chars, "headline"),
        (&q.summary, limits.summary_chars, "summary"),
    ] {
        if value.trim().is_empty() || value.chars().count() > max {
            return Err(invalid(format!(
                "{name} must be nonblank and at most {max} characters"
            )));
        }
    }
    if q.headline.contains(['\n', '\r']) {
        return Err(invalid("headline must be a single line"));
    }
    if let Some(url) = &q.demo_url {
        let parsed =
            reqwest::Url::parse(url).map_err(|_| invalid("demo_url must be an HTTPS URL"))?;
        if parsed.scheme() != "https"
            || parsed.host_str().is_none()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || url.chars().count() > limits.demo_url_chars
        {
            return Err(invalid(
                "demo_url must be an HTTPS URL without credentials and within the configured length",
            ));
        }
    }
    if q.files.len() > limits.media_count {
        return Err(invalid("media count exceeds presentation Settings"));
    }
    Ok(())
}

pub async fn store(
    state: &AppState,
    project: Uuid,
    attempt: Uuid,
    q: Present,
) -> Result<Value, AppError> {
    let limits = Limits::load(&state.store.pool).await?;
    validate_text(&q, attempt, &limits)?;
    let mut tx = state.store.pool.begin().await.map_err(crate::error::db)?;
    // Same lock as recording: no late presentation can race the report pin.
    super::fence(&mut tx, attempt).await?;
    let recorded: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM profiled_result_reports WHERE attempt_id=$1)",
    )
    .bind(attempt)
    .fetch_one(&mut *tx)
    .await
    .map_err(crate::error::db)?;
    if recorded {
        return Err(invalid(
            "presentation is closed: this attempt already has a result",
        ));
    }
    let spec: Value =
        sqlx::query_scalar("SELECT execution_spec FROM profiled_launches WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_one(&mut *tx)
            .await
            .map_err(crate::error::db)?;
    if spec["lifecycle"]["project_id"] != json!(project) {
        return Err(AppError::Forbidden(
            "an agent may present only for its own attempt".into(),
        ));
    }
    let task =
        serde_json::from_value(spec["task"]["task_id"].clone()).map_err(|_| AppError::Internal)?;
    let previous: Option<Value> =
        sqlx::query_scalar("SELECT capture_policy FROM result_presentations WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_optional(&mut *tx)
            .await
            .map_err(crate::error::db)?;
    let capture_policy = match previous {
        Some(p) => Some(serde_json::from_value(p).map_err(|_| AppError::Internal)?),
        None => policy(&state.store.pool, project, task).await?,
    };
    let now = (state.clock)().timestamp_millis();
    let finding_ids = if q.dependency_findings.is_empty() {
        Vec::new()
    } else {
        let workspace = serde_json::from_value(spec["task"]["workspace_id"].clone())
            .map_err(|_| AppError::Internal)?;
        dependency_findings::record(
            &mut tx,
            dependency_findings::Scope {
                workspace,
                project,
                task,
                attempt,
            },
            now,
            q.dependency_findings,
        )
        .await?
    };
    let Some(capture_policy) = capture_policy else {
        if finding_ids.is_empty() || q.demo_url.is_some() || !q.files.is_empty() {
            return Err(invalid("task is not a milestone"));
        }
        tx.commit().await.map_err(crate::error::db)?;
        return Ok(
            json!({"api_version":1,"attempt_id":attempt,"artifact_ids":[],
            "media_count":0,"dependency_finding_ids":finding_ids}),
        );
    };
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM result_presentation_files WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_one(&mut *tx)
            .await
            .map_err(crate::error::db)?;
    if count as usize + q.files.len() > limits.media_count {
        return Err(invalid(
            "accumulated media count exceeds presentation Settings",
        ));
    }
    let media_enabled = state
        .config
        .result_media
        .as_ref()
        .is_some_and(|c| c.uploads_enabled);
    if !q.files.is_empty() && !media_enabled {
        return Err(invalid(
            "result media storage is not configured or uploads are disabled",
        ));
    }
    let mut files = Vec::new();
    for file in q.files {
        let requirement = capture_policy
            .requirements
            .iter()
            .find(|r| r.id == file.requirement_id)
            .ok_or_else(|| invalid("unknown capture requirement_id"))?;
        let kind = requirement.kind.clone();
        let checked_limits = limits.clone();
        let checked_kind = kind.clone();
        let (file, bytes) = tokio::task::spawn_blocking(move || {
            let bytes = validate_file(&file, &checked_kind, &checked_limits)?;
            Ok::<_, AppError>((file, bytes))
        })
        .await
        .map_err(|_| AppError::Internal)??;
        let id = Uuid::new_v4();
        files.push((id, file.requirement_id, file.filename, kind, bytes));
    }
    let (old_images, old_videos): (bool, bool) = sqlx::query_as("SELECT EXISTS(SELECT 1 FROM result_presentation_files WHERE attempt_id=$1 AND kind='image'),EXISTS(SELECT 1 FROM result_presentation_files WHERE attempt_id=$1 AND kind='video')")
        .bind(attempt).fetch_one(&mut *tx).await.map_err(crate::error::db)?;
    let needs_poster = (old_videos || files.iter().any(|f| f.3 == "video"))
        && !(old_images || files.iter().any(|f| f.3 == "image"));
    if count as usize + files.len() + usize::from(needs_poster) > limits.media_count {
        return Err(invalid(
            "media count including video poster exceeds presentation Settings",
        ));
    }
    sqlx::query("INSERT INTO result_presentations(attempt_id,headline,summary,demo_url,capture_policy) VALUES($1,$2,$3,$4,$5) ON CONFLICT(attempt_id) DO UPDATE SET headline=$2,summary=$3,demo_url=$4")
        .bind(attempt).bind(q.headline).bind(q.summary).bind(q.demo_url).bind(json!(capture_policy)).execute(&mut *tx).await.map_err(crate::error::db)?;
    let mut ids = Vec::new();
    for (id, requirement, filename, kind, bytes) in files {
        sqlx::query("INSERT INTO result_presentation_files(artifact_id,attempt_id,requirement_id,filename,kind,input_bytes,captured_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7)").bind(id).bind(attempt).bind(requirement).bind(filename).bind(kind).bind(bytes).bind((state.clock)().timestamp_millis()).execute(&mut *tx).await.map_err(crate::error::db)?;
        ids.push(id);
    }
    tx.commit().await.map_err(crate::error::db)?;
    let mut result = json!({"api_version":1,"attempt_id":attempt,"artifact_ids":ids,
        "media_count":count+ids.len() as i64});
    if !finding_ids.is_empty() {
        result["dependency_finding_ids"] = json!(finding_ids);
    }
    Ok(result)
}

/// Use the same PNG/MP4 processors at admission and at media retention.
pub fn validate_file(file: &File, kind: &str, limits: &Limits) -> Result<Vec<u8>, AppError> {
    let max = match kind {
        "image" => limits.image_bytes,
        "video" => limits.video_bytes,
        _ => return Err(invalid("capture kind must be image or video")),
    };
    if file.data_base64.len() > max.saturating_mul(4).div_ceil(3) + 4 {
        return Err(invalid(format!(
            "{} exceeds {max} byte limit",
            file.filename
        )));
    }
    let bytes = STANDARD
        .decode(&file.data_base64)
        .map_err(|_| invalid("invalid media base64"))?;
    if bytes.len() > max {
        return Err(invalid(format!(
            "{} exceeds {max} byte limit",
            file.filename
        )));
    }
    use media::Validate;
    media::Input {
        digest: media::Digest::of(&bytes),
        bytes: bytes.len() as u64,
        filename: file.filename.clone(),
    }
    .validate()
    .map_err(|e| invalid(e.to_string()))?;
    let prepared = if kind == "image" {
        media::prepare_image(&bytes).map(|_| ())
    } else {
        media::prepare_clip(&bytes, &media::Limits::default()).map(|_| ())
    };
    prepared.map_err(|e| invalid(format!("wrong-type or invalid {kind} media: {e:?}")))?;
    Ok(bytes)
}
