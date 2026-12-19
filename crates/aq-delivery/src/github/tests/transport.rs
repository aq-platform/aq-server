//! A GitHub transport failure names its cause class beside reqwest's stage
//! text ("error sending request", "error decoding response body"), never the
//! URL or a credential.
use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// What the stand-in does with each connection after reading the request head.
#[derive(Clone, Copy)]
enum Fault {
    /// Never answers.
    Silent,
    /// Sends the response head and part of a longer body, then waits.
    StalledBody,
    /// Sends the response head and part of a longer body, then closes.
    ClosedBody,
    /// Closes without answering.
    Hangup,
}

async fn read_head(stream: &mut TcpStream) {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).await.unwrap_or(0) == 1 {
        head.push(byte[0]);
    }
}

async fn faulty(fault: Fault) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut open = Vec::new();
        while let Ok((mut stream, _)) = listener.accept().await {
            read_head(&mut stream).await;
            let partial = b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 64\r\n\r\n{\"partial\":";
            match fault {
                Fault::Silent => open.push(stream),
                Fault::StalledBody => {
                    stream.write_all(partial).await.unwrap();
                    open.push(stream);
                }
                Fault::ClosedBody => {
                    stream.write_all(partial).await.unwrap();
                    drop(stream);
                }
                Fault::Hangup => drop(stream),
            }
        }
    });
    format!("http://{addr}/api/v3")
}

async fn failure(base: &str, timeout: std::time::Duration) -> GitHubApiError {
    let client = GitHubClient::new(base, timeout).unwrap();
    let secret = format!("app-{}", "j".repeat(24));
    client
        .send::<Value>(
            ApiRequest::new(
                reqwest::Method::GET,
                "/repos/Acme/widgets/commits/abc/check-runs",
            ),
            Auth::App(&secret),
        )
        .await
        .unwrap_err()
}

fn assert_clean(error: &GitHubApiError) {
    let text = error.to_string();
    assert!(!text.contains("127.0.0.1"), "no URL: {text}");
    assert!(!text.contains("check-runs"), "no path: {text}");
    assert!(!text.contains("jjjj"), "no credential: {text}");
}

#[tokio::test]
async fn a_request_timeout_is_reported_as_a_timeout() {
    let base = faulty(Fault::Silent).await;
    let error = failure(&base, std::time::Duration::from_millis(300)).await;
    assert_eq!(
        error,
        GitHubApiError::Transport("error sending request (timeout)".into())
    );
    assert_eq!(
        error.to_string(),
        "github_transport: error sending request (timeout)"
    );
    assert_clean(&error);
}

#[tokio::test]
async fn a_body_that_stalls_past_the_timeout_is_a_body_timeout() {
    let base = faulty(Fault::StalledBody).await;
    let error = failure(&base, std::time::Duration::from_millis(300)).await;
    assert_eq!(
        error,
        GitHubApiError::Transport("error decoding response body (timeout)".into())
    );
    assert_clean(&error);
}

#[tokio::test]
async fn a_body_cut_short_is_a_closed_connection() {
    let base = faulty(Fault::ClosedBody).await;
    let error = failure(&base, std::time::Duration::from_secs(5)).await;
    assert_eq!(
        error,
        GitHubApiError::Transport("error decoding response body (connection_closed)".into())
    );
    assert_clean(&error);
}

#[tokio::test]
async fn a_hangup_before_the_response_is_a_closed_connection() {
    let base = faulty(Fault::Hangup).await;
    let error = failure(&base, std::time::Duration::from_secs(5)).await;
    assert_eq!(
        error,
        GitHubApiError::Transport("error sending request (connection_closed)".into())
    );
    assert_clean(&error);
}

#[tokio::test]
async fn a_refused_connection_is_reported_as_refused() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let error = failure(
        &format!("http://{addr}/api/v3"),
        std::time::Duration::from_secs(5),
    )
    .await;
    assert_eq!(
        error,
        GitHubApiError::Transport("error sending request (connection_refused)".into())
    );
    assert_clean(&error);
}

#[tokio::test]
async fn a_tls_failure_is_reported_as_tls() {
    // A plain HTTP listener answering a TLS client hello fails the handshake.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf).await;
            let _ = stream
                .write_all(b"HTTP/1.1 400 Bad Request\r\ncontent-length: 0\r\n\r\n")
                .await;
        }
    });
    let error = failure(
        &format!("https://{addr}/api/v3"),
        std::time::Duration::from_secs(5),
    )
    .await;
    assert_eq!(
        error,
        GitHubApiError::Transport("error sending request (tls)".into())
    );
    assert_clean(&error);
}
