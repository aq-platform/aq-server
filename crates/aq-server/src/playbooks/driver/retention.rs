//! Rolling deletion outside the driver gate, and what an operator reads of it
//! and of the driver's capacity in `playbook.status` (task 38ec75aa).
//!
//! A deletion pass used to run inside the quantum, holding the gate that
//! admits, delivers and ticks runs, and its statement timeout read as the
//! quantum's `playbook_capacity_exhausted`. It now runs after the gate is
//! released, one pass at a time on its own gate, and its failure is only
//! reported.
use super::*;
use aq_playbook_host::retention::TABLES;

/// When and why a quantum's capacity was last exhausted, and how often.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub(super) struct Capacity {
    /// Whether the last quantum was refused or cut short for capacity.
    last_quantum_exhausted: bool,
    /// Quanta refused or cut short for capacity since start.
    exhausted_quanta: u64,
    last_exhausted_at_ms: Option<i64>,
    /// What held it: the stages refused for capacity, or the driver gate and
    /// who held it (a quantum, a schedule write, a manual admission).
    last_exhausted_reason: Option<String>,
}

impl Driver {
    /// Takes the driver gate for `holder`. Refused, with who holds it, while
    /// another holds it: the gate admits no waiter queue.
    pub(super) fn try_gate(
        &self,
        holder: &'static str,
    ) -> std::result::Result<tokio::sync::MutexGuard<'_, i64>, String> {
        match self.gate.try_lock() {
            Ok(guard) => {
                self.held_gate(holder);
                Ok(guard)
            }
            Err(_) => {
                let held = self.gate_holder.lock().map(|h| *h).unwrap_or("unknown");
                Err(format!("the driver gate, held by {held}"))
            }
        }
    }
    /// [`Self::try_gate`], refused as `playbook_capacity_exhausted`.
    pub(super) fn enter_gate(
        &self,
        holder: &'static str,
    ) -> Result<tokio::sync::MutexGuard<'_, i64>> {
        self.try_gate(holder).map_err(|_| Error::Overloaded)
    }
    /// Names who took the gate that the caller now holds.
    pub(super) fn held_gate(&self, holder: &'static str) {
        if let Ok(mut held) = self.gate_holder.lock() {
            *held = holder;
        }
    }
    pub(super) fn record_capacity(&self, reason: Option<String>) {
        let Ok(mut capacity) = self.capacity.lock() else {
            return;
        };
        capacity.last_quantum_exhausted = reason.is_some();
        if let Some(reason) = reason {
            capacity.exhausted_quanta = capacity.exhausted_quanta.saturating_add(1);
            capacity.last_exhausted_at_ms = Some(self.service.current_time());
            capacity.last_exhausted_reason = Some(reason);
        }
    }
    /// One deletion pass of the next bridge table, unless a pass is running.
    /// Its duration and rows deleted, or its failure, go to the report; a
    /// failure other than a busy storage is also the quantum's reason.
    pub(super) async fn retain(&self, partial: &mut Partial) {
        let Ok(_pass) = self.retention_gate.try_lock() else {
            return;
        };
        let table = self
            .pruned
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let (name, _) = TABLES[table % TABLES.len()];
        let at_ms = self.service.current_time();
        let started = std::time::Instant::now();
        let pruned = self.service.prune(&self.runtime, &self.retention, table);
        let pruned = pruned.await;
        let elapsed = started.elapsed();
        let outcome = pruned.as_ref().copied().map_err(ToString::to_string);
        if let Ok(mut report) = self.retention_report.lock() {
            report.record(name, at_ms, elapsed, outcome);
        }
        if let Err(failure) = pruned {
            tracing::warn!(%failure, elapsed_ms = elapsed.as_millis() as u64,
                "deleting finished playbook rows failed");
            // A busy pass is retried at the table's next turn.
            if failure.error != Error::Overloaded {
                partial
                    .reasons
                    .push(format!("deleting finished rows from {failure}"));
            }
        }
    }
    /// `playbook.status`'s `retention`: the bounds, whether a pass runs now,
    /// and each table's last pass (start, duration, rows deleted, failure).
    pub(crate) fn retention_status(&self) -> serde_json::Value {
        let report = self
            .retention_report
            .lock()
            .map(|report| report.clone())
            .unwrap_or_default();
        serde_json::json!({
            "keep_finished": self.retention.keep_finished,
            "delete_batch": self.retention.delete_batch,
            "running": self.retention_gate.try_lock().is_err(),
            "last_table": report.last_table,
            "tables": report.tables,
        })
    }
    /// `playbook.status`'s `capacity`: whether the last quantum was refused
    /// for capacity, how often, and what held it last.
    pub(crate) fn capacity_status(&self) -> serde_json::Value {
        let capacity = self
            .capacity
            .lock()
            .map(|capacity| capacity.clone())
            .unwrap_or_default();
        serde_json::to_value(capacity).unwrap_or_default()
    }
}
