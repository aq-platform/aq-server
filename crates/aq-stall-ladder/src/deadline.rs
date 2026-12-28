//! When an execution deadline notice is due, and whether a stop was the
//! deadline's (task 40cab3fa). aq-server's `profiled_execution::deadline_report`
//! sends the notice and records the typed `deadline_expired` settlement.

/// Whether a deadline notice with `lead_ms` is due at `now`: the deadline is
/// at most `lead_ms` away and has not passed.
pub fn notice_due(deadline_ms: u64, lead_ms: u64, now: u64) -> bool {
    now < deadline_ms && now >= deadline_ms.saturating_sub(lead_ms)
}

/// Whether a stopped attempt with no result was ended by its execution
/// deadline: its stop was recorded at or after the deadline.
pub fn ended_by_deadline(deadline_ms: Option<u64>, stopped_at_ms: Option<u64>) -> bool {
    deadline_ms
        .zip(stopped_at_ms)
        .is_some_and(|(deadline, stopped)| stopped >= deadline)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// The notice window on a paused clock: closed until exactly `lead`
    /// before the deadline, open until the deadline, closed from it on.
    #[tokio::test(start_paused = true)]
    async fn a_notice_is_due_within_its_lead_time_and_never_after_the_deadline() {
        let (lead, deadline) = (900_000, 4 * 3_600_000);
        let start = tokio::time::Instant::now();
        let clock = || (tokio::time::Instant::now() - start).as_millis() as u64;
        assert!(!notice_due(deadline, lead, clock()));
        tokio::time::advance(Duration::from_millis(deadline - lead - 1)).await;
        assert!(!notice_due(deadline, lead, clock()));
        tokio::time::advance(Duration::from_millis(1)).await;
        assert_eq!(clock(), deadline - lead);
        assert!(notice_due(deadline, lead, clock()));
        tokio::time::advance(Duration::from_millis(lead - 1)).await;
        assert!(notice_due(deadline, lead, clock()));
        tokio::time::advance(Duration::from_millis(1)).await;
        assert_eq!(clock(), deadline);
        assert!(!notice_due(deadline, lead, clock()));
        // A lead longer than the run makes the notice due from the start.
        assert!(notice_due(deadline, deadline + 1, 0));
    }

    #[test]
    fn only_a_stop_at_or_after_the_deadline_is_a_deadline_expiry() {
        assert!(ended_by_deadline(Some(10), Some(10)));
        assert!(ended_by_deadline(Some(10), Some(11)));
        assert!(!ended_by_deadline(Some(10), Some(9)));
        assert!(!ended_by_deadline(None, Some(11)));
        assert!(!ended_by_deadline(Some(10), None));
    }
}
