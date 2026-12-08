//! Version skew: a newer server adds fields to the shared `supervisor`
//! Settings value while this controller build still reads it.
use super::*;

/// Non-sensitive fixtures shared with `aq-role-settings`' unit tests.
const OLD_FORMAT: &str =
    include_str!("../../../../aq-role-settings/fixtures/supervisor-limits-old.json");
const ADDITIVE: &str =
    include_str!("../../../../aq-role-settings/fixtures/supervisor-limits-additive.json");

impl Fixture {
    /// Stores `value` as the `supervisor` group exactly as a server of another
    /// version would, bypassing this build's validation.
    async fn store_supervisor_settings(&self, value: Value) {
        sqlx::query("UPDATE role_settings SET revision=revision+1,supervisor=$1,supervisor_limits_revision=revision+1 WHERE singleton")
            .bind(value)
            .execute(&self.pool)
            .await
            .unwrap();
    }
    async fn last_error(&self) -> (Option<String>, i64) {
        sqlx::query_as(
            "SELECT last_error,heartbeat_at_ms FROM supervisor_sessions WHERE conversation_id=$1",
        )
        .bind(self.config.conversation_id)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }
    async fn controller_health(&self) -> (Option<i64>, Option<i64>, i64) {
        sqlx::query_as(
            "SELECT last_controller_step_at_ms,controller_error_since_ms,controller_errors FROM supervisor_sessions WHERE conversation_id=$1",
        )
        .bind(self.config.conversation_id)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }
    async fn disable(&self) {
        sqlx::query("UPDATE supervisor_controls SET enabled=false WHERE conversation_id=$1")
            .bind(self.config.conversation_id)
            .execute(&self.pool)
            .await
            .unwrap();
    }
    /// Steps until the disabled supervisor is stopped, as the service loop does.
    async fn step_until_stopped(&self, controller: &mut Controller, now: u64) {
        loop {
            controller.step(now).await.unwrap();
            if self.phase().await == "stopped" {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(controller.stop_proven().await.unwrap());
    }
}

#[tokio::test]
async fn additive_settings_fields_keep_delivering_queued_mail_and_honoring_disable() {
    let f = Fixture::new("claude").await;
    f.store_supervisor_settings(serde_json::from_str(OLD_FORMAT).unwrap())
        .await;
    let mut c = f.controller();
    c.step(1000).await.unwrap();
    f.wait_input(&f.start_line()).await;
    f.wait_idle().await;
    c.step(1001).await.unwrap();
    assert_eq!(f.phase().await, "running");
    // The newer server writes fields this build does not know, then mail is
    // queued for the supervisor.
    f.store_supervisor_settings(serde_json::from_str(ADDITIVE).unwrap())
        .await;
    let id = f.mail(true).await;
    c.step(1002).await.unwrap();
    f.wait_input(&f.mail_input(&[id]).await).await;
    f.wait_idle().await;
    let cursor: i64 = sqlx::query_scalar(
        "SELECT delivered_cursor FROM supervisor_sessions WHERE conversation_id=$1",
    )
    .bind(f.config.conversation_id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(cursor, 1);
    assert_eq!(f.last_error().await.0, None);
    f.disable().await;
    f.step_until_stopped(&mut c, 1003).await;
}

#[tokio::test]
async fn malformed_known_settings_degrade_visibly_recover_and_still_honor_disable() {
    let f = Fixture::new("claude").await;
    let mut c = f.controller();
    c.step(1000).await.unwrap();
    f.wait_idle().await;
    c.step(1001).await.unwrap();
    assert_eq!(f.controller_health().await, (Some(1001), None, 0));
    let mut malformed: Value = serde_json::from_str(ADDITIVE).unwrap();
    malformed["inputs_per_hour"] = "private-marker".into();
    f.store_supervisor_settings(malformed.clone()).await;
    for now in [1002, 1003] {
        assert!(c.step(now).await.is_err());
        assert_eq!(c.stage(), "settings");
    }
    assert_eq!(c.consecutive_failures(), 2);
    // Degraded, though the heartbeat is fresh and the phase is unchanged.
    let (error, heartbeat) = f.last_error().await;
    let error = error.expect("a degraded controller says so");
    assert_eq!(heartbeat, 1003);
    assert_eq!(f.phase().await, "running");
    assert!(error.contains("settings stage"), "{error}");
    assert!(error.contains("2 steps in a row"), "{error}");
    assert!(!error.contains("private-marker"), "{error}");
    assert!(!error.contains("owner-github"), "{error}");
    assert_eq!(f.controller_health().await, (Some(1001), Some(1002), 2));
    // Adoption resets the process's diagnostics, but the manager's failure
    // window and last successful pass must survive it.
    drop(c);
    let mut c = f.controller();
    assert!(c.step(1003).await.is_err());
    assert_eq!(f.controller_health().await, (Some(1001), Some(1002), 3));
    // A readable value again: the next step succeeds and clears the signal.
    f.store_supervisor_settings(serde_json::from_str(ADDITIVE).unwrap())
        .await;
    c.step(1004).await.unwrap();
    assert_eq!(f.last_error().await.0, None);
    assert_eq!(c.consecutive_failures(), 0);
    assert_eq!(f.controller_health().await, (Some(1004), None, 0));
    c.step(1005).await.unwrap();
    assert_eq!(f.controller_health().await, (Some(1005), None, 0));
    // Disable is honored even while the Settings value cannot be read.
    f.store_supervisor_settings(malformed).await;
    f.disable().await;
    f.step_until_stopped(&mut c, 1006).await;
}
