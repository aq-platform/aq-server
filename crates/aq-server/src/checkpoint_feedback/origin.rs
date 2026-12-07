//! How a Results comment revision was authenticated, and the checkpoint
//! feedback it queues.
use crate::AppState;
use aq_supervisor_control::read::{self as delegation, DelegatedSupervisor};
use axum::{extract::FromRequestParts, http::request::Parts};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

/// The server's account of who wrote one comment revision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// The owner's own browser session: identity-verified, not delegated, and
    /// sent by the dashboard as a same-origin fetch. Browsers set the fetch
    /// metadata headers themselves; page script cannot, and neither the `aq`
    /// owner-mode client nor the supervisor bridge sends them.
    HumanSession,
    /// A supervisor acting as the owner through the owner bridge.
    Supervisor(Uuid),
    /// Anything else, such as an owner-mode client. Never human-attested.
    Unattested,
}
impl Origin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HumanSession => "human_session",
            Self::Supervisor(_) => "supervisor",
            Self::Unattested => "unattested",
        }
    }
    fn supervisor(self) -> Option<Uuid> {
        match self {
            Self::Supervisor(actor) => Some(actor),
            _ => None,
        }
    }
    /// Classify one request. Delegation wins over any header the caller sent.
    pub fn of(parts: &Parts) -> Self {
        if let Some(DelegatedSupervisor { actor_id, .. }) =
            delegation::delegated_supervisor(&parts.extensions)
        {
            return Self::Supervisor(actor_id);
        }
        if delegation::delegated(&parts.extensions).is_some() {
            return Self::Unattested;
        }
        let header = |name: &str| {
            parts
                .headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_ascii_lowercase)
        };
        let browser = header("sec-fetch-site").as_deref() == Some("same-origin")
            && matches!(
                header("sec-fetch-mode").as_deref(),
                Some("cors" | "same-origin")
            );
        // The command surface forwards a client's call with this header.
        let command = parts.headers.contains_key("x-aq-refusal-version");
        if browser && !command {
            Self::HumanSession
        } else {
            Self::Unattested
        }
    }
}

/// Extracts the request's [`Origin`]; never rejects.
pub struct CommentOrigin(pub Origin);
impl FromRequestParts<AppState> for CommentOrigin {
    type Rejection = std::convert::Infallible;
    async fn from_request_parts(parts: &mut Parts, _: &AppState) -> Result<Self, Self::Rejection> {
        Ok(Self(Origin::of(parts)))
    }
}

tokio::task_local! {
    static COMMENT_ORIGIN: Origin;
}
/// Run `f` (a Results feedback submission) with the request's origin, so the
/// comment writes it reaches can record it.
pub(crate) async fn with_origin<F: std::future::Future>(origin: Origin, f: F) -> F::Output {
    COMMENT_ORIGIN.scope(origin, f).await
}
/// The running request's origin. Outside [`with_origin`] only a bridged
/// supervisor is known; everything else is unattested.
pub(super) fn current() -> Origin {
    COMMENT_ORIGIN.try_with(|o| *o).unwrap_or_else(|_| {
        delegation::acting_supervisor()
            .map_or(Origin::Unattested, |s| Origin::Supervisor(s.actor_id))
    })
}

pub(super) async fn insert(
    tx: &mut Transaction<'_, Postgres>,
    comment: Uuid,
    revision: i64,
    origin: Origin,
) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO result_comment_origins(comment_id,revision,origin,supervisor_actor_id) VALUES($1,$2,$3,$4)")
        .bind(comment)
        .bind(revision)
        .bind(origin.as_str())
        .bind(origin.supervisor())
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Record the origin of a new comment revision on `report` at
/// `report_revision`, in the comment's transaction. A human revision is
/// queued for every pending checkpoint bound to that exact result revision.
pub(crate) async fn record_comment(
    tx: &mut Transaction<'_, Postgres>,
    comment: Uuid,
    revision: i64,
    (report, report_revision): (Uuid, &str),
    now_ms: i64,
) -> Result<(), sqlx::Error> {
    let origin = current();
    insert(tx, comment, revision, origin).await?;
    if origin != Origin::HumanSession {
        return Ok(());
    }
    sqlx::query("INSERT INTO checkpoint_feedback_deliveries(decision_id,comment_id,comment_revision,project_id,queued_at_ms) SELECT d.decision_id,$1,$2,d.project_id,$5 FROM question_checkpoints c JOIN question_decisions d USING(decision_id) WHERE c.report_id=$3 AND c.report_revision=$4 AND d.state='pending' AND d.expires_at_ms>$5 ON CONFLICT DO NOTHING")
        .bind(comment)
        .bind(revision)
        .bind(report)
        .bind(report_revision)
        .bind(now_ms)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request;

    fn parts(headers: &[(&str, &str)]) -> Parts {
        let mut request = Request::builder().uri("/api/v1/actions");
        for (k, v) in headers {
            request = request.header(*k, *v);
        }
        request.body(()).unwrap().into_parts().0
    }

    #[test]
    fn only_an_undelegated_same_origin_browser_fetch_is_a_human_session() {
        let browser = [
            ("sec-fetch-site", "same-origin"),
            ("sec-fetch-mode", "cors"),
        ];
        assert_eq!(Origin::of(&parts(&browser)), Origin::HumanSession);
        assert_eq!(Origin::of(&parts(&[])), Origin::Unattested);
        assert_eq!(
            Origin::of(&parts(&[
                ("sec-fetch-site", "cross-site"),
                ("sec-fetch-mode", "cors")
            ])),
            Origin::Unattested
        );
        let mut command = browser.to_vec();
        command.push(("x-aq-refusal-version", "1"));
        assert_eq!(Origin::of(&parts(&command)), Origin::Unattested);
        let actor = Uuid::from_u128(7);
        let mut delegated = parts(&browser);
        delegated.extensions.insert(DelegatedSupervisor {
            actor_id: actor,
            project_id: None,
        });
        assert_eq!(Origin::of(&delegated), Origin::Supervisor(actor));
        let mut owner_only = parts(&browser);
        owner_only.extensions.insert(delegation::ReadOwner {
            id: Uuid::from_u128(8),
            email: "owner@localhost".into(),
            issuer: None,
            subject: None,
        });
        assert_eq!(Origin::of(&owner_only), Origin::Unattested);
    }
}
