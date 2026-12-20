//! A slow source export can finish between two worker inventory heartbeats.
//! Keep its completed work while waiting for one renewal from the same boot.
use super::{AppError, CapabilitySnapshot};
use std::{future::Future, time::Duration};
use tokio::time::{sleep, timeout};

const READ_INTERVAL: Duration = Duration::from_secs(2);
const MAX_WAIT: Duration = Duration::from_secs(20);

pub(super) async fn wait<F>(
    snapshot: &mut CapabilitySnapshot,
    mut read: impl FnMut() -> F,
) -> Result<Option<&'static str>, AppError>
where
    F: Future<Output = Result<(Option<CapabilitySnapshot>, u64), AppError>>,
{
    let renewal = async {
        loop {
            let (report, now) = read().await?;
            let Some(report) = report else {
                return Ok(Some("inventory_boot_or_sequence_changed"));
            };
            if !snapshot.carried_by(&report) {
                return Ok(Some("inventory_content_changed"));
            }
            if aq_machine_control::offer_assembly::deliverable(&report, now) {
                *snapshot = report;
                return Ok(None);
            }
            sleep(READ_INTERVAL).await;
        }
    };
    timeout(MAX_WAIT, renewal)
        .await
        .unwrap_or(Ok(Some("stale_capacity")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use aq_selection::ExecutionTarget;
    use std::future::ready;
    use uuid::Uuid;

    fn report(observed_at_ms: u64) -> CapabilitySnapshot {
        CapabilitySnapshot {
            target: ExecutionTarget::Worker {
                node_id: Uuid::from_u128(1),
                boot_id: Uuid::from_u128(2),
            },
            backend_kind: None,
            revision: 1,
            observed_at_ms,
            expires_at_ms: observed_at_ms + 30_000,
            harnesses: vec![],
            credential_bindings: vec![],
            material_delivery: None,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_next_real_heartbeat_finishes_an_already_assembled_offer() {
        let mut stored = report(1_000);
        let mut reads = [report(1_000), report(19_000)].into_iter();
        let outcome = wait(&mut stored, || ready(Ok((reads.next(), 20_000))))
            .await
            .unwrap();
        assert_eq!(outcome, None);
        assert_eq!(stored.observed_at_ms, 19_000);
    }

    #[tokio::test(start_paused = true)]
    async fn expired_reports_have_a_bounded_wait_and_changed_boots_end_it_immediately() {
        let mut stored = report(1_000);
        let mut reads = 0;
        let result = wait(&mut stored, || {
            reads += 1;
            ready(Ok((Some(report(1_000)), 40_000)))
        })
        .await
        .unwrap();
        assert_eq!(result, Some("stale_capacity"));
        assert!((2..=11).contains(&reads));
        assert_eq!(stored.expires_at_ms, 31_000);
        let mut changed = report(39_000);
        changed.target = ExecutionTarget::Worker {
            node_id: Uuid::from_u128(1),
            boot_id: Uuid::from_u128(3),
        };
        let result = wait(&mut stored, || ready(Ok((Some(changed.clone()), 40_000))))
            .await
            .unwrap();
        assert_eq!(result, Some("inventory_content_changed"));
        assert_eq!(stored.expires_at_ms, 31_000);
    }
}
