//! Sign-in state of each configured credential: whether the provider accepted
//! its newest stored login recently (`verified`), refused it (`needs_reload`),
//! or neither is known (`unknown`, with the reason). The state is derived from
//! evidence the server already keeps, per login lineage:
//!
//! - `credential_login_validations`: the last time a read-only provider probe
//!   accepted the lineage's newest login ([`crate::rotation::reload`],
//!   [`validate_if_due`]). An operator version (reload or import) deletes it,
//!   because the new login has not been probed yet; a refresh keeps it.
//! - `credential_login_states`: the provider refused the newest login
//!   (`provider.credential.report_rejection`, or a probe answer); any newer
//!   stored version deletes it.
//!
//! Verification evidence is fresh for [`FRESH_FOR_MS`]; older evidence reads
//! as `unknown` (`evidence_stale`), and the server re-probes a login once its
//! evidence is [`REVALIDATE_AFTER_MS`] old. Readers get the evidence time and
//! the bound, so a client can apply it to its own clock too. Nothing here
//! returns, logs or stores login bytes or provider response text.
use crate::{
    Error, head, head_digest, identity, lineage_locked, read,
    rotation::{self, Rejection, probe},
    source_or_configured,
};
use aq_intelligence_config::LoadedRegistry;
use serde::Serialize;

/// Version of the sign-in object served by the provider APIs.
pub const CONTRACT: &str = "provider-sign-in-1";
/// How long the provider's acceptance of a login counts as `verified`.
pub const FRESH_FOR_MS: i64 = 30 * 60 * 1000;
/// Evidence older than this is renewed by the server's next probe pass.
pub const REVALIDATE_AFTER_MS: i64 = 10 * 60 * 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// The provider accepted the newest stored login within the bound.
    Verified,
    /// The provider refused the newest stored login; a newer login (reload or
    /// import) is needed. Not selected until then.
    NeedsReload,
    /// No current evidence either way; `reason` says why.
    Unknown,
}
impl State {
    pub fn code(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::NeedsReload => "needs_reload",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// `needs_reload`: the provider's refusal.
    RefreshTokenReused,
    InvalidGrant,
    /// `unknown`: an API key or a credential-free endpoint has no sign-in.
    NotALogin,
    /// `unknown`: no login is stored (an upload-only record before its first
    /// import, or a source file that was missing at startup).
    NoLogin,
    /// `unknown`: the provider has no qualified read-only probe (Google).
    NoLiveProbe,
    /// `unknown`: the newest login has not been probed yet, or the last
    /// probe did not get an answer.
    NotValidated,
    /// `unknown`: the last acceptance is older than [`FRESH_FOR_MS`].
    EvidenceStale,
}
impl Reason {
    pub fn code(self) -> &'static str {
        match self {
            Self::RefreshTokenReused => "refresh_token_reused",
            Self::InvalidGrant => "invalid_grant",
            Self::NotALogin => "not_a_login",
            Self::NoLogin => "no_login",
            Self::NoLiveProbe => "no_live_probe",
            Self::NotValidated => "not_validated",
            Self::EvidenceStale => "evidence_stale",
        }
    }
}
impl From<Rejection> for Reason {
    fn from(rejection: Rejection) -> Self {
        match rejection {
            Rejection::RefreshTokenReused => Self::RefreshTokenReused,
            Rejection::InvalidGrant => Self::InvalidGrant,
        }
    }
}

/// The sign-in state of one credential. Public metadata only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct SignIn {
    pub state: State,
    /// Null when `verified`.
    pub reason: Option<Reason>,
    /// When the evidence was observed (server clock, Unix ms): the provider's
    /// acceptance (`verified`, or stale `unknown`) or refusal (`needs_reload`).
    pub evidence_at_ms: Option<i64>,
    /// When acceptance evidence stops counting (`evidence_at_ms` plus
    /// [`FRESH_FOR_MS`]). Null for a refusal, which holds until a newer login
    /// is stored, and without acceptance evidence.
    pub fresh_until_ms: Option<i64>,
}

