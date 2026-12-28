//! Synthetic Graph completion boundary. The base native peer handles owner
//! actions, but deliberately never completes a task. Forward its reads and add
//! an actual version CAS plus an immutable idempotent completion receipt.
use super::*;
use axum::{Json, Router, http::StatusCode, routing::post};
use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering},
};

pub(super) struct CompletionPeer {
    pub writes: Arc<AtomicUsize>,
    server: tokio::task::JoinHandle<()>,
}
impl Drop for CompletionPeer {
    fn drop(&mut self) {
        self.server.abort();
    }
}
impl CompletionPeer {
    pub async fn install(c: &mut Case) -> Self {
        let old = c.graph_url.clone();
        let workspace = c.env.lineage.workspace_id;
        let task = c.env.lineage.task_id;
        let client = reqwest::Client::new();
        let node: Value = client
            .get(format!("{old}/v1/workspaces/{workspace}/nodes/{task}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let active = Arc::new(Mutex::new(node));
        let receipt = Arc::new(Mutex::new(None::<(Value, Value)>));
        let writes = Arc::new(AtomicUsize::new(0));
        let (node, saved, count) = (active.clone(), receipt.clone(), writes.clone());
        let reader = receipt.clone();
        let app = Router::new()
            .route(
                "/v1/workspaces/{workspace}/mutations",
                post(move |Json(body): Json<Value>| {
                    let mut saved = saved.lock().unwrap();
                    let reply = if let Some((request, answer)) = saved.as_ref() {
                        assert_eq!(body, *request, "completion replay must preserve its bytes");
                        (StatusCode::OK, answer.clone())
                    } else {
                        let mut node = node.lock().unwrap();
                        let op = &body["operations"][0];
                        assert_eq!(body["operations"].as_array().unwrap().len(), 1);
                        assert_eq!(op["op"], "update_node");
                        assert_eq!(op["id"], json!(task));
                        assert_eq!(op["patch"]["task_state"], "completed");
                        if op["expected_version"] != node["version"] {
                            (StatusCode::CONFLICT, json!({"error":"version_conflict"}))
                        } else {
                            node["task_state"] = json!("completed");
                            node["version"] = json!(node["version"].as_u64().unwrap() + 1);
                            node["content_revision"] =
                                json!(node["content_revision"].as_u64().unwrap() + 1);
                            let answer =
                                json!({"change_set_id":Uuid::new_v4(),"results":[node.clone()]});
                            *saved = Some((body, answer.clone()));
                            count.fetch_add(1, Ordering::SeqCst);
                            (StatusCode::OK, answer)
                        }
                    };
                    std::future::ready((reply.0, [("X-AQ-Graph-API-Version", "1")], Json(reply.1)))
                }),
            )
            .route(
                "/v1/workspaces/{workspace}/mutations/receipt",
                post(move |Json(body): Json<Value>| {
                    let saved = reader.lock().unwrap();
                    let answer = saved
                        .as_ref()
                        .filter(|(request, _)| {
                            request["idempotency_key"] == body["idempotency_key"]
                        })
                        .map(|(_, answer)| answer.clone())
                        .unwrap_or(Value::Null);
                    std::future::ready(([("X-AQ-Graph-API-Version", "1")], Json(answer)))
                }),
            )
            .fallback(axum::routing::get(move |uri: axum::http::Uri| {
                let client = client.clone();
                let url = format!("{old}{uri}");
                let active = active.clone();
                async move {
                    let mut reply: Value =
                        client.get(url).send().await.unwrap().json().await.unwrap();
                    let node = active.lock().unwrap().clone();
                    if reply["id"] == json!(task) {
                        reply = node.clone();
                    }
                    if reply["node"]["id"] == json!(task) {
                        reply["node"] = node.clone();
                    }
                    if node["task_state"] == "completed" && uri.path().contains("/ready") {
                        reply = json!({"items":[],"next_cursor":null});
                    }
                    ([("X-AQ-Graph-API-Version", "1")], Json(reply))
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        c.graph_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        holds::owner_actions(c).await;
        Self { writes, server }
    }
}
