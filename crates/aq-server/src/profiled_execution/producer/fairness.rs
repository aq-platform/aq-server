//! Fair multi-project scheduling (worker spec §8.2): configured priority plus
//! aging, with a hard starvation bound. Ordering is pure; the last-service
//! record is the only durable input.

pub use aq_profiled_state::fairness::{
    Candidate, disabled, order, record, recorded, report_disabled, served,
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use uuid::Uuid;

    #[tokio::test]
    async fn service_record_never_moves_backwards() {
        let db = crate::test_support::TestDb::create().await;
        let store = db.store().await;
        let project = Uuid::new_v4();
        record(&store.pool, project, 20).await.unwrap();
        record(&store.pool, project, 10).await.unwrap();
        assert_eq!(
            served(&store.pool).await.unwrap(),
            BTreeMap::from([(project, 20)])
        );
    }

    #[tokio::test]
    async fn disabled_lists_only_projects_whose_binding_is_disabled() {
        let db = crate::test_support::TestDb::create().await;
        let store = db.store().await;
        let (on, off) = (Uuid::new_v4(), Uuid::new_v4());
        for (id, enabled) in [(on, true), (off, false)] {
            sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation) VALUES($1,1,$2,1,'{}')")
                .bind(id)
                .bind(serde_json::json!({"enabled": enabled}))
                .execute(&store.pool)
                .await
                .unwrap();
        }
        let unknown = Uuid::new_v4();
        let found = disabled(&store.pool, &[on, off, unknown]).await.unwrap();
        assert_eq!(found, [off]);
    }
}