/// What the server knows about one credential's login.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Evidence {
    /// A subscription login (not an API key or local endpoint).
    pub login: bool,
    /// A login is stored to serve (a source file at startup or an import).
    pub stored: bool,
    /// The provider has a read-only live probe ([`probe::live`]).
    pub live_probe: bool,
    pub rejection: Option<(Rejection, i64)>,
    pub validated_at_ms: Option<i64>,
}

/// The state `evidence` supports at `now_ms`.
pub fn derive(evidence: Evidence, now_ms: i64) -> SignIn {
    let unknown = |reason, at: Option<i64>| SignIn {
        state: State::Unknown,
        reason: Some(reason),
        evidence_at_ms: at,
        fresh_until_ms: at.map(|at| at.saturating_add(FRESH_FOR_MS)),
    };
    if !evidence.login {
        return unknown(Reason::NotALogin, None);
    }
    if let Some((rejection, at)) = evidence.rejection {
        return SignIn {
            state: State::NeedsReload,
            reason: Some(rejection.into()),
            evidence_at_ms: Some(at),
            fresh_until_ms: None,
        };
    }
    if !evidence.stored {
        return unknown(Reason::NoLogin, None);
    }
    if !evidence.live_probe {
        return unknown(Reason::NoLiveProbe, None);
    }
    match evidence.validated_at_ms {
        None => unknown(Reason::NotValidated, None),
        Some(at) if at.saturating_add(FRESH_FOR_MS) <= now_ms => {
            unknown(Reason::EvidenceStale, Some(at))
        }
        Some(at) => SignIn {
            state: State::Verified,
            reason: None,
            evidence_at_ms: Some(at),
            fresh_until_ms: Some(at.saturating_add(FRESH_FOR_MS)),
        },
    }
}

/// Whether the sign-in evidence table exists (frozen migration fixtures
/// predate it).
pub(crate) async fn has_validations(conn: &mut sqlx::PgConnection) -> Result<bool, Error> {
    Ok(
        sqlx::query_scalar("SELECT to_regclass('credential_login_validations') IS NOT NULL")
            .fetch_one(&mut *conn)
            .await?,
    )
}

/// The evidence for each configured credential, in registry order.
pub async fn evidence(
    conn: &mut sqlx::PgConnection,
    loaded: &LoadedRegistry,
) -> Result<Vec<Evidence>, Error> {
    let tables = has_validations(conn).await?;
    let mut all = Vec::with_capacity(loaded.credentials.len());
    for (index, credential) in loaded.credentials.iter().enumerate() {
        let configured = loaded.config.credentials.get(index).ok_or(Error::Store)?;
        let mut evidence = Evidence {
            login: configured.kind == aq_selection::CredentialKind::SubscriptionLogin,
            live_probe: probe::live(&credential.provider),
            ..Evidence::default()
        };
        let base = loaded.fingerprints.get(index).and_then(Option::as_deref);
        if let (true, true, Some(base)) = (evidence.login, tables, base) {
            let (reason, marked_at_ms, validated_at_ms, head): (
                Option<String>,
                Option<i64>,
                Option<i64>,
                bool,
            ) = sqlx::query_as(
                "SELECT s.reason, s.marked_at_ms,
                        (SELECT validated_at_ms FROM credential_login_validations
                         WHERE credential_identity=$1 AND credential_revision=$2 AND base_digest=$3),
                        EXISTS(SELECT 1 FROM credential_material_revisions
                               WHERE credential_identity=$1 AND credential_revision=$2 AND base_digest=$3)
                 FROM (SELECT 1) one
                 LEFT JOIN credential_login_states s
                   ON s.credential_identity=$1 AND s.credential_revision=$2 AND s.base_digest=$3",
            )
            .bind(identity(&credential.profile))
            .bind(credential.revision as i64)
            .bind(base)
            .fetch_one(&mut *conn)
            .await?;
            evidence.rejection = match (reason, marked_at_ms) {
                (Some(reason), Some(at)) => {
                    Some((Rejection::from_code(&reason).ok_or(Error::Store)?, at))
                }
                _ => None,
            };
            evidence.validated_at_ms = validated_at_ms;
            evidence.stored = configured.secret_file.is_some() || head;
        }
        all.push(evidence);
    }
    Ok(all)
}

