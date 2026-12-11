//! Attach already validated attempt uploads using the existing media generation,
//! receipts, budgets, retention and content readers. No human identity is borrowed.
use super::generation::{Generation, JobError};
use super::{Error, Owner, Result, db, media, now, sql};
use serde_json::{Value, json};
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;

/// A store held at an earlier migration has no staged presentations.
async fn installed(
    tx: &mut Transaction<'_, Postgres>,
) -> std::result::Result<bool, crate::error::AppError> {
    sqlx::query_scalar("SELECT to_regclass('result_presentation_files') IS NOT NULL")
        .fetch_one(&mut **tx)
        .await
        .map_err(crate::error::db)
}

// Called under the presentation fence, before the result owner's node locks.
pub(crate) async fn lock_budgets(
    tx: &mut Transaction<'_, Postgres>,
    attempt: Uuid,
) -> std::result::Result<(), crate::error::AppError> {
    if !installed(tx).await? {
        return Ok(());
    }
    let project: Option<Uuid> = sqlx::query_scalar("SELECT (execution_spec#>>'{lifecycle,project_id}')::uuid FROM profiled_launches WHERE attempt_id=$1 AND EXISTS(SELECT 1 FROM result_presentation_files WHERE attempt_id=$1)")
        .bind(attempt).fetch_optional(&mut **tx).await.map_err(crate::error::db)?;
    if let Some(project) = project {
        db::budgets(tx, Some(project))
            .await
            .map_err(|_| crate::error::AppError::Internal)?;
    }
    Ok(())
}

