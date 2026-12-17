//! Explicit technical questions use the existing question/wait grant. The
//! source task publishes bounded evidence in its own comment thread.
use super::*;
use serde::Deserialize;

const PREFIX: &str = "AQ technical handoff v1\n";
const PUBLICATION_PREFIX: &str = "AQ technical evidence v1\n";

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Task {
    pub project_id: Uuid,
    pub task_id: Uuid,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Transfer {
    ToParent { parent_task_id: Uuid },
    FromPartner { partner: Task },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    pub transfer: Transfer,
    pub comment_id: Uuid,
    pub revision: i64,
    pub sha256: Option<String>,
}

impl Request {
    pub(super) fn parse(
        text: &str,
        shape: &QuestionShape,
        checkpoint: Option<&Checkpoint>,
    ) -> Result<Option<Self>> {
        let Some(json) = text.strip_prefix(PREFIX) else {
            return Ok(None);
        };
        if shape != &QuestionShape::default() || checkpoint.is_some() {
            return Err(QuestionError("invalid_request"));
        }
        Self::decode(json).map(Some)
    }

    pub(crate) fn from_text(text: &str) -> Result<Self> {
        Self::decode(
            text.strip_prefix(PREFIX)
                .ok_or(QuestionError("invalid_request"))?,
        )
    }

    fn decode(json: &str) -> Result<Self> {
        let request: Self =
            serde_json::from_str(json).map_err(|_| QuestionError("invalid_request"))?;
        let task_ok = match request.transfer {
            Transfer::ToParent { parent_task_id } => !parent_task_id.is_nil(),
            Transfer::FromPartner { partner } => {
                !partner.project_id.is_nil() && !partner.task_id.is_nil()
            }
        };
        if !task_ok
            || request.comment_id.is_nil()
            || request.revision < 1
            || request
                .sha256
                .as_deref()
                .is_some_and(|digest| !aq_wait_engine::question::valid_result_revision(digest))
        {
            return Err(QuestionError("invalid_request"));
        }
        Ok(request)
    }

    pub(super) async fn register(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        decision: Uuid,
    ) -> Result<()> {
        sqlx::query("INSERT INTO supervisor_technical_handoffs(decision_id,source_comment_id,next_check_ms) VALUES($1,$2,0)")
            .bind(decision)
            .bind(self.comment_id)
            .execute(&mut **tx)
            .await?;
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Publication {
    pub recipient: Task,
    pub evidence: String,
    pub sha256: String,
}

impl Publication {
    pub(crate) fn verified(
        text: &str,
        recipient: Task,
        expected_sha256: Option<&str>,
    ) -> Option<Self> {
        use sha2::Digest as _;
        let publication: Self =
            serde_json::from_str(text.strip_prefix(PUBLICATION_PREFIX)?).ok()?;
        let evidence = publication.evidence.as_bytes();
        (publication.recipient == recipient
            && !publication.evidence.trim().is_empty()
            && !publication.evidence.contains('\0')
            && evidence.len() <= 14_000
            && expected_sha256.is_none_or(|digest| digest == publication.sha256)
            && hex::encode(sha2::Sha256::digest(evidence)) == publication.sha256)
            .then_some(publication)
    }
}
