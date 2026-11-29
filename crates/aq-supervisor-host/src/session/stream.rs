//! Disposable read-only tmux attaches use the worker's shared PTY. Reconnects
//! never touch the CLI; the controller retries a lost relay on its next pass.
use super::{Controller, State, tmux};
use anyhow::{Context, Result, ensure};
use aq_manual_session::pty::Pty;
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
        let output = Command::new(exe)
            .arg("-S")
            .arg(socket)
            .args([
                "display-message",
                "-p",
                "-t",
                tmux::NAME,
                "#{pane_width} #{pane_height}",
            ])
            .output()
            .await?;
        ensure!(output.status.success(), "terminal geometry unavailable");
        let text = std::str::from_utf8(&output.stdout)?;
        let (columns, rows) = text.trim().split_once(' ').context("terminal geometry")?;
        let (columns, rows) = (columns.parse()?, rows.parse()?);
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
        })
    }
    fn matches(&self, value: &Value) -> bool {
        value["connection_id"] == self.connection.to_string()
            && value["generation"] == self.generation
    }
    fn ready(&self) -> Message {
        Message::Text(json!({"kind":"ready","connection_id":self.connection,"columns":self.columns,"rows":self.rows}).to_string().into())
    }
}
async fn relay(
    request: tokio_tungstenite::tungstenite::http::Request<()>,
    exe: std::path::PathBuf,
    socket: std::path::PathBuf,
) -> Result<()> {
    let (mut ws, _) = connect_async(request).await?;
    let mut view: Option<View> = None;
    loop {
        tokio::select! {
            frame = ws.next() => match frame.context("terminal channel ended")?? {
                Message::Text(text) => {
                    let value: Value = serde_json::from_str(&text)?;
                    match value["kind"].as_str() {
                        Some("attach") => {
                            drop(view.take());
                            let next = View::attach(&value, &exe, &socket).await?;
                            ws.send(next.ready()).await?;
                            view = Some(next);
                        }
                        Some("detach") if view.as_ref().is_some_and(|v|v.matches(&value)) => view = None,
                        Some("repaint") if view.as_ref().is_some_and(|v|v.matches(&value)) => {
                            let attach = json!({"connection_id":value["connection_id"],"generation":value["generation"],"read_only":true});
                            drop(view.take());
                            let next = View::attach(&attach, &exe, &socket).await?;
                            ws.send(next.ready()).await?;
                            view = Some(next);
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
        }
    }
}
