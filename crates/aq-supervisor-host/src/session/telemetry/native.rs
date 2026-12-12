//! Project native JSONL into identifiers, timestamps and numeric usage only.
use aq_supervisor_control::telemetry::Event;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{Read, Seek, SeekFrom};
use uuid::Uuid;

#[derive(Clone, Default, Deserialize, Serialize)]
pub(super) struct Cursor {
    position: u64,
    skipping: bool,
    turn: Option<Uuid>,
    active: bool,
    pending_wake: Option<Uuid>,
    model_boundary_ms: Option<u64>,
    last_total_tokens: Option<u64>,
    last_model_id: Option<String>,
    last_model_start_ms: Option<u64>,
}

impl Cursor {
    pub(super) fn turn_id(&self) -> Option<Uuid> {
        self.turn
    }

    pub(super) fn read(
        &self,
        mut file: std::fs::File,
        cli: Uuid,
        claude: bool,
    ) -> anyhow::Result<Option<(Self, Vec<Event>)>> {
        const BYTES: u64 = 4 << 20;
        const RECORDS: usize = 128;
        if file.metadata()?.len() <= self.position {
            return Ok(None);
        }
        file.seek(SeekFrom::Start(self.position))?;
        let mut bytes = Vec::new();
        file.take(BYTES).read_to_end(&mut bytes)?;
        let mut cursor = self.clone();
        let mut events = Vec::new();
        for line in bytes.split_inclusive(|b| *b == b'\n').take(RECORDS) {
            if !line.ends_with(b"\n") {
                // A partial write stays pending. Discard an overlong line in
                // bounded chunks, carrying the skip flag across steps.
                if cursor.skipping || line.len() as u64 == BYTES {
                    cursor.skipping = true;
                    cursor.position += line.len() as u64;
                }
                break;
            }
            let offset = cursor.position;
            cursor.position += line.len() as u64;
            if std::mem::take(&mut cursor.skipping) {
                continue;
            }
            if let Ok(record) = serde_json::from_slice::<Value>(line) {
                cursor.project(&record, cli, offset, claude, &mut events);
            }
        }
        Ok((cursor.position != self.position).then_some((cursor, events)))
    }

    fn project(
        &mut self,
        record: &Value,
        cli: Uuid,
        offset: u64,
        claude: bool,
        events: &mut Vec<Event>,
    ) {
        let Some(at_ms) = record["timestamp"]
            .as_str()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .and_then(|t| u64::try_from(t.timestamp_millis()).ok())
            .filter(|&t| t > 0)
        else {
            return;
        };
        let mut index = 0;
        let mut emit = |turn: Option<Uuid>, kind, mut detail: Value| {
            detail["cli_session_id"] = json!(cli);
            detail["turn_id"] = json!(turn);
            detail["harness"] = if claude {
                json!("claude")
            } else {
                json!("codex")
            };
            events.push(Event {
                key: format!("transcript:{cli}:{offset}:{index}"),
                at_ms,
                kind,
                detail,
            });
            index += 1;
        };
        if claude {
            self.claude(record, at_ms, &mut emit);
        } else {
            self.codex(record, at_ms, &mut emit);
        }
    }

    fn start(&mut self, turn: Uuid, at_ms: u64) {
        self.turn = Some(turn);
        self.active = true;
        self.model_boundary_ms = Some(at_ms);
    }

    fn codex(&mut self, record: &Value, at_ms: u64, emit: &mut Emit<'_>) {
        let payload = &record["payload"];
        match (record["type"].as_str(), payload["type"].as_str()) {
            (Some("event_msg"), Some("task_started" | "turn_started")) => {
                if let Some(turn) = uuid(&payload["turn_id"]) {
                    self.start(turn, at_ms);
                    emit(
                        self.turn,
                        "turn_started",
                        json!({"wake_id":self.pending_wake.take()}),
                    );
                }
            }
            (Some("event_msg"), Some("task_complete" | "turn_completed" | "turn_aborted")) => {
                if payload["turn_id"].is_null() || uuid(&payload["turn_id"]) == self.turn {
                    emit(
                        self.turn,
                        "turn_finished",
                        json!({"aborted":payload["type"] == "turn_aborted"}),
                    );
                    self.active = false;
                    self.model_boundary_ms = None;
                }
            }
            (Some("event_msg"), Some("user_message")) => {
                let wake = wake_id(&payload["message"]);
                if self.active {
                    emit(self.turn, "input_observed", json!({"wake_id":wake}));
                } else {
                    self.pending_wake = wake;
                }
            }
            (Some("event_msg"), Some("token_count")) => {
                let info = &payload["info"];
                let last = &info["last_token_usage"];
                // Codex repeats the last usage snapshot on non-model events.
                if let Some(total) = info["total_token_usage"]["total_tokens"].as_u64()
                    && self.last_total_tokens.replace(total) == Some(total)
                {
                    return;
                }
                if last.is_object() {
                    let context = last["total_tokens"].as_u64().or_else(|| {
                        Some(
                            last["input_tokens"]
                                .as_u64()?
                                .saturating_add(last["output_tokens"].as_u64()?),
                        )
                    });
                    emit(
                        self.turn,
                        "model_span",
                        json!({
                            "window_started_at_ms":self.model_boundary_ms.filter(|&s| s <= at_ms),
                            "usage":{
                                "input_tokens":last["input_tokens"].as_u64(),
                                "output_tokens":last["output_tokens"].as_u64(),
                                "reasoning_output_tokens":last["reasoning_output_tokens"].as_u64(),
                                "cache_read_tokens":last["cached_input_tokens"].as_u64(),
                                "context_tokens":context,
                                "context_window_tokens":info["model_context_window"].as_u64(),
                            }
                        }),
                    );
                    self.model_boundary_ms = Some(at_ms);
                }
            }
            (Some("response_item"), Some("function_call" | "custom_tool_call")) => {
                self.tool(&payload["call_id"], false, at_ms, emit);
            }
            (Some("response_item"), Some("function_call_output" | "custom_tool_call_output")) => {
                self.tool(&payload["call_id"], true, at_ms, emit);
            }
            _ => {}
        }
    }

