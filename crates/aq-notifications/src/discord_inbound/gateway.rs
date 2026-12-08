use super::*;
use futures_util::{SinkExt, StreamExt};
use reqwest::Url;
use tokio::{net::TcpStream, time::Instant};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{Message, protocol::WebSocketConfig},
};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;
const GATEWAY: &str = "wss://gateway.discord.gg/?v=10&encoding=json";
const INTENTS: u32 = (1 << 0) | (1 << 9) | (1 << 15); // guilds, guild messages, message content
const FRAME_MAX: usize = 256 * 1024;

struct Session {
    id: String,
    url: Url,
    sequence: u64,
}

pub(super) async fn run(config: &Config, sender: mpsc::Sender<Event>) {
    let mut session = None;
    while !sender.is_closed() {
        match connect(config, &sender, &mut session).await {
            End::Reconnect => {}
            End::Identify => session = None,
            End::Disabled => return,
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

enum End {
    Reconnect,
    Identify,
    Disabled,
}

async fn connect(
    config: &Config,
    events: &mpsc::Sender<Event>,
    session: &mut Option<Session>,
) -> End {
    let url = session.as_ref().map_or(GATEWAY, |s| s.url.as_str());
    let limits = WebSocketConfig::default()
        .max_message_size(Some(FRAME_MAX))
        .max_frame_size(Some(FRAME_MAX));
    let connected = tokio::time::timeout(
        Duration::from_secs(10),
        connect_async_with_config(url, Some(limits), true),
    )
    .await;
    let Ok(Ok((mut socket, _))) = connected else {
        return End::Reconnect;
    };
    let hello = tokio::time::timeout(Duration::from_secs(10), read(&mut socket)).await;
    let Ok(Ok(hello)) = hello else {
        return End::Reconnect;
    };
    let Some(period_ms) = hello["d"]["heartbeat_interval"]
        .as_u64()
        .filter(|interval| hello["op"] == 10 && (1000..=120000).contains(interval))
    else {
        return End::Reconnect;
    };
    let identify = match session {
        Some(s) => json!({"op":6,"d":{"token":config.token,"session_id":s.id,"seq":s.sequence}}),
        None => json!({"op":2,"d":{"token":config.token,"intents":INTENTS,"properties":{
            "os":std::env::consts::OS,"browser":"aq","device":"aq"
        }}}),
    };
    if send(&mut socket, identify).await.is_err() {
        return End::Reconnect;
    }
    let first = Duration::from_millis((Uuid::new_v4().as_u128() % u128::from(period_ms)) as u64);
    let mut heartbeat =
        tokio::time::interval_at(Instant::now() + first, Duration::from_millis(period_ms));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut acknowledged = true;
    loop {
        tokio::select! {
            _ = events.closed() => return End::Disabled,
            _ = heartbeat.tick() => {
                if !acknowledged || beat(&mut socket, session.as_ref()).await.is_err() {
                    return End::Reconnect;
                }
                acknowledged = false;
            }
            packet = read(&mut socket) => {
                let packet = match packet {
                    Ok(packet) => packet,
                    Err(end) => return end,
                };
                match packet["op"].as_u64() {
                    Some(0) => {
                        let Some(sequence) = packet["s"].as_u64() else {
                            return End::Reconnect;
                        };
                        let name = packet["t"].as_str().unwrap_or_default();
                        if name == "READY" {
                            *session = ready(&packet["d"], sequence);
                            if session.is_none() {
                                return End::Identify;
                            }
                        }
                        if let Some(event) = Event::from_dispatch(&config.binding, name, &packet["d"])
                            && events.try_send(event).is_err()
                        {
                            // Resume from before the dispatch the consumer could not accept.
                            return End::Reconnect;
                        }
                        if let Some(session) = session {
                            session.sequence = sequence;
                        }
                    }
                    Some(1) => {
                        if beat(&mut socket, session.as_ref()).await.is_err() {
                            return End::Reconnect;
                        }
                        acknowledged = false;
                    }
                    Some(7) => return End::Reconnect,
                    Some(9) if packet["d"] == true => return End::Reconnect,
                    Some(9) => return End::Identify,
                    Some(11) => acknowledged = true,
                    _ => {}
                }
            }
        }
    }
}

fn ready(data: &Value, sequence: u64) -> Option<Session> {
    let id = data["session_id"].as_str().filter(|id| opaque_token(id))?;
    let mut url = Url::parse(data["resume_gateway_url"].as_str()?).ok()?;
    if url.scheme() != "wss"
        || !url
            .host_str()
            .is_some_and(|host| host == "gateway.discord.gg" || host.ends_with(".discord.gg"))
        || url.port().is_some()
        || url.path() != "/"
        || !crate::bare_endpoint(&url)
    {
        return None;
    }
    url.set_query(Some("v=10&encoding=json"));
    Some(Session {
        id: id.into(),
        url,
        sequence,
    })
}

async fn beat(socket: &mut Socket, session: Option<&Session>) -> Result<(), Error> {
    send(
        socket,
        json!({"op":1,"d":session.map(|session| session.sequence)}),
    )
    .await
}

async fn send(socket: &mut Socket, value: Value) -> Result<(), Error> {
    tokio::time::timeout(
        Duration::from_secs(5),
        socket.send(Message::Text(value.to_string().into())),
    )
    .await
    .map_err(|_| Error)?
    .map_err(|_| Error)
}

async fn read(socket: &mut Socket) -> Result<Value, End> {
    while let Some(Ok(message)) = socket.next().await {
        match message {
            Message::Text(text) => return serde_json::from_str(&text).map_err(|_| End::Reconnect),
            Message::Close(frame) => {
                return Err(match frame.map(|f| u16::from(f.code)) {
                    Some(4004 | 4010..=4014) => End::Disabled,
                    Some(4007 | 4009) => End::Identify,
                    _ => End::Reconnect,
                });
            }
            _ => {}
        }
    }
    Err(End::Reconnect)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_uses_only_a_discord_tls_endpoint() {
        let session = |url| {
            ready(
                &json!({"session_id":"fixture-session","resume_gateway_url":url}),
                7,
            )
        };
        assert_eq!(
            session("wss://gateway-us-east1-b.discord.gg")
                .unwrap()
                .url
                .as_str(),
            "wss://gateway-us-east1-b.discord.gg/?v=10&encoding=json"
        );
        for url in [
            "ws://gateway.discord.gg",
            "wss://gateway.discord.gg.example.invalid",
            "wss://gateway.discord.gg:444",
            "wss://gateway.discord.gg/private",
            "wss://name@gateway.discord.gg",
            "wss://gateway.discord.gg/?other=true",
        ] {
            assert!(session(url).is_none(), "{url}");
        }
    }
}
