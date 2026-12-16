use aq_observation_admission::{Operation, Request, VERSION};
use aq_server::{
    observations::transport,
    test_support::{migrate_profile, with_store_profile},
};
use uuid::Uuid;

const RECOVERY_FORMAT: u32 = 289;

#[tokio::test]
async fn upgrade_preserves_owner_cursor_and_receipt_without_synthesizing_a_gap() {
    let f = with_store_profile(RECOVERY_FORMAT - 1, crate::common::profiled::fixture()).await;
    let pool = f.db.pool().await;
    let node = f.node.node_id;
    let prepare = Request {
        version: VERSION,
        operation_id: Uuid::new_v4(),
        node_id: node,
        operation: Operation::Prepare {
            boot_id: f.node.boot_id,
            store_id: Uuid::new_v4(),
        },
    };
    let prepared = transport::mutate(&f.state, node, &prepare).await.unwrap();
    let activate = Request {
        operation_id: Uuid::new_v4(),
        operation: Operation::Activate {
            marker: prepared.current_owner.marker,
        },
        ..prepare
    };
    let activated = transport::mutate(&f.state, node, &activate).await.unwrap();
    sqlx::query("UPDATE observation_nodes SET through_sequence=73 WHERE node_id=$1")
        .bind(node)
        .execute(&pool)
        .await
        .unwrap();

    migrate_profile(&pool, RECOVERY_FORMAT).await.unwrap();
    migrate_profile(&pool, RECOVERY_FORMAT).await.unwrap();
    let replay = transport::mutate(&f.state, node, &activate).await.unwrap();
    assert_eq!(replay.current_owner, activated.current_owner);
    assert_eq!(replay.receipt, activated.receipt);
    assert_eq!(replay.accepted_through, 73);
    let rows: (bool, i64, i64) = sqlx::query_as("SELECT EXISTS(SELECT 1 FROM observation_active_transports WHERE node_id=$1), (SELECT count(*) FROM observation_cursor_gaps), (SELECT count(*) FROM observation_cursor_recoveries)")
        .bind(node).fetch_one(&pool).await.unwrap();
    assert_eq!(rows, (true, 0, 0));
}