pub(crate) async fn attach(
    state: &crate::AppState,
    tx: &mut Transaction<'_, Postgres>,
    report: Uuid,
    attempt: Uuid,
) -> std::result::Result<(), crate::error::AppError> {
    if !installed(tx).await? {
        return Ok(());
    }
    let staged: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM result_presentations WHERE attempt_id=$1)")
            .bind(attempt)
            .fetch_one(&mut **tx)
            .await
            .map_err(crate::error::db)?;
    if !staged {
        return Ok(());
    }
    let rows = sqlx::query("SELECT artifact_id,requirement_id,filename,kind,input_bytes,captured_at_ms FROM result_presentation_files WHERE attempt_id=$1 ORDER BY kind,artifact_id").bind(attempt).fetch_all(&mut **tx).await.map_err(crate::error::db)?;
    if !rows.is_empty() {
        let config = state
            .config
            .result_media
            .as_ref()
            .ok_or(crate::error::AppError::Internal)?;
        let owner = Owner::open(state.clone(), &config.root, config.storage_id)
            .await
            .map_err(|_| crate::error::AppError::Internal)?;
        let run = async {
            let (revision,spec): (String,Value) = sqlx::query_as("SELECT r.report_digest,l.execution_spec FROM profiled_result_reports r JOIN profiled_launches l USING(attempt_id) WHERE report_id=$1").bind(report).fetch_one(&mut **tx).await.map_err(sql)?;
            let binding: media::ReportBinding = serde_json::from_value(json!({"coverage":"recorded_legacy_native_only","report_id":report,"report_revision":revision,"project_id":spec["lifecycle"]["project_id"],"task_id":spec["task"]["task_id"],"attempt_id":attempt,"source":{"repository_id":spec["source"]["repository_id"],"base":spec["source"]["resolved_object"]}})).map_err(|_| Error::Owner)?;
            let policy: aq_dashboard_contract::feedback_contract::CapturePolicy =
                serde_json::from_value(
                    sqlx::query_scalar(
                        "SELECT capture_policy FROM result_presentations WHERE attempt_id=$1",
                    )
                    .bind(attempt)
                    .fetch_one(&mut **tx)
                    .await
                    .map_err(sql)?,
                )
                .map_err(|_| Error::Owner)?;
            db::budgets(tx, Some(binding.project_id.as_uuid())).await?;
            let mut poster = None;
            // MP4 receipts require a PNG poster. If no image was requested,
            // retain a neutral poster using exactly the same PNG pipeline.
            if rows.iter().all(|r| r.get::<String, _>("kind") != "image") {
                let mut poster_id = *attempt.as_bytes();
                poster_id[0] ^= 128;
                let id = Uuid::from_bytes(poster_id);
                let bytes = neutral_poster()?;
                let req = request(
                    id,
                    "video-poster.png".into(),
                    &bytes,
                    media::MediaKind::Image,
                    None,
                    None,
                )?;
                let preview = owner
                    .import(tx, attempt, &binding, req, bytes, None)
                    .await?;
                poster = Some((id, preview));
            }
            for row in rows {
                let id = row.get("artifact_id");
                let requirement_id: String = row.get("requirement_id");
                let r = policy
                    .requirements
                    .iter()
                    .find(|r| r.id == requirement_id)
                    .ok_or(Error::Owner)?;
                let kind = if row.get::<String, _>("kind") == "image" {
                    media::MediaKind::Image
                } else {
                    media::MediaKind::Video
                };
                let capture = serde_json::from_value(json!({"scenario":r.scenario,"environment":r.environment,"viewport":r.viewport,"claimed_source":binding.source.base,"captured_at_ms":row.get::<i64,_>("captured_at_ms")})).map_err(|_| Error::Owner)?;
                let bytes: Vec<u8> = row.get("input_bytes");
                let req = request(
                    id,
                    row.get("filename"),
                    &bytes,
                    kind,
                    Some(capture),
                    if kind == media::MediaKind::Video {
                        poster.as_ref().map(|p| p.0)
                    } else {
                        None
                    },
                )?;
                let preview = owner
                    .import(tx, attempt, &binding, req, bytes, poster.clone())
                    .await?;
                if kind == media::MediaKind::Image {
                    poster = Some((id, preview));
                }
            }
            Ok::<_, Error>(())
        };
        run.await.map_err(|e| {
            tracing::warn!(error=%e,"presentation attachment failed");
            crate::error::AppError::Internal
        })?;
    }
    sqlx::query("UPDATE result_presentations SET report_id=$2 WHERE attempt_id=$1")
        .bind(attempt)
        .bind(report)
        .execute(&mut **tx)
        .await
        .map_err(crate::error::db)?;
    // Raw staging bytes have no independent lifetime after transfer.
    sqlx::query("DELETE FROM result_presentation_files WHERE attempt_id=$1")
        .bind(attempt)
        .execute(&mut **tx)
        .await
        .map_err(crate::error::db)?;
    Ok(())
}
fn neutral_poster() -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut bytes, 1, 1);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().map_err(|_| Error::Owner)?;
        writer
            .write_image_data(&[32, 32, 32, 255])
            .map_err(|_| Error::Owner)?;
    }
    Ok(bytes)
}
fn request(
    id: Uuid,
    filename: String,
    bytes: &[u8],
    kind: media::MediaKind,
    capture: Option<media::Capture>,
    poster: Option<Uuid>,
) -> Result<media::UploadCreate> {
    let req = media::UploadCreate {
        operation_id: media::Id::new(id).map_err(|_| Error::Invalid)?,
        input_digest: media::Digest::of(bytes),
        input_bytes: bytes.len() as u64,
        filename,
        capture,
        media: kind,
        poster_artifact_id: poster
            .map(media::Id::new)
            .transpose()
            .map_err(|_| Error::Invalid)?,
    };
    use media::Validate;
    req.validate().map_err(|_| Error::Invalid)?;
    Ok(req)
}
impl Owner {
    async fn import(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        attempt: Uuid,
        binding: &media::ReportBinding,
        request: media::UploadCreate,
        bytes: Vec<u8>,
        poster: Option<(Uuid, media::Variant)>,
    ) -> Result<media::Variant> {
        db::capacity(tx, binding.project_id.as_uuid()).await?;
        let id = request.operation_id.as_uuid();
        let at = now(&self.state)?;
        let upload = at + self.limits.upload_ttl_ms;
        let retain = at + self.limits.retention_ms;
        let raw = media::canonical_bytes(&request).map_err(|_| Error::Invalid)?;
        sqlx::query("INSERT INTO result_media_intents(operation_id,actor_id,actor_identity,report_id,report_revision,project_id,report_binding,storage_id,rendering_policy,admission_limits,request_bytes,request_digest,input_digest,input_bytes,filename,capture,state,created_at_ms,upload_expires_at_ms,retain_until_ms,transition_at_ms,reserved_bytes,file_generation) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,'reserved',$17,$18,$19,$17,10485760,$1)")
            .bind(id).bind(attempt).bind(json!({"attempt_id":attempt})).bind(binding.report_id.as_uuid()).bind(binding.report_revision.as_str()).bind(binding.project_id.as_uuid()).bind(json!(binding)).bind(self.root.id).bind(request.media.policy().as_str()).bind(json!(self.limits)).bind(&raw).bind(media::Digest::of(&raw).as_str()).bind(request.input_digest.as_str()).bind(request.input_bytes as i64).bind(&request.filename).bind(json!(request.capture)).bind(at as i64).bind(upload as i64).bind(retain as i64).execute(&mut **tx).await.map_err(sql)?;
        let root = self.root.clone();
        let input = request.input_digest.clone();
        let kind = request.media;
        let generation = Generation {
            id,
            kind,
            input: input.clone(),
            size: bytes.len(),
            limits: self.limits.clone(),
        };
        let (prepared, charge) = tokio::task::spawn_blocking(move || {
            let _guard = root.active(id, true)?;
            if root.generation(id, true).is_err() {
                root.remove(id, false)?;
                root.receive(id, kind, &bytes, &input)?;
            }
            generation.finalize(&root, poster).map_err(|e| match e {
                JobError::Storage(e) => e,
                JobError::Reject(_) => Error::Invalid,
            })
        })
        .await
        .map_err(|_| Error::Storage)??;
        let finished = now(&self.state)?;
        sqlx::query("UPDATE result_media_intents SET state='received',received_at_ms=$2,transition_at_ms=$2 WHERE operation_id=$1").bind(id).bind(finished as i64).execute(&mut **tx).await.map_err(sql)?;
        let lease = Uuid::new_v4();
        sqlx::query("UPDATE result_media_intents SET state='finalizing',processing_attempts=1,lease_id=$2,lease_expires_at_ms=$3,transition_at_ms=$4 WHERE operation_id=$1").bind(id).bind(lease).bind(upload as i64).bind(finished as i64).execute(&mut **tx).await.map_err(sql)?;
        let receipt = prepared
            .receipt_bytes(media::ReceiptSource {
                artifact: id,
                uploader: attempt,
                binding,
                request: &request,
                kind,
                retained_at_ms: finished,
                retain_until_ms: retain,
            })
            .map_err(|_| Error::Owner)?;
        sqlx::query("UPDATE result_media_intents SET state='retained',receipt_bytes=$2,receipt_digest=$3,reserved_bytes=0,retained_bytes=$4,lease_id=NULL,lease_expires_at_ms=NULL,transition_at_ms=$5 WHERE operation_id=$1").bind(id).bind(&receipt).bind(media::Digest::of(&receipt).as_str()).bind(charge as i64).bind(finished as i64).execute(&mut **tx).await.map_err(sql)?;
        Ok(prepared.descriptors().1.clone())
    }
}