/// The sign-in state of each configured credential at `now_ms`, in registry
/// order.
pub async fn states(
    conn: &mut sqlx::PgConnection,
    loaded: &LoadedRegistry,
    now_ms: i64,
) -> Result<Vec<SignIn>, Error> {
    Ok(evidence(conn, loaded)
        .await?
        .into_iter()
        .map(|e| derive(e, now_ms))
        .collect())
}

/// What one probe of a stored login found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Recorded as acceptance evidence.
    Verified,
    /// Recorded as a `needs_reload` mark.
    NeedsReload(Rejection),
    /// Nothing recorded: no answer, an answer that is not a refusal, no live
    /// probe or no login, or a newer login was stored during the probe.
    Unanswered,
}

/// Probes the newest stored login of credential `index` (an import, a
/// refreshed version, or the startup source file) with the provider's
/// read-only probe and records the answer. The network call holds no lock;
/// the answer is recorded only if that login is still the newest.
pub async fn validate(
    pool: &sqlx::PgPool,
    loaded: &LoadedRegistry,
    index: usize,
    now_ms: i64,
) -> Result<Outcome, Error> {
    let Some(credential) = loaded.credentials.get(index) else {
        return Ok(Outcome::Unanswered);
    };
    let Some(base) = rotation::markable(loaded, index) else {
        return Ok(Outcome::Unanswered);
    };
    if !probe::live(&credential.provider) {
        return Ok(Outcome::Unanswered);
    }
    let name = identity(&credential.profile);
    let lineage = read(pool, &name, credential.revision, base).await?;
    let source = (loaded.config.material_store.as_deref()).and_then(|dir| lineage.head_source(dir));
    if source.is_none() && loaded.config.credentials[index].stored_login() {
        return Ok(Outcome::Unanswered);
    }
    let probed = source.as_ref().map(|s| s.revision_id);
    // One small owner-only file, read in place, as the age check does.
    let Ok(login) = source_or_configured(loaded, index, source.as_ref()) else {
        return Ok(Outcome::Unanswered);
    };
    let answer = probe::validate(&credential.provider, login.bytes()).await;
    drop(login);
    let outcome = match answer {
        Ok(probe::Checked::Live) => Outcome::Verified,
        Err(rotation::ReloadError::NeedsReload(rejection)) => Outcome::NeedsReload(rejection),
        _ => return Ok(Outcome::Unanswered),
    };
    let mut tx = pool.begin().await?;
    let lineage = lineage_locked(&mut tx, &name, credential.revision, base).await?;
    if head(&lineage).map(|e| e.revision_id) != probed {
        return Ok(Outcome::Unanswered);
    }
    match outcome {
        Outcome::Verified => rotation::record_validation(&mut tx, &lineage, now_ms).await?,
        Outcome::NeedsReload(rejection) => {
            let digest = head_digest(&lineage).to_owned();
            rotation::mark_locked(&mut tx, &lineage, credential, rejection, &digest, now_ms).await?
        }
        Outcome::Unanswered => {}
    }
    tx.commit().await?;
    Ok(outcome)
}

/// Whether credential `index` is due for a probe: an enabled subscription
/// login with a live probe and a stored login, not refused, without
/// acceptance evidence younger than [`REVALIDATE_AFTER_MS`].
fn due(loaded: &LoadedRegistry, index: usize, evidence: &Evidence, now_ms: i64) -> bool {
    loaded.credentials[index].enabled
        && evidence.login
        && evidence.stored
        && evidence.live_probe
        && evidence.rejection.is_none()
        && evidence
            .validated_at_ms
            .is_none_or(|at| at.saturating_add(REVALIDATE_AFTER_MS) <= now_ms)
}

