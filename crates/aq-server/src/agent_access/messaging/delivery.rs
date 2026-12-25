//! Delivery state of session mail, reported apart from its acceptance.
//!
//! Acceptance (`queued`, an action's `confirmed`) only says the message is in the
//! session mailbox. Delivery is the worker's claim, its handoff to the harness and
//! the agent's own receipt. Session mail records its delivery intent for the exact
//! recipient attempt when it is accepted, so an unclaimed message is visible as a
//! `pending` delivery row rather than as no row at all.
use super::*;
use aq_dashboard_contract::action_contract::{DeliveryReason, DeliveryState, MessageDelivery};
use chrono::{DateTime, SecondsFormat, Utc};

/// A message no worker has claimed this long after acceptance is reported
/// `expired` with reason `not_claimed`. The report changes nothing: a later
/// claim still delivers it.
pub(crate) const CLAIM_BOUND_MS: i64 = 120_000;

/// Record the pending delivery of session mail to its exact recipient attempt.
/// `node_poll` hands out this same delivery ID.
pub(super) async fn record_intent(
    tx: &mut Transaction<'_, Postgres>,
    message: Uuid,
    attempt: Uuid,
    at: u64,
) -> Result<()> {
    sqlx::query("INSERT INTO mailbox_deliveries(delivery_id,message_id,attempt_id,disposition,updated_at_ms) VALUES($1,$2,$3,'pending',$4) ON CONFLICT(message_id,attempt_id) DO NOTHING")
        .bind(Uuid::new_v4())
        .bind(message)
        .bind(attempt)
        .bind(at as i64)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Durable facts about one session message for its recipient attempt.
#[derive(Debug, Default, Clone)]
pub(crate) struct Evidence {
    pub created_at_ms: i64,
    /// Node delivery disposition and when it was recorded.
    pub delivery: Option<(String, i64)>,
    /// Agent receipt disposition and when it was acknowledged.
    pub receipt: Option<(String, i64)>,
    pub inbox_only: bool,
    /// The recipient attempt's launch binding is revoked or gone.
    pub ended: bool,
}

fn rfc3339(ms: i64) -> Option<String> {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .map(|t| t.to_rfc3339_opts(SecondsFormat::Millis, true))
}

/// The delivery state an owner or supervisor sees for `evidence` at `now_ms`.
pub(crate) fn project(message_id: Uuid, e: &Evidence, now_ms: i64) -> Option<MessageDelivery> {
    use DeliveryReason as R;
    use DeliveryState as S;
    let deadline = e.created_at_ms.saturating_add(CLAIM_BOUND_MS);
    let delivery = e.delivery.as_ref().map(|(d, at)| (d.as_str(), *at));
    let (state, reason, at) = match (&e.receipt, delivery) {
        (Some((_, at)), _) => (S::Delivered, None, Some(*at)),
        (None, Some(("handed_to_harness", at))) => (S::HandedToHarness, None, Some(at)),
        (None, Some(("delivery_unknown", at))) => (S::Failed, Some(R::DeliveryUnknown), Some(at)),
        (None, Some(("stale", at))) => (S::Failed, Some(R::AttemptEnded), Some(at)),
        _ if e.inbox_only => (S::Held, Some(R::InboxOnly), None),
        _ if e.ended => (S::Failed, Some(R::AttemptEnded), None),
        (None, Some(("received_by_node", at))) => (S::Claimed, None, Some(at)),
        _ if now_ms >= deadline => (S::Expired, Some(R::NotClaimed), Some(deadline)),
        _ => (S::Queued, None, None),
    };
    Some(MessageDelivery {
        message_id,
        state,
        reason,
        receipt: e.receipt.as_ref().map(|(r, _)| r.clone()),
        accepted_at: rfc3339(e.created_at_ms)?,
        claim_deadline: rfc3339(deadline)?,
        updated_at: at.and_then(rfc3339),
    })
}

/// Evidence columns for messages `m` addressed to attempt `$1`.
const EVIDENCE_SQL: &str = "SELECT m.message_id,m.created_at_ms,d.disposition AS delivery,d.updated_at_ms AS delivery_at,r.disposition AS receipt,r.acknowledged_at_ms AS receipt_at,COALESCE(n.inbox_only,FALSE) AS inbox_only,COALESCE(b.revoked,TRUE) AS ended FROM mailbox_messages m LEFT JOIN mailbox_deliveries d ON d.message_id=m.message_id AND d.attempt_id=$1 LEFT JOIN mailbox_receipts r ON r.message_id=m.message_id AND r.attempt_id=$1 LEFT JOIN stall_nudges n ON n.message_id=m.message_id LEFT JOIN agent_launch_bindings b ON b.attempt_id=$1";

fn evidence(row: &sqlx::postgres::PgRow) -> Evidence {
    let pair = |kind: &str, at: &str| {
        row.get::<Option<String>, _>(kind)
            .zip(row.get::<Option<i64>, _>(at))
    };
    Evidence {
        created_at_ms: row.get("created_at_ms"),
        delivery: pair("delivery", "delivery_at"),
        receipt: pair("receipt", "receipt_at"),
        inbox_only: row.get("inbox_only"),
        ended: row.get("ended"),
    }
}

/// Delivery of one session-addressed message; `None` for any other recipient.
pub(crate) async fn of_message(
    conn: &mut sqlx::PgConnection,
    message: Uuid,
    now_ms: i64,
) -> std::result::Result<Option<MessageDelivery>, sqlx::Error> {
    let attempt: Option<Option<String>> = sqlx::query_scalar("SELECT recipient->>'attempt_id' FROM mailbox_messages WHERE message_id=$1 AND recipient->>'kind'='session'")
        .bind(message)
        .fetch_optional(&mut *conn)
        .await?;
    let Some(attempt) = attempt.flatten().and_then(|a| a.parse::<Uuid>().ok()) else {
        return Ok(None);
    };
    let row = sqlx::query(&format!("{EVIDENCE_SQL} WHERE m.message_id=$2"))
        .bind(attempt)
        .bind(message)
        .fetch_optional(&mut *conn)
        .await?;
    Ok(row.and_then(|r| project(message, &evidence(&r), now_ms)))
}

/// The newest `limit` messages in an attempt's session mailbox, newest first.
pub(crate) async fn of_session(
    conn: &mut sqlx::PgConnection,
    attempt: Uuid,
    now_ms: i64,
    limit: i64,
) -> std::result::Result<Vec<MessageDelivery>, sqlx::Error> {
    let binding: Option<Value> =
        sqlx::query_scalar("SELECT binding FROM agent_launch_bindings WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_optional(&mut *conn)
            .await?;
    let Some(key) = binding
        .and_then(|b| recipients(&b).ok())
        .and_then(|[_, session]| session.key().ok())
    else {
        return Ok(vec![]);
    };
    let rows = sqlx::query(&format!(
        "{EVIDENCE_SQL} WHERE m.mailbox_key=$2 ORDER BY m.cursor DESC LIMIT $3"
    ))
    .bind(attempt)
    .bind(key)
    .bind(limit)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows
        .iter()
        .filter_map(|r| project(r.get("message_id"), &evidence(r), now_ms))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(e: Evidence, now: i64) -> (DeliveryState, Option<DeliveryReason>) {
        let d = project(Uuid::nil(), &e, now).unwrap();
        (d.state, d.reason)
    }
    fn with(delivery: &str) -> Evidence {
        Evidence {
            created_at_ms: 1_000,
            delivery: Some((delivery.into(), 2_000)),
            ..Evidence::default()
        }
    }

    #[test]
    fn acceptance_is_queued_until_the_claim_bound_then_expires_with_a_reason() {
        use DeliveryState as S;
        let pending = with("pending");
        assert_eq!(state(pending.clone(), 1_000), (S::Queued, None));
        assert_eq!(
            state(pending.clone(), 1_000 + CLAIM_BOUND_MS - 1),
            (S::Queued, None)
        );
        let expired = project(Uuid::nil(), &pending, 1_000 + CLAIM_BOUND_MS).unwrap();
        assert_eq!(expired.state, S::Expired);
        assert_eq!(expired.reason, Some(DeliveryReason::NotClaimed));
        assert_eq!(expired.claim_deadline, "1970-01-01T00:02:01.000Z");
        // Mail accepted before intents were recorded has no row at all.
        let legacy = Evidence {
            created_at_ms: 1_000,
            ..Evidence::default()
        };
        assert_eq!(state(legacy, 1_000 + CLAIM_BOUND_MS).0, S::Expired);
    }

    #[test]
    fn worker_and_agent_evidence_move_delivery_on_and_name_failures() {
        use DeliveryReason as R;
        use DeliveryState as S;
        let late = 1_000 + 10 * CLAIM_BOUND_MS;
        assert_eq!(state(with("received_by_node"), late), (S::Claimed, None));
        assert_eq!(
            state(with("handed_to_harness"), late),
            (S::HandedToHarness, None)
        );
        assert_eq!(
            state(with("delivery_unknown"), late),
            (S::Failed, Some(R::DeliveryUnknown))
        );
        assert_eq!(
            state(with("stale"), late),
            (S::Failed, Some(R::AttemptEnded))
        );
        let ended = Evidence {
            ended: true,
            ..with("pending")
        };
        assert_eq!(state(ended, 1_000), (S::Failed, Some(R::AttemptEnded)));
        let held = Evidence {
            inbox_only: true,
            ..with("pending")
        };
        assert_eq!(state(held, 1_000), (S::Held, Some(R::InboxOnly)));
        let read = Evidence {
            receipt: Some(("read".into(), 3_000)),
            ..with("handed_to_harness")
        };
        let d = project(Uuid::nil(), &read, late).unwrap();
        assert_eq!((d.state, d.reason), (S::Delivered, None));
        assert_eq!(d.receipt.as_deref(), Some("read"));
        assert_eq!(d.updated_at.as_deref(), Some("1970-01-01T00:00:03.000Z"));
    }
}
