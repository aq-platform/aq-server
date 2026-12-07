//! Disposable read-only tmux attaches use the worker's shared PTY. Reconnects
//! never touch the CLI; the controller retries a lost relay on its next pass.
//! Frames follow `protocol/terminal-stream/v1/README.md`: a negotiated attach sends a
//! v1 `ready` at the pane's exact size and a watch-start `snapshot`, and a pane
//! size change re-attaches at the new size with a new `ready`.
use super::{Controller, State, tmux};
use anyhow::{Context, Result, ensure};
use aq_manual_session::pty::Pty;
use aq_manual_sessions::terminal_stream::{self, PaneState};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::{process::Command, task::JoinHandle};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};
use uuid::Uuid;

pub(super) struct Relay {
    instance: Uuid,
    issued: u64,
    task: JoinHandle<()>,
}
impl Drop for Relay {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl Controller {
    pub(super) fn stream(&mut self, state: &State) -> Result<()> {
        if self.stream.as_ref().is_some_and(|r| {
            r.instance == state.instance && r.issued == state.issued && !r.task.is_finished()
        }) {
            return Ok(());
        }
        self.stream = None;
        let token = zeroize::Zeroizing::new(crate::config::protected_read(
            &self.config.root.join("session/supervisor.credential"),
            65536,
        )?);
        let token = std::str::from_utf8(&token)?;
        let mut url = reqwest::Url::parse(&self.config.server_origin)?;
        let scheme = match url.scheme() {
            "http" => "ws",
            "https" => "wss",
            _ => anyhow::bail!("terminal origin scheme"),
        };
        url.set_scheme(scheme)
            .map_err(|_| anyhow::anyhow!("terminal origin"))?;
        url.set_path(&format!(
            "/v1/supervisor/{}/terminal-stream",
            state.conversation
        ));
        let mut request = url.as_str().into_client_request()?;
        let mut auth = format!("Bearer {token}")
            .parse::<tokio_tungstenite::tungstenite::http::HeaderValue>()?;
        auth.set_sensitive(true);
        request.headers_mut().insert("authorization", auth);
        let exe = self.config.tmux.clone();
        let socket = self.config.root.join("tmux.sock");
        let task = tokio::spawn(async move {
            // Never print transport errors: requests contain a bearer.
            if relay(request, exe, socket).await.is_err() {
                eprintln!("supervisor terminal relay disconnected; retrying on next step");
            }
        });
        self.stream = Some(Relay {
            instance: state.instance,
            issued: state.issued,
            task,
        });
        Ok(())
    }
}

struct View {
    connection: Uuid,
    generation: u64,
    pty: Pty,
    columns: u16,
    rows: u16,
    snapshot: Option<Value>,
}
/// Format of the pane state query, parsed by [`pane_state`].
const PANE_STATE: &str = "#{pane_width} #{pane_height} #{cursor_x} #{cursor_y} #{alternate_on}";
fn pane_state(text: &str) -> Result<PaneState> {
    let fields = text.split_whitespace().collect::<Vec<_>>();
    ensure!(fields.len() == 5, "terminal geometry");
    let state = PaneState {
        columns: fields[0].parse()?,
        rows: fields[1].parse()?,
        cursor_column: fields[2].parse()?,
        cursor_row: fields[3].parse()?,
        alternate_screen: match fields[4] {
            "0" => false,
            "1" => true,
            _ => anyhow::bail!("terminal alternate screen"),
        },
    };
    ensure!(
        terminal_stream::dimensions(state.columns, state.rows),
        "terminal geometry out of bounds"
    );
    // A cursor tmux reports past the pane is clamped into it.
    Ok(PaneState {
        cursor_column: state.cursor_column.min(state.columns - 1),
        cursor_row: state.cursor_row.min(state.rows - 1),
        ..state
    })
}
async fn tmux(exe: &std::path::Path, socket: &std::path::Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new(exe)
        .arg("-S")
        .arg(socket)
        .args(args)
        .output()
        .await?;
    ensure!(output.status.success(), "terminal state unavailable");
    Ok(output.stdout)
}
async fn pane(exe: &std::path::Path, socket: &std::path::Path) -> Result<PaneState> {
    let text = tmux(
        exe,
        socket,
        &["display-message", "-p", "-t", tmux::NAME, PANE_STATE],
    )
    .await?;
    pane_state(std::str::from_utf8(&text)?)
}
impl View {
    async fn attach(
        value: &Value,
        exe: &std::path::Path,
        socket: &std::path::Path,
    ) -> Result<Self> {
        ensure!(
            value["read_only"] == true,
            "supervisor terminal is read-only"
        );
        let connection = serde_json::from_value(value["connection_id"].clone())?;
        let generation = value["generation"]
            .as_u64()
            .context("terminal generation")?;
        // A supervisor owns a dedicated tmux session. With no other client,
        // even a read-only, ignore-size client controls its size. A status
        // line would take a row from the advertised pane on every reattach.
        tmux(
            exe,
            socket,
            &["set-option", "-t", tmux::NAME, "status", "off"],
        )
        .await?;
        let state = pane(exe, socket).await?;
        let snapshot = if value["protocol"]
            .as_u64()
            .is_some_and(|v| v >= terminal_stream::VERSION)
        {
            let capture =
                tmux(exe, socket, &["capture-pane", "-p", "-e", "-t", tmux::NAME]).await?;
            Some(terminal_stream::snapshot_frame(
                connection, &state, &capture,
            ))
        } else {
            None
        };
        let (columns, rows) = (state.columns, state.rows);
        let mut command = Command::new(exe);
        // -r also enforces read-only in tmux. The relay never writes to the PTY.
        command.arg("-u").arg("-S").arg(socket).args([
            "attach-session",
            "-r",
            "-E",
            "-t",
            tmux::NAME,
        ]);
        let pty = Pty::command(command, columns, rows)?;
        Ok(Self {
            connection,
            generation,
            pty,
            columns,
            rows,
            snapshot,
        })
    }
    fn matches(&self, value: &Value) -> bool {
        value["connection_id"] == self.connection.to_string()
            && value["generation"] == self.generation
    }
    fn opening(&self) -> Vec<Message> {
        let mut ready = json!({"kind":"ready","connection_id":self.connection,"columns":self.columns,"rows":self.rows});
        if self.snapshot.is_some() {
            ready["version"] = json!(terminal_stream::VERSION);
        }
        std::iter::once(&ready)
            .chain(self.snapshot.as_ref())
            .map(|frame| Message::Text(frame.to_string().into()))
            .collect()
    }
    fn reattach(&self) -> Value {
        let mut attach =
            json!({"connection_id":self.connection,"generation":self.generation,"read_only":true});
        if self.snapshot.is_some() {
            attach["protocol"] = json!(terminal_stream::VERSION);
        }
        attach
    }
}
async fn relay(
    request: tokio_tungstenite::tungstenite::http::Request<()>,
    exe: std::path::PathBuf,
    socket: std::path::PathBuf,
) -> Result<()> {
    let (mut ws, _) = connect_async(request).await?;
    let mut view: Option<View> = None;
    let mut size = tokio::time::interval(std::time::Duration::from_secs(2));
    loop {
        let mut opened = None;
        tokio::select! {
            frame = ws.next() => match frame.context("terminal channel ended")?? {
                Message::Text(text) => {
                    let value: Value = serde_json::from_str(&text)?;
                    match value["kind"].as_str() {
                        Some("attach") => {
                            drop(view.take());
                            opened = Some(value);
                        }
                        Some("detach") if view.as_ref().is_some_and(|v|v.matches(&value)) => view = None,
                        Some("repaint") if view.as_ref().is_some_and(|v|v.matches(&value)) => {
                            opened = view.take().map(|v| v.reattach());
                        }
                        Some("detach" | "repaint") => (),
                        _ => anyhow::bail!("terminal input refused"),
                    }
                }
                Message::Ping(bytes) => ws.send(Message::Pong(bytes)).await?,
                Message::Pong(_) => (),
                _ => anyhow::bail!("terminal channel closed"),
            },
            bytes = async { view.as_ref().expect("attached view").pty.read().await }, if view.is_some() => {
                let mut frame = view.as_ref().unwrap().connection.as_bytes().to_vec();
                frame.extend(bytes?);
                ws.send(Message::Binary(frame.into())).await?;
            }
            _ = size.tick(), if view.as_ref().is_some_and(|v| v.snapshot.is_some()) => {
                // The viewer draws at the ready's exact size: a pane that changed
                // size is re-attached at its new size and announced again.
                let current = view.as_ref().map(|v| (v.columns, v.rows));
                if let Ok(state) = pane(&exe, &socket).await
                    && current != Some((state.columns, state.rows))
                {
                    opened = view.take().map(|v| v.reattach());
                }
            }
        }
        if let Some(attach) = opened {
            let next = View::attach(&attach, &exe, &socket).await?;
            for frame in next.opening() {
                ws.send(frame).await?;
            }
            view = Some(next);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pane_state_reads_geometry_cursor_and_alternate_screen() {
        let state = pane_state("120 40 4 17 1\n").unwrap();
        assert_eq!((state.columns, state.rows), (120, 40));
        assert_eq!((state.cursor_column, state.cursor_row), (4, 17));
        assert!(state.alternate_screen);
        let state = pane_state("80 24 80 24 0").unwrap();
        assert_eq!((state.cursor_column, state.cursor_row), (79, 23));
        assert!(!state.alternate_screen);
        for bad in [
            "",
            "80 24",
            "80 24 0 0 2",
            "1 24 0 0 0",
            "80 0 0 0 0",
            "80 24 x 0 0",
        ] {
            assert!(pane_state(bad).is_err(), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn opening_frames_are_a_v1_ready_then_the_matching_snapshot() {
        let connection = Uuid::from_u128(5);
        let state = pane_state("100 30 2 3 0").unwrap();
        let view = View {
            connection,
            generation: 7,
            pty: Pty::command(Command::new("true"), 100, 30).unwrap(),
            columns: 100,
            rows: 30,
            snapshot: Some(terminal_stream::snapshot_frame(
                connection, &state, b"$ ls\n",
            )),
        };
        let opening = view.opening();
        let [Message::Text(ready), Message::Text(snapshot)] = opening.as_slice() else {
            panic!("text frames expected");
        };
        let ready: Value = serde_json::from_str(ready).unwrap();
        let snapshot: Value = serde_json::from_str(snapshot).unwrap();
        assert_eq!(
            ready,
            json!({"kind":"ready","version":1,"connection_id":connection,"columns":100,"rows":30})
        );
        assert_eq!(snapshot["kind"], "snapshot");
        assert_eq!(snapshot["connection_id"], json!(connection));
        assert_eq!(
            (&snapshot["columns"], &snapshot["rows"]),
            (&json!(100), &json!(30))
        );
        assert_eq!(snapshot["cursor"], json!({"column":2,"row":3}));
        assert!(view.matches(&view.reattach()));
        assert_eq!(view.reattach()["read_only"], true);
        assert_eq!(view.reattach()["protocol"], 1);
    }
}
