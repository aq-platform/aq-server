//! Transport failures against local sockets: each `github_transport` error
//! names exactly one cause class and carries no URL, path, query, header or
//! credential text.
use super::*;
use crate::github::{ApiRequest, Auth};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const CLASSES: [&str; 11] = [
    "timeout",
    "dns",
    "tls",
    "connection_refused",
    "network_unreachable",
    "connection_reset",
    "connection_closed",
    "connect",
    "body",
    "request",
    "other",
];
const PATH: &str = "/repos/Acme/widgets/pulls";

/// What the local server does with one connection after reading the
/// request head.
#[derive(Clone, Copy)]
enum Script {
    /// Never answers.
    Silent,
    /// Sends a head promising 64 body bytes, 8 of them, then stalls.
    BodyStall,
    /// Sends a head promising 64 body bytes, 8 of them, then closes.
    BodyCut,
    /// Closes without any response.
    Hangup,
    /// Answers a TLS ClientHello with plain HTTP.
    NotTls,
}

async fn serve(script: Script) -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let partial = b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 64\r\n\r\n{\"a\":\"bc";
                match script {
                    Script::Silent => hold(stream).await,
                    Script::BodyStall => {
                        let _ = stream.write_all(partial).await;
                        hold(stream).await;
                    }
                    Script::BodyCut => {
                        let _ = stream.write_all(partial).await;
                        let _ = stream.shutdown().await;
                    }
                    Script::Hangup => drop(stream),
                    Script::NotTls => {
                        let _ = stream
                            .write_all(b"HTTP/1.1 400 Bad Request\r\ncontent-length: 0\r\n\r\n")
                            .await;
                        let _ = stream.shutdown().await;
                    }
                }
            });
        }
    });
    addr
}
async fn hold(stream: TcpStream) {
    tokio::time::sleep(Duration::from_secs(30)).await;
    drop(stream);
}

/// The transport error text of one GET to `base`, checked for the fixed
/// class list and the absence of request details.
async fn failure(base: &str) -> (String, &'static str) {
    let client = GitHubClient::new(base, Duration::from_millis(300)).unwrap();
    // Built at run time so the source carries no credential-shaped literal.
    let credential = format!("{}-{}", "app", "credential-marker");
    let query = [("page", "query-marker")];
    let err = client
        .send::<Value>(
            ApiRequest::new(reqwest::Method::GET, PATH).query(&query),
            Auth::App(&credential),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), "github_transport", "{err}");
    let text = err.to_string();
    for leak in [
        base,
        "127.0.0.1",
        "localhost",
        "http",
        "/api",
        "repos",
        "Acme",
        "widgets",
        "query-marker",
        "page=",
        credential.as_str(),
        "Bearer",
        "authorization",
    ] {
        assert!(!text.contains(leak), "{text:?} leaks {leak:?}");
    }
    let class = text
        .strip_suffix(')')
        .and_then(|t| t.rsplit_once(" ("))
        .map(|(_, class)| class)
        .unwrap_or_else(|| panic!("no cause class in {text:?}"));
    let class = CLASSES
        .into_iter()
        .find(|c| *c == class)
        .unwrap_or_else(|| panic!("{class:?} is not a listed class in {text:?}"));
    assert_eq!(
        CLASSES
            .iter()
            .filter(|c| text.contains(&format!("({c})")))
            .count(),
        1,
        "exactly one class in {text:?}"
    );
    (text, class)
}

#[tokio::test]
async fn timeout_before_any_response_is_timeout() {
    let addr = serve(Script::Silent).await;
    let (text, class) = failure(&format!("http://{addr}/api/v3")).await;
    assert_eq!(class, "timeout", "{text}");
}

#[tokio::test]
async fn stalled_body_is_timeout() {
    let addr = serve(Script::BodyStall).await;
    let (text, class) = failure(&format!("http://{addr}/api/v3")).await;
    assert_eq!(class, "timeout", "{text}");
    assert!(
        text.starts_with("github_transport: error decoding response body"),
        "{text}"
    );
}

#[tokio::test]
async fn body_cut_short_is_connection_closed() {
    let addr = serve(Script::BodyCut).await;
    let (text, class) = failure(&format!("http://{addr}/api/v3")).await;
    assert_eq!(class, "connection_closed", "{text}");
}

#[tokio::test]
async fn server_hangup_before_response_is_connection_closed() {
    let addr = serve(Script::Hangup).await;
    let (text, class) = failure(&format!("http://{addr}/api/v3")).await;
    assert_eq!(class, "connection_closed", "{text}");
}

#[tokio::test]
async fn refused_connection_is_connection_refused() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let (text, class) = failure(&format!("http://{addr}/api/v3")).await;
    assert_eq!(class, "connection_refused", "{text}");
}

#[tokio::test]
async fn failed_tls_handshake_is_tls() {
    let addr = serve(Script::NotTls).await;
    let (text, class) = failure(&format!("https://{addr}/api/v3")).await;
    assert_eq!(class, "tls", "{text}");
}