    fn claude(&mut self, record: &Value, at_ms: u64, emit: &mut Emit<'_>) {
        if record["isSidechain"] == true {
            return;
        }
        let message = &record["message"];
        let content = message["content"].as_array().map_or(&[][..], Vec::as_slice);
        match record["type"].as_str() {
            Some("user") => {
                if content.iter().any(|part| part["type"] == "tool_result") {
                    for part in content
                        .iter()
                        .filter(|p| p["type"] == "tool_result")
                        .take(32)
                    {
                        self.tool(&part["tool_use_id"], true, at_ms, emit);
                    }
                } else if record["isMeta"] != true
                    && let Some(turn) = uuid(&record["uuid"])
                {
                    self.start(turn, at_ms);
                    let wake = wake_id(&message["content"])
                        .or_else(|| content.iter().find_map(|part| wake_id(&part["text"])));
                    emit(self.turn, "turn_started", json!({"wake_id":wake}));
                }
            }
            Some("assistant") => {
                let request = identifier(&message["id"]);
                let usage = &message["usage"];
                if let Some(input) = usage["input_tokens"].as_u64() {
                    let start = if request.is_some() && self.last_model_id == request {
                        self.last_model_start_ms
                    } else {
                        self.model_boundary_ms.filter(|&s| s <= at_ms)
                    };
                    self.last_model_id = request.clone();
                    self.last_model_start_ms = start;
                    let context = [
                        "cache_creation_input_tokens",
                        "cache_read_input_tokens",
                        "output_tokens",
                    ]
                    .iter()
                    .filter_map(|key| usage[key].as_u64())
                    .fold(input, u64::saturating_add);
                    emit(
                        self.turn,
                        "model_span",
                        json!({
                            "request_id":request,
                            "window_started_at_ms":start,
                            "usage":{
                                "input_tokens":input,
                                "output_tokens":usage["output_tokens"].as_u64(),
                                "cache_read_tokens":usage["cache_read_input_tokens"].as_u64(),
                                "cache_write_tokens":usage["cache_creation_input_tokens"].as_u64(),
                                "context_tokens":context,
                            }
                        }),
                    );
                    self.model_boundary_ms = Some(at_ms);
                }
                for part in content.iter().filter(|p| p["type"] == "tool_use").take(32) {
                    self.tool(&part["id"], false, at_ms, emit);
                }
                if message["stop_reason"] == "end_turn" {
                    emit(self.turn, "turn_finished", json!({"aborted":false}));
                    self.active = false;
                    self.model_boundary_ms = None;
                }
            }
            _ => {}
        }
    }

    fn tool(&mut self, id: &Value, finished: bool, at_ms: u64, emit: &mut Emit<'_>) {
        if let Some(id) = identifier(id) {
            let kind = if finished {
                "tool_finished"
            } else {
                "tool_started"
            };
            emit(self.turn, kind, json!({"tool_call_id":id}));
            if finished {
                self.model_boundary_ms = Some(at_ms);
            }
        }
    }
}

type Emit<'a> = dyn FnMut(Option<Uuid>, &'static str, Value) + 'a;

fn uuid(value: &Value) -> Option<Uuid> {
    Uuid::parse_str(value.as_str()?).ok()
}

fn identifier(value: &Value) -> Option<String> {
    use sha2::Digest as _;
    let id = value.as_str()?;
    Some(format!("{:x}", sha2::Sha256::digest(id)))
}

