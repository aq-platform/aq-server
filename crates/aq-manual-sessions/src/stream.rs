//! Disposable, fenced byte streams. Closing an attach never stops its agent.
use super::*;
mod browser;
mod replies;
mod worker;
use crate::terminal_stream::{VERSION, dimensions, relayed_snapshot};
use aq_session_protocol::{MAX_INPUT_BYTES, complete_terminal_input};
use axum::{
    Router,
    extract::{
        Path, Query, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    response::Response,
    routing::get,
};
use futures_util::{SinkExt, StreamExt};
use std::time::Duration;
use tokio::sync::mpsc;
#[derive(Clone)]
pub(super) struct Relay {
    id: Uuid,
    tx: mpsc::Sender<Value>,
    /// Only a native Antigravity launch can override the default watcher.
    pub(super) owner_input: Option<bool>,
}
impl Relay {
    fn new(tx: mpsc::Sender<Value>, native: Option<bool>, query: Option<&str>) -> Self {
        Self {
            id: Uuid::new_v4(),
            tx,
            owner_input: native.map(|enabled| enabled && query == Some("antigravity_tui=1")),
        }
    }
    fn attach(&self, a: &mut Attach, fixed: bool) -> Result<Value> {
        // Enforce the current relay's policy even for an older browser or a
        // relay replacement between connect and attach. Never promote a watcher.
        a.read_only |= self.owner_input == Some(false);
        a.message(fixed)
    }
}
pub(super) struct Viewer {
    connection: Uuid,
    generation: u64,
    tx: mpsc::Sender<Message>,
    /// Geometry of the last `ready` this viewer was sent.
    shown: Option<(u16, u16)>,
    /// Geometry the viewer last asked for, on attach or by `resize`.
    requested: Option<(u16, u16)>,
    /// The producer speaks stream v1, so it answers a resize with `ready`.
    versioned: bool,
    /// A snapshot may still follow the last `ready` (no live bytes yet).
    snapshot_open: bool,
    accepts_snapshots: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Attach {
    client_id: Uuid,
    generation: u64,
    columns: Option<u16>,
    rows: Option<u16>,
    #[serde(default)]
    read_only: bool,
    #[serde(default)]
    snapshots: bool,
}
struct Browser {
    s: Service,
    headers: HeaderMap,
    id: Uuid,
    actor: Uuid,
    a: Attach,
    connection: Uuid,
    relay: Relay,
}
pub(super) fn human_routes() -> Router<Service> {
    Router::new().route("/api/manual-agents/{id}/terminal/live", get(browser))
}
pub(super) fn worker_routes() -> Router<Service> {
    Router::new().route("/v1/worker/manual-agents/{id}/terminal-stream", get(worker))
}
pub(super) async fn worker(
    State(s): State<Service>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
    ws: WebSocketUpgrade,
) -> Result<Response> {
    let node = (s.node)(headers.clone()).await?;
    let (subject_node, live) = terminal_subject(&s, id).await?;
    if subject_node != node || !live {
        return Err(conflict("The enrolled worker does not own a live session"));
    }
    let native = attempt::antigravity_tui(&s, id).await?;
    let mut rt = s.runtime.0.lock().await;
    if rt.values().filter(|s| s.relay.is_some()).count() >= 32
        && rt.get(&id).is_none_or(|s| s.relay.is_none())
    {
        return Err(conflict("Terminal stream capacity is occupied"));
    }
    let (tx, rx) = mpsc::channel(64);
    let relay = Relay::new(tx, native, query.as_deref());
    let screen = terminal::screen(&mut rt, id)?;
    screen.relay = Some(relay.clone());
    screen.viewer = None;
    drop(rt);
    Ok(ws
        .max_message_size(131072)
        .max_frame_size(131072)
        .on_upgrade(move |socket| {
            worker::Worker {
                service: s,
                headers,
                session: id,
                node,
                relay_id: relay.id,
            }
            .run(rx, socket)
        }))
}
pub(super) async fn browser(
    State(s): State<Service>,
    headers: HeaderMap,
    (Path(id), Query(mut a)): (Path<Uuid>, Query<Attach>),
    ws: WebSocketUpgrade,
) -> Result<Response> {
    origin(&s, &headers)?;
    let actor = (s.owner)(headers.clone()).await?;
    if s.subject.read_only() && !a.read_only {
        return Err(Error(
            StatusCode::FORBIDDEN,
            "Supervisor terminals are read-only",
        ));
    }
    valid_id(a.client_id)?;
    let fixed = s.subject.fixed();
    if !terminal_subject(&s, id).await?.1 {
        return Err(conflict("The terminal is not ready"));
    }
    let mut rt = s.runtime.0.lock().await;
    let screen = terminal::screen(&mut rt, id)?;
    if !controls(screen, actor, &a) {
        return Err(conflict("Terminal control changed; reconnect"));
    }
    let relay = screen
        .relay
        .clone()
        .ok_or_else(|| conflict("Live terminal transport is connecting"))?;
    let mut attach = relay.attach(&mut a, fixed)?;
    let connection = Uuid::new_v4();
    let (tx, rx) = mpsc::channel(64);
    attach["connection_id"] = json!(connection);
    relay
        .tx
        .try_send(attach)
        .map_err(|_| conflict("Live terminal transport is busy"))?;
    screen.viewer = Some(Viewer::new(
        connection,
        a.generation,
        tx,
        a.columns.zip(a.rows),
        a.snapshots,
    ));
    drop(rt);
    if !a.read_only {
        attempt::controlled(&s, id, actor).await;
    }
    Ok(ws
        .max_message_size(8192)
        .max_frame_size(8192)
        .on_upgrade(move |socket| {
            Browser {
                s,
                headers,
                id,
                actor,
                a,
                connection,
                relay,
            }
            .run(rx, socket)
        }))
}
fn origin(s: &Service, headers: &HeaderMap) -> Result<()> {
    if !s.origin.as_ref().is_some_and(|(expected, dev)| {
        headers.get("origin").is_some_and(|v| {
            aq_human_http::origin_allowed(expected.trim_end_matches('/'), v.as_bytes(), *dev)
        })
    }) {
        return Err(Error(
            StatusCode::FORBIDDEN,
            "Terminal origin is not allowed",
        ));
    }
    Ok(())
}
impl Attach {
    fn message(&self, fixed: bool) -> Result<Value> {
        if self.read_only && !fixed {
            return Err(conflict("Invalid viewer mode"));
        }
        let mut attach = json!({"kind":"attach","protocol":VERSION,"generation":self.generation});
        match (fixed, self.columns, self.rows) {
            (true, None, None) => attach["read_only"] = json!(self.read_only),
            (false, Some(c), Some(r)) if dimensions(c, r) => {
                attach["columns"] = json!(c);
                attach["rows"] = json!(r);
            }
            _ => return Err(conflict("Invalid viewer dimensions")),
        }
        Ok(attach)
    }
}
fn controls(screen: &terminal::Screen, actor: Uuid, a: &Attach) -> bool {
    screen.generation == a.generation && screen.controls(a.client_id, actor)
}
async fn permitted(s: &Service, id: Uuid) -> bool {
    if s.subject != Subject::Manual {
        return terminal_subject(s, id).await.is_ok_and(|(_, live)| live);
    }
    session(s,id).await.is_ok_and(|v|terminal::live(&v)) && sqlx::query_scalar::<_,bool>("SELECT EXISTS(SELECT 1 FROM manual_agent_sessions m JOIN project_execution_bindings p ON p.project_id=m.project_id WHERE m.id=$1 AND p.binding->>'enabled'='true')").bind(id).fetch_one(&s.pool).await.unwrap_or(false)
}
type SocketSink = futures_util::stream::SplitSink<WebSocket, Message>;
async fn send(sink: &mut SocketSink, message: Message) -> bool {
    matches!(
        tokio::time::timeout(Duration::from_secs(2), sink.send(message)).await,
        Ok(Ok(()))
    )
}
fn geometry(value: &Value) -> Option<(u16, u16)> {
    let columns = u16::try_from(value["columns"].as_u64()?).ok()?;
    let rows = u16::try_from(value["rows"].as_u64()?).ok()?;
    dimensions(columns, rows).then_some((columns, rows))
}

impl Viewer {
    fn new(
        connection: Uuid,
        generation: u64,
        tx: mpsc::Sender<Message>,
        requested: Option<(u16, u16)>,
        accepts_snapshots: bool,
    ) -> Self {
        Self {
            connection,
            generation,
            tx,
            shown: None,
            requested,
            versioned: false,
            snapshot_open: false,
            accepts_snapshots,
        }
    }
    /// A producer text frame for this viewer: `ready` or a watch-start
    /// `snapshot`. Anything else, or a frame for another attach, is dropped.
    fn producer_text(&mut self, text: &str, fixed: bool) -> Option<Message> {
        let value: Value = serde_json::from_str(text).ok()?;
        if value["connection_id"] != self.connection.to_string() {
            return None;
        }
        match value["kind"].as_str()? {
            "ready" => {
                // An attempt or supervisor pane reports its own geometry. A
                // legacy manual producer reports none: the pane took the
                // viewer's size.
                let size = geometry(&value).or(self.requested.filter(|_| !fixed))?;
                self.versioned |= value["version"].as_u64().is_some_and(|v| v >= VERSION);
                Some(self.announce(size))
            }
            "snapshot" if self.snapshot_open => {
                self.snapshot_open = false;
                let snapshot = relayed_snapshot(&value, self.shown?)?;
                Some(Message::Text(snapshot.to_string().into()))
            }
            _ => None,
        }
    }
    /// The viewer's `ready`: draw at exactly this size, from a full repaint.
    fn announce(&mut self, size: (u16, u16)) -> Message {
        let reason = match self.shown {
            None => "attach",
            Some(shown) if shown != size => "resize",
            Some(_) => "repaint",
        };
        self.shown = Some(size);
        self.snapshot_open = self.accepts_snapshots;
        let (columns, rows) = size;
        Message::Text(
            json!({"kind":"ready","version":VERSION,"server_time_ms":now(),
                "columns":columns,"rows":rows,"repaint":true,"reason":reason})
            .to_string()
            .into(),
        )
    }
    /// Record a resize forwarded to the producer. A legacy producer never
    /// answers it with `ready`, so the server announces the new size itself.
    fn resized(&mut self, size: (u16, u16)) -> Option<Message> {
        self.requested = Some(size);
        (!self.versioned && self.shown.is_some_and(|shown| shown != size))
            .then(|| self.announce(size))
    }
}

fn browser_control(text: &str, fixed: bool, read_only: bool) -> Option<(Value, usize)> {
    let value: Value = serde_json::from_str(text).ok()?;
    match value["kind"].as_str()? {
        "repaint" if fixed => Some((json!({"kind":"repaint"}), 0)),
        "escape" if fixed && !read_only => Some((json!({"kind":"escape"}), 1)),
        // A manual pane takes the viewer's size. A task attempt pane keeps its
        // launch geometry until its current non-read-only controller resizes it.
        "resize" if !fixed || !read_only => {
            let c = u16::try_from(value["columns"].as_u64()?).ok()?;
            let r = u16::try_from(value["rows"].as_u64()?).ok()?;
            dimensions(c, r).then(|| (json!({"kind":"resize","columns":c,"rows":r}), 0))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_native_antigravity_relay_advertises_input_and_watches_stay_read_only() {
        let (tx, _rx) = mpsc::channel(1);
        let mut screen = terminal::Screen::default();
        assert!(screen.connection(1).get("owner_input").is_none());
        for (ag, query, grant) in [
            (Some(true), Some("antigravity_tui=1"), Some(true)),
            (Some(true), None, Some(false)), // Replaced by a legacy relay.
            (Some(false), Some("antigravity_tui=1"), Some(false)),
            (
                Some(true),
                Some("antigravity_tui=1&antigravity_tui=0"),
                Some(false),
            ),
            (None, Some("antigravity_tui=1"), None),
            (None, None, None),
        ] {
            screen.relay = Some(Relay::new(tx.clone(), ag, query));
            assert_eq!(
                screen.connection(1).get("owner_input").cloned(),
                grant.map(Value::Bool)
            );
            for watcher in [true, false] {
                let mut a: Attach = serde_json::from_value(json!({
                    "client_id":Uuid::new_v4(),"generation":1,"read_only":watcher
                }))
                .unwrap();
                let frame = screen
                    .relay
                    .as_ref()
                    .unwrap()
                    .attach(&mut a, true)
                    .unwrap_or_else(|e| panic!("{}", e.1));
                assert_eq!(a.read_only, watcher || grant == Some(false));
                assert_eq!(frame["read_only"], a.read_only);
            }
        }
    }

    #[test]
    fn attempt_controls_repaint_without_input_and_resize_only_from_a_controller() {
        let resize = r#"{"kind":"resize","columns":80,"rows":8}"#;
        let forwarded = Some((json!({"kind":"resize","columns":80,"rows":8}), 0));
        // A controller of either pane kind may resize; a read-only attempt
        // viewer may not.
        assert_eq!(browser_control(resize, true, false), forwarded);
        assert_eq!(browser_control(resize, false, false), forwarded);
        assert!(browser_control(resize, true, true).is_none());
        assert_eq!(
            browser_control(r#"{"kind":"repaint"}"#, true, true),
            Some((json!({"kind":"repaint"}), 0))
        );
        assert_eq!(
            browser_control(r#"{"kind":"escape"}"#, true, false),
            Some((json!({"kind":"escape"}), 1))
        );
        assert!(browser_control(r#"{"kind":"repaint"}"#, false, false).is_none());
        assert!(browser_control(r#"{"kind":"escape"}"#, true, true).is_none());
    }

    #[test]
    fn resize_dimensions_are_bounded_and_extra_fields_are_not_forwarded() {
        for fixed in [true, false] {
            for (columns, rows, accepted) in [
                (2, 1, true),
                (500, 300, true),
                (1, 24, false),
                (0, 24, false),
                (501, 24, false),
                (80, 0, false),
                (80, 301, false),
                (65536, 24, false),
            ] {
                let text = json!({"kind":"resize","columns":columns,"rows":rows}).to_string();
                assert_eq!(
                    browser_control(&text, fixed, false).is_some(),
                    accepted,
                    "{columns}x{rows} fixed={fixed}"
                );
            }
            // Connection and generation are added by the server, never taken
            // from the browser frame.
            let spoofed = json!({"kind":"resize","columns":80,"rows":24,
                "connection_id":Uuid::from_u128(9),"generation":99})
            .to_string();
            assert_eq!(
                browser_control(&spoofed, fixed, false),
                Some((json!({"kind":"resize","columns":80,"rows":24}), 0))
            );
            let missing = json!({"kind":"resize","columns":80}).to_string();
            assert!(browser_control(&missing, fixed, false).is_none());
        }
    }

    fn viewer(requested: Option<(u16, u16)>) -> (Viewer, mpsc::Receiver<Message>) {
        let (tx, rx) = mpsc::channel(4);
        (Viewer::new(Uuid::from_u128(1), 3, tx, requested, true), rx)
    }

    fn producer(viewer: &mut Viewer, frame: Value, fixed: bool) -> Option<Value> {
        let output = viewer.output(Message::Text(frame.to_string().into()), fixed)?;
        let Message::Text(text) = output else {
            panic!("text expected")
        };
        Some(serde_json::from_str(&text).unwrap())
    }

    fn ready(columns: u16, rows: u16, version: Option<u64>) -> Value {
        let mut ready = json!({"kind":"ready","connection_id":Uuid::from_u128(1),
            "columns":columns,"rows":rows});
        if let Some(version) = version {
            ready["version"] = json!(version);
        }
        ready
    }

    #[test]
    fn attempt_ready_relays_only_the_bound_workers_pane_geometry() {
        let (mut v, _rx) = viewer(None);
        let reply = producer(&mut v, ready(120, 40, None), true).expect("pane dimensions");
        assert_eq!(reply["columns"], 120);
        assert_eq!(reply["rows"], 40);
        let mut other = ready(120, 40, None);
        other["connection_id"] = json!(Uuid::from_u128(2));
        assert!(producer(&mut v, other, true).is_none());
        // A fixed pane must report a geometry within bounds.
        assert!(producer(&mut v, ready(1, 40, None), true).is_none());
        let mut bare = ready(120, 40, None);
        bare.as_object_mut().unwrap().remove("columns");
        assert!(producer(&mut v, bare, true).is_none());
    }

    #[test]
    fn ready_is_versioned_exact_and_marks_each_size_change_for_repaint() {
        for fixed in [true, false] {
            let (mut v, _rx) = viewer(Some((101, 37)));
            let first = producer(&mut v, ready(120, 40, Some(1)), fixed).unwrap();
            assert_eq!(first["version"], VERSION);
            assert_eq!(
                (&first["columns"], &first["rows"]),
                (&json!(120), &json!(40))
            );
            assert_eq!(
                (&first["repaint"], &first["reason"]),
                (&json!(true), &json!("attach"))
            );
            assert!(first["server_time_ms"].is_i64());
            assert!(first.get("connection_id").is_none());
            let resized = producer(&mut v, ready(100, 30, Some(1)), fixed).unwrap();
            assert_eq!(
                (&resized["columns"], &resized["rows"]),
                (&json!(100), &json!(30))
            );
            assert_eq!(
                (&resized["repaint"], &resized["reason"]),
                (&json!(true), &json!("resize"))
            );
            let again = producer(&mut v, ready(100, 30, Some(1)), fixed).unwrap();
            assert_eq!(again["reason"], "repaint");
        }
    }

    #[test]
    fn a_legacy_manual_ready_carries_the_viewers_requested_size() {
        let (mut v, _rx) = viewer(Some((101, 37)));
        let bare = json!({"kind":"ready","connection_id":Uuid::from_u128(1)});
        let reply = producer(&mut v, bare.clone(), false).unwrap();
        assert_eq!(
            (&reply["columns"], &reply["rows"]),
            (&json!(101), &json!(37))
        );
        assert!(v.resized((90, 31)).is_some());
        let reply = producer(&mut v, bare, false).unwrap();
        assert_eq!(
            (&reply["columns"], &reply["rows"]),
            (&json!(90), &json!(31))
        );
    }

    #[test]
    fn the_server_announces_a_resize_only_for_a_legacy_producer() {
        let (mut legacy, _rx) = viewer(None);
        // Nothing is announced before the producer's first ready.
        assert!(legacy.resized((100, 30)).is_none());
        producer(&mut legacy, ready(120, 40, None), true).unwrap();
        let Some(Message::Text(text)) = legacy.resized((100, 30)) else {
            panic!("a legacy producer's resize is announced by the server")
        };
        let announced: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            (&announced["columns"], &announced["rows"]),
            (&json!(100), &json!(30))
        );
        assert_eq!(announced["reason"], "resize");
        assert_eq!(announced["repaint"], true);
        assert!(
            legacy.resized((100, 30)).is_none(),
            "the size did not change"
        );
        // A v1 producer answers the resize with its own ready.
        let (mut current, _rx) = viewer(None);
        producer(&mut current, ready(120, 40, Some(1)), true).unwrap();
        assert!(current.resized((100, 30)).is_none());
    }

    #[test]
    fn a_snapshot_is_relayed_once_after_ready_and_before_live_bytes() {
        use crate::terminal_stream::{PaneState, snapshot_frame};
        let pane = PaneState {
            columns: 120,
            rows: 40,
            cursor_column: 0,
            cursor_row: 2,
            alternate_screen: false,
        };
        let snapshot = snapshot_frame(Uuid::from_u128(1), &pane, b"one\ntwo\n");
        // The deployed dashboard accepts only ready text and binary output.
        let attach: Attach =
            serde_json::from_value(json!({"client_id":Uuid::nil(),"generation":3})).unwrap();
        let (tx, _legacy_rx) = mpsc::channel(4);
        let mut legacy = Viewer::new(Uuid::from_u128(1), 3, tx, None, attach.snapshots);
        assert!(producer(&mut legacy, ready(120, 40, Some(1)), true).is_some());
        assert!(producer(&mut legacy, snapshot.clone(), true).is_none());
        let live = [Uuid::from_u128(1).as_bytes().as_slice(), b"x"].concat();
        assert_eq!(
            legacy.output(Message::Binary(live.clone().into()), true),
            Some(Message::Binary(b"x".as_slice().into()))
        );
        let (mut v, _rx) = viewer(None);
        assert!(
            producer(&mut v, snapshot.clone(), true).is_none(),
            "no ready yet"
        );
        producer(&mut v, ready(120, 40, Some(1)), true).unwrap();
        let relayed = producer(&mut v, snapshot.clone(), true).expect("watch-start snapshot");
        assert_eq!(relayed["kind"], "snapshot");
        assert!(relayed.get("connection_id").is_none());
        assert!(
            producer(&mut v, snapshot.clone(), true).is_none(),
            "only once"
        );
        producer(&mut v, ready(120, 40, Some(1)), true).unwrap();
        assert!(v.output(Message::Binary(live.into()), true).is_some());
        assert!(
            producer(&mut v, snapshot.clone(), true).is_none(),
            "after live bytes"
        );
        // A snapshot whose geometry differs from the ready is dropped.
        producer(&mut v, ready(100, 30, Some(1)), true).unwrap();
        assert!(producer(&mut v, snapshot, true).is_none());
    }
}
