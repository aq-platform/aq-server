use super::*;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
};

#[tokio::test]
async fn unreceipted_pr_chain_requires_every_head_in_the_selected_base() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("git.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let first = Uuid::from_u128(1);
    let second = Uuid::from_u128(2);
    let first_head = "a".repeat(40);
    let second_head = "b".repeat(40);
    let partial = "c".repeat(40);
    let base = "d".repeat(40);
    let repository = GitTarget {
        repository_id: Uuid::new_v4(),
        binding_generation: 7,
    };
    let required = OfferAncestry {
        repository: repository.clone(),
        merges: vec![],
        unreceipted: vec![(first, first_head.clone()), (second, second_head.clone())],
    };
    let peer_partial = partial.clone();
    let peer_base = base.clone();
    let peer = tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["operation"], "contains");
            assert_eq!(request["repository_id"], json!(repository.repository_id));
            assert_eq!(request["expected_binding_generation"], 7);
            let ancestor = request["params"]["ancestor"]["hex"].as_str().unwrap();
            let descendant = request["params"]["descendant"]["hex"].as_str().unwrap();
            let contains = (descendant == peer_partial && ancestor == first_head)
                || (descendant == peer_base
                    && [first_head.as_str(), second_head.as_str()].contains(&ancestor));
            let mut reply = serde_json::to_vec(&json!({
                "protocol_version":1,"request_id":request["request_id"],
                "operation_id":request["request_id"],"ok":true,
                "result":{"contains":contains,"semantics":"strict_commit_ancestry_v1"},
            }))
            .unwrap();
            reply.push(b'\n');
            stream.get_mut().write_all(&reply).await.unwrap();
        }
    });
    assert_eq!(
        required.pending_delivery(),
        Some(Wait::PrerequisiteNotDelivered {
            prerequisite: first
        })
    );
    assert_eq!(
        required.check(&socket, &partial).await,
        Err(Wait::PrerequisiteNotDelivered {
            prerequisite: second
        })
    );
    assert_eq!(required.check(&socket, &base).await, Ok(()));
    // A different immutable base cannot borrow a successful proof for main.
    assert_eq!(
        required.check(&socket, &"e".repeat(40)).await,
        Err(Wait::PrerequisiteNotDelivered {
            prerequisite: first
        })
    );
    peer.abort();
    assert!(
        required.check(&socket, &base).await.is_err(),
        "an unavailable ancestry read never proves delivery"
    );
}