/// [`validate`] credential `index` when it is due, then its current state.
/// An import uses this, so a replayed import does not probe again.
pub async fn validate_if_due(
    pool: &sqlx::PgPool,
    loaded: &LoadedRegistry,
    index: usize,
    now_ms: i64,
) -> Result<SignIn, Error> {
    let mut conn = pool.acquire().await?;
    let before = evidence(&mut conn, loaded).await?;
    drop(conn);
    let Some(evidence) = before.get(index) else {
        return Err(Error::Store);
    };
    if due(loaded, index, evidence, now_ms) {
        validate(pool, loaded, index, now_ms).await?;
    }
    let mut conn = pool.acquire().await?;
    let after = states(&mut conn, loaded, now_ms).await?;
    after.get(index).copied().ok_or(Error::Store)
}

/// [`validate`] every credential that is due, as the server's timer does, so
/// imported logins and logins without a rotating source keep current
/// evidence. Returns how many probes were recorded; a failed read or probe is
/// retried at the next pass.
pub async fn validate_due(pool: &sqlx::PgPool, loaded: &LoadedRegistry, now_ms: i64) -> usize {
    let Ok(mut conn) = pool.acquire().await else {
        return 0;
    };
    let Ok(evidence) = evidence(&mut conn, loaded).await else {
        return 0;
    };
    drop(conn);
    let mut recorded = 0;
    for (index, evidence) in evidence.iter().enumerate() {
        if due(loaded, index, evidence, now_ms)
            && matches!(
                validate(pool, loaded, index, now_ms).await,
                Ok(Outcome::Verified | Outcome::NeedsReload(_))
            )
        {
            recorded += 1;
        }
    }
    recorded
}

#[cfg(test)]
mod tests {
    use super::*;

    fn login() -> Evidence {
        Evidence {
            login: true,
            stored: true,
            live_probe: true,
            ..Evidence::default()
        }
    }
    fn unknown(reason: Reason, at: Option<i64>) -> SignIn {
        SignIn {
            state: State::Unknown,
            reason: Some(reason),
            evidence_at_ms: at,
            fresh_until_ms: at.map(|at| at + FRESH_FOR_MS),
        }
    }

    #[test]
    fn acceptance_is_verified_only_while_fresh() {
        let at = 1_000_000;
        let accepted = Evidence {
            validated_at_ms: Some(at),
            ..login()
        };
        let verified = SignIn {
            state: State::Verified,
            reason: None,
            evidence_at_ms: Some(at),
            fresh_until_ms: Some(at + FRESH_FOR_MS),
        };
        assert_eq!(derive(accepted, at), verified);
        assert_eq!(derive(accepted, at + FRESH_FOR_MS - 1), verified);
        assert_eq!(
            derive(accepted, at + FRESH_FOR_MS),
            unknown(Reason::EvidenceStale, Some(at))
        );
        assert_eq!(derive(login(), at), unknown(Reason::NotValidated, None));
    }

    #[test]
    fn a_refusal_wins_over_acceptance_and_does_not_expire() {
        let refused = Evidence {
            validated_at_ms: Some(5),
            rejection: Some((Rejection::InvalidGrant, 7)),
            ..login()
        };
        let state = derive(refused, i64::MAX);
        assert_eq!(
            state,
            SignIn {
                state: State::NeedsReload,
                reason: Some(Reason::InvalidGrant),
                evidence_at_ms: Some(7),
                fresh_until_ms: None,
            }
        );
        assert_eq!(
            serde_json::to_value(state).unwrap(),
            serde_json::json!({"state": "needs_reload", "reason": "invalid_grant",
                "evidence_at_ms": 7, "fresh_until_ms": null})
        );
    }

    #[test]
    fn unknown_states_name_their_reason() {
        let cases = [
            (Evidence::default(), Reason::NotALogin),
            (
                Evidence {
                    stored: false,
                    ..login()
                },
                Reason::NoLogin,
            ),
            (
                Evidence {
                    live_probe: false,
                    validated_at_ms: Some(1),
                    ..login()
                },
                Reason::NoLiveProbe,
            ),
        ];
        for (evidence, reason) in cases {
            let state = derive(evidence, 10);
            assert_eq!(state, unknown(reason, None));
            assert_eq!(
                serde_json::to_value(state).unwrap()["reason"],
                reason.code()
            );
        }
        assert!(probe::live("openai") && probe::live("anthropic"));
        assert!(!probe::live("google") && !probe::live("ollama"));
    }
}