fn wake_id(text: &Value) -> Option<Uuid> {
    let body = text
        .as_str()?
        .strip_prefix(super::super::deliver::INLINE_PREFIX)?;
    let envelope: Value = serde_json::from_str(body).ok()?;
    uuid(&envelope["messages"][0]["message_id"])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn record(at_ms: i64, mut body: Value) -> Value {
        body["timestamp"] = json!(
            chrono::DateTime::from_timestamp_millis(at_ms)
                .unwrap()
                .to_rfc3339()
        );
        body
    }

    fn codex_event(at_ms: i64, payload: Value) -> Value {
        record(at_ms, json!({"type":"event_msg","payload":payload}))
    }

    fn write(file: &mut std::fs::File, records: &[Value]) {
        for record in records {
            writeln!(file, "{record}").unwrap();
        }
    }

    #[test]
    fn codex_projects_turn_wake_tool_spans_and_token_deltas() {
        let mut file = tempfile::tempfile().unwrap();
        let turn = Uuid::new_v4();
        let wake = Uuid::new_v4();
        let prompt = format!(
            "{}{}",
            super::super::super::deliver::INLINE_PREFIX,
            json!({"messages":[{"message_id":wake,"body":"private prompt"}]})
        );
        let usage = json!({"type":"token_count","info":{"model_context_window":1000,
            "last_token_usage":{"input_tokens":10,"output_tokens":3,"cached_input_tokens":5},
            "total_token_usage":{"total_tokens":13}}});
        write(
            &mut file,
            &[
                codex_event(10, json!({"type":"task_started","turn_id":turn})),
                codex_event(11, json!({"type":"user_message","message":prompt})),
                record(
                    12,
                    json!({"type":"response_item","payload":{"type":"function_call",
                "call_id":"call","arguments":"private arguments"}}),
                ),
                codex_event(13, usage.clone()),
                record(
                    14,
                    json!({"type":"response_item","payload":{"type":"function_call_output",
                "call_id":"call","output":"private result"}}),
                ),
                codex_event(15, usage),
                codex_event(16, json!({"type":"task_complete","turn_id":turn})),
            ],
        );
        let cli = Uuid::new_v4();
        let (cursor, events) = Cursor::default()
            .read(file.try_clone().unwrap(), cli, false)
            .unwrap()
            .unwrap();
        assert_eq!(
            events.iter().map(|e| e.kind).collect::<Vec<_>>(),
            [
                "turn_started",
                "input_observed",
                "tool_started",
                "model_span",
                "tool_finished",
                "turn_finished"
            ]
        );
        assert_eq!(events[1].detail["wake_id"], json!(wake));
        assert_eq!(
            events[2].detail["tool_call_id"],
            events[4].detail["tool_call_id"]
        );
        assert_eq!(events[3].detail["window_started_at_ms"], 10);
        assert_eq!(events[3].detail["usage"]["context_tokens"], 13);
        assert_eq!(events[3].detail["usage"]["cache_read_tokens"], 5);
        for event in events {
            assert_eq!(event.detail["turn_id"], json!(turn));
            assert!(!event.detail.to_string().contains("private"));
        }
        assert!(cursor.read(file, cli, false).unwrap().is_none());
    }

    #[test]
    fn claude_projects_cache_and_tool_usage_across_partial_writes() {
        let mut file = tempfile::tempfile().unwrap();
        let turn = Uuid::new_v4();
        let cli = Uuid::new_v4();
        let assistant = record(
            20,
            json!({"type":"assistant","message":{
            "id":"model request","usage":{"input_tokens":8,"cache_creation_input_tokens":20,
                "cache_read_input_tokens":30,"output_tokens":2},
            "content":[{"type":"tool_use","id":"tool id","input":{"text":"private"}}]}}),
        )
        .to_string();
        let split = assistant.len() / 2;
        write(
            &mut file,
            &[record(
                10,
                json!({"type":"user","uuid":turn,
            "message":{"content":"prompt"}}),
            )],
        );
        file.write_all(&assistant.as_bytes()[..split]).unwrap();
        let (cursor, events) = Cursor::default()
            .read(file.try_clone().unwrap(), cli, true)
            .unwrap()
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, "turn_started");

        file.seek(SeekFrom::End(0)).unwrap();
        writeln!(file, "{}", &assistant[split..]).unwrap();
        write(
            &mut file,
            &[record(
                30,
                json!({"type":"user","message":{
            "content":[{"type":"tool_result","tool_use_id":"tool id","content":"private"}]}}),
            )],
        );
        // The cursor and parser state survive a controller adoption.
        let saved: Cursor = serde_json::from_value(serde_json::to_value(cursor).unwrap()).unwrap();
        let (_, events) = saved.read(file, cli, true).unwrap().unwrap();
        assert_eq!(
            events.iter().map(|e| e.kind).collect::<Vec<_>>(),
            ["model_span", "tool_started", "tool_finished"]
        );
        assert_eq!(events[0].detail["usage"]["context_tokens"], 60);
        assert_eq!(events[0].detail["usage"]["cache_write_tokens"], 20);
        assert_eq!(
            events[1].detail["tool_call_id"],
            events[2].detail["tool_call_id"]
        );
        assert_eq!(events[2].detail["turn_id"], json!(turn));
        assert!(!events[2].detail.to_string().contains("private"));
    }
}
