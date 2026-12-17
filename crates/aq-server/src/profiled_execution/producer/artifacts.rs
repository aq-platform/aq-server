use super::refused;
use crate::{
    AppState,
    error::AppError,
    profiled_execution::artifacts::{self, OwnerKind},
};
use aq_admission::{ArtifactRef, Digest, RetainedArtifact, Text};
use aq_profiled_state::inline_artifact::offer::Admission;
pub(super) use aq_profiled_state::inline_artifact::offer::ArtifactBody;
use serde::Serialize;
use uuid::Uuid;
pub fn canonical(value: &impl Serialize) -> Result<Vec<u8>, AppError> {
    let mut value = serde_json::to_value(value).map_err(|_| AppError::Internal)?;
    value.sort_all_objects();
    serde_json::to_vec(&value).map_err(|_| AppError::Internal)
}
pub fn reference(prefix: &str, bytes: &[u8]) -> Result<ArtifactRef, AppError> {
    let digest = Digest::of(bytes);
    Ok(ArtifactRef {
        id: Text::new(format!("{prefix}/{}", digest.as_str()))
            .map_err(|_| refused("retained artifact id text"))?,
        version: Text::new("1").map_err(|_| refused("retained artifact version text"))?,
        digest,
    })
}
pub struct RetainedSet {
    pub entries: Vec<(Uuid, RetainedArtifact)>,
    pub project: Uuid,
    pub until: u64,
    pub stage: Option<Uuid>,
}
impl RetainedSet {
    pub fn new(project: Uuid, until: u64) -> Self {
        Self {
            entries: vec![],
            project,
            until,
            stage: None,
        }
    }
    pub async fn retain(
        &mut self,
        state: &AppState,
        owner: OwnerKind,
        body: ArtifactBody<'_>,
    ) -> Result<RetainedArtifact, AppError> {
        match body.admission(&self.entries) {
            Admission::New => {}
            Admission::Replay(old) => return Ok(old.clone()),
            Admission::Refused => return Err(refused("retained artifact admission")),
        }
        let request = retain_request(self.project, self.until, owner, body)?;
        let id = request.artifact_id;
        let retained = artifacts::retain_for(state, request, self.stage).await?;
        self.entries.push((id, retained.clone()));
        Ok(retained)
    }
    pub fn descriptors(&self) -> Vec<RetainedArtifact> {
        self.entries.iter().map(|(_, r)| r.clone()).collect()
    }
}

pub(super) fn retain_request(
    project: Uuid,
    until: u64,
    owner: OwnerKind,
    body: ArtifactBody<'_>,
) -> Result<artifacts::Retain<'_>, AppError> {
    let ArtifactBody {
        kind,
        artifact,
        bytes,
    } = body;
    let artifact_id = Uuid::new_v5(
        &Uuid::from_bytes(*b"aq-offer-retain!"),
        &canonical(&(project, &artifact, kind, until))?,
    );
    Ok(artifacts::Retain {
        artifact_id,
        project_id: project,
        owner,
        artifact,
        kind,
        bytes,
        retain_until_ms: until,
    })
}
