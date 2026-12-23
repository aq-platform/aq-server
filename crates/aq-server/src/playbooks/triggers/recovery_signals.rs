//! Host catalog 2.15.0's recovery events (task 3924b7cf), sent from the
//! recovery evidence that `recovery_repairs` keeps (`recovery_failure_evidence`):
//!
//! - `aq.recovery.failure_signature`: a signature with at least
//!   `repair_failure_count` episodes first seen within
//!   `repair_failure_window_ms`, the rule that files a repair task. Sent once
//!   per signature per window.
//! - `aq.recovery.no_progress`: an episode first seen at least
//!   `repair_no_progress_ms` ago and still seen within the slot report
//!   freshness window. Sent once per episode.
//!
//! `playbook_recovery_signals` records what each namespace sent, in the same
//! transaction as the sealed outbox row.
use super::*;
use aq_playbook_host::{FAILURE_SIGNATURE, NO_PROGRESS};
use serde_json::{Value, json};
use sqlx::Row;

/// The catalog's bounds on the payload's text fields.
const TEXT_BYTES: usize = 4096;
const CODE_BYTES: usize = 128;
/// The evidence rows a `failure_signature` carries (the catalog's bound).
const EVIDENCE_ROWS: i64 = 12;

fn bounded(text: &str, bytes: usize) -> String {
    let mut end = text.len().min(bytes);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

fn id(row: &sqlx::postgres::PgRow, column: &str) -> Value {
    row.get::<Option<Uuid>, _>(column)
        .map_or(Value::Null, |id| json!(id.to_string()))
}

fn ms(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

const SIGNATURES: &str = "
SELECT e.signature, min(e.code) AS code, min(e.cause) AS cause, count(*) AS episodes,
       min(e.first_seen_ms) AS first_seen_ms, max(e.last_seen_ms) AS last_seen_ms,
       (SELECT r.task_id FROM recovery_repairs r WHERE r.signature=e.signature) AS repair_task
FROM recovery_failure_evidence e
WHERE e.first_seen_ms >= $3
  AND NOT EXISTS (SELECT 1 FROM playbook_recovery_signals s
                  WHERE s.namespace_id=$1 AND s.generation=$2 AND s.signal='failure_signature'
                    AND s.key=e.signature AND s.emitted_at_ms > $3)
GROUP BY e.signature
HAVING count(*) >= $4
ORDER BY min(e.first_seen_ms), e.signature
LIMIT $5";

const EVIDENCE: &str = "
SELECT episode, node_id, slot, attempt_id, task_id, archive_id, first_seen_ms, last_seen_ms
FROM recovery_failure_evidence WHERE signature=$1 AND first_seen_ms >= $2
ORDER BY last_seen_ms DESC, episode LIMIT $3";

const STALLED: &str = "
SELECT e.episode, e.signature, e.code, e.cause, e.first_seen_ms, e.last_seen_ms, e.node_id,
       e.slot, e.attempt_id, e.task_id, e.archive_id,
       COALESCE(e.repair_task_id,
                (SELECT r.task_id FROM recovery_repairs r WHERE r.signature=e.signature)) AS repair_task
FROM recovery_failure_evidence e
WHERE e.first_seen_ms <= $3 AND e.last_seen_ms >= $4
  AND NOT EXISTS (SELECT 1 FROM playbook_recovery_signals s
                  WHERE s.namespace_id=$1 AND s.generation=$2 AND s.signal='no_progress'
                    AND s.key=e.episode)
ORDER BY e.first_seen_ms, e.episode
LIMIT $5";

const SENT: &str = "
INSERT INTO playbook_recovery_signals(namespace_id,generation,signal,key,emitted_at_ms)
VALUES($1,$2,$3,$4,$5)
ON CONFLICT (namespace_id,generation,signal,key) DO UPDATE SET emitted_at_ms=EXCLUDED.emitted_at_ms";

impl Service {
    /// Sends the due recovery events of every kind this namespace's catalog
    /// takes ([`aq_playbook_host::served_event`]), at most `limit` of each.
    pub async fn collect_recovery_signals(
        &self,
        owner: &RuntimeOwner,
        limit: u32,
    ) -> Result<usize> {
        let registry = self.registry();
        let signature = aq_playbook_host::served_event(registry, FAILURE_SIGNATURE).cloned();
        let stalled = aq_playbook_host::served_event(registry, NO_PROGRESS).cloned();
        if self.host.is_none() || (signature.is_none() && stalled.is_none()) || limit == 0 {
            return Ok(0);
        }
        let (limits, _) = aq_role_settings::supervisor_limits(&self.pool)
            .await
            .map_err(|_| Error::Unknown)?;
        let (now, ns) = (self.now()?, &self.namespace);
        let mut tx = self.tx().await?;
        self.runtime(&self.namespace_locked(&mut tx).await?, owner)?;
        let mut sent = 0;
        if let Some(contract) = signature {
            let window = now.saturating_sub(ms(limits.repair_failure_window_ms));
            let rows = sqlx::query(SIGNATURES)
                .bind(ns.namespace_id)
                .bind(ns.generation)
                .bind(window)
                .bind(i64::try_from(limits.repair_failure_count).unwrap_or(i64::MAX))
                .bind(i64::from(limit))
                .fetch_all(&mut *tx)
                .await?;
            for row in rows {
                let key: String = row.get("signature");
                let evidence = sqlx::query(EVIDENCE)
                    .bind(&key)
                    .bind(window)
                    .bind(EVIDENCE_ROWS)
                    .fetch_all(&mut *tx)
                    .await?
                    .iter()
                    .map(|e| {
                        json!({
                            "episode": bounded(e.get("episode"), TEXT_BYTES),
                            "node": id(e, "node_id"),
                            "slot": e.get::<Option<i32>, _>("slot"),
                            "attempt": id(e, "attempt_id"),
                            "task": id(e, "task_id"),
                            "archive_id": id(e, "archive_id"),
                            "first_seen_ms": e.get::<i64, _>("first_seen_ms").max(0),
                            "last_seen_ms": e.get::<i64, _>("last_seen_ms").max(0),
                        })
                    })
                    .collect::<Vec<_>>();
                let payload = json!({
                    "signature": bounded(&key, TEXT_BYTES),
                    "code": bounded(row.get("code"), CODE_BYTES),
                    "cause": bounded(row.get("cause"), TEXT_BYTES),
                    "episodes": i32::try_from(row.get::<i64, _>("episodes")).unwrap_or(i32::MAX),
                    "first_seen_ms": row.get::<i64, _>("first_seen_ms").max(0),
                    "last_seen_ms": row.get::<i64, _>("last_seen_ms").max(0),
                    "repair_task": id(&row, "repair_task"),
                    "evidence": evidence,
                });
                self.send_recovery_signal(
                    &mut tx,
                    &contract,
                    ("failure_signature", &key),
                    now,
                    payload,
                )
                .await?;
                sent += 1;
            }
        }
        if let Some(contract) = stalled {
            let fresh =
                i64::try_from(aq_machine_control::slot_availability::FRESH_MS).unwrap_or(i64::MAX);
            let rows = sqlx::query(STALLED)
                .bind(ns.namespace_id)
                .bind(ns.generation)
                .bind(now.saturating_sub(ms(limits.repair_no_progress_ms)))
                .bind(now.saturating_sub(fresh))
                .bind(i64::from(limit))
                .fetch_all(&mut *tx)
                .await?;
            for row in rows {
                let key: String = row.get("episode");
                let payload = json!({
                    "episode": bounded(&key, TEXT_BYTES),
                    "signature": bounded(row.get("signature"), TEXT_BYTES),
                    "code": bounded(row.get("code"), CODE_BYTES),
                    "cause": bounded(row.get("cause"), TEXT_BYTES),
                    "since_ms": row.get::<i64, _>("first_seen_ms").max(0),
                    "last_seen_ms": row.get::<i64, _>("last_seen_ms").max(0),
                    "node": id(&row, "node_id"),
                    "slot": row.get::<Option<i32>, _>("slot"),
                    "attempt": id(&row, "attempt_id"),
                    "task": id(&row, "task_id"),
                    "archive_id": id(&row, "archive_id"),
                    "repair_task": id(&row, "repair_task"),
                });
                self.send_recovery_signal(&mut tx, &contract, ("no_progress", &key), now, payload)
                    .await?;
                sent += 1;
            }
        }
        tx.commit().await?;
        Ok(sent)
    }

    /// Seals one recovery event and records that this namespace sent it.
    async fn send_recovery_signal(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        contract: &aq_playbook_host::model::EventContract,
        (signal, key): (&str, &str),
        now: i64,
        payload: Value,
    ) -> Result<()> {
        let ns = &self.namespace;
        // A signature may be sent again in a later window: its event id
        // names when; an episode is sent once.
        let occurrence = match signal {
            "failure_signature" => format!("{key}/{now}"),
            _ => key.to_owned(),
        };
        let event_id = aq_playbook_domain::stable_id(
            &contract.name,
            ns.namespace_id,
            ns.generation,
            &occurrence,
        )?;
        let event = EventEnvelope {
            producer: "aq.host.bridge@1".into(),
            event_id: event_id.to_string(),
            contract: ContractRef {
                name: contract.name.clone(),
                fingerprint: contract.fingerprint().map_err(|_| Error::Invalid)?,
            },
            scope: "project".into(),
            correlation: Default::default(),
            subject: None,
            revision: None,
            causation: None,
            occurred_at_ms: Some(now),
            observed_at_ms: Some(now),
            payload,
        };
        self.queue_occurrence(tx, event_id, &event).await?;
        sqlx::query(SENT)
            .bind(ns.namespace_id)
            .bind(ns.generation)
            .bind(signal)
            .bind(key)
            .bind(now)
            .execute(&mut **tx)
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_bounded_on_a_character_boundary() {
        assert_eq!(bounded("abc", 2), "ab");
        assert_eq!(bounded("é", 1), "");
        assert_eq!(bounded(&"é".repeat(3000), TEXT_BYTES).len(), TEXT_BYTES);
    }
}
