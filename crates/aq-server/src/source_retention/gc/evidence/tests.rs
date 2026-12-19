//! Deterministic GC Git-call evidence: an in-memory aq-git peer and tokio's
//! paused clock, so every elapsed value below is exact.
use super::*;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncWriteExt, DuplexStream, duplex};

const DEADLINE: Duration = Duration::from_secs(5);
const fn ms(n: u64) -> Option<Duration> {
    Some(Duration::from_millis(n))
}

fn correlation() -> Correlation {
    Correlation {
        sweep: Uuid::new_v4(),
        task: Uuid::new_v4(),
        transfer: Some(Uuid::new_v4()),
        handle: Some(Uuid::new_v4()),
    }
}

fn release() -> Value {
    let operation = Uuid::new_v4();
    json!({"protocol_version":1,"request_id":operation,"operation_id":operation,
        "operation":"retention.release","repository_id":Uuid::new_v4(),
        "expected_binding_generation":1,"params":{"handle_id":Uuid::new_v4(),
        "expected_generation":7,"refs":[],"reason":"source_retention.keep_per_task"},
        "deadline_ms":5000})
}

fn confirmed(request: &Value) -> Vec<u8> {
    let mut reply = serde_json::to_vec(&json!({"protocol_version":1,
        "request_id":request["request_id"],"ok":true,"operation_id":request["operation_id"],
        "operation_state":"complete","result":{"state":"released"}}))
    .unwrap();
    reply.push(b'\n');
    reply
}

/// What the fake aq-git peer does after it has read the request line.
enum Peer {
    /// Reply after the delay.
    Reply(Duration, Vec<u8>),
    /// Send these bytes and then hold the connection open without a newline.
    Hold(Vec<u8>),
    /// Close the connection without sending a byte.
    Close,
}

fn serve(peer: Peer) -> DuplexStream {
    let (client, server) = duplex(64 * 1024);
    tokio::spawn(async move {
        let mut server = BufReader::new(server);
        let mut line = Vec::new();
        server.read_until(b'\n', &mut line).await.unwrap();
        match peer {
            Peer::Reply(delay, bytes) => {
                tokio::time::sleep(delay).await;
                server.get_mut().write_all(&bytes).await.unwrap();
                std::future::pending::<()>().await;
            }
            Peer::Hold(bytes) => {
                server.get_mut().write_all(&bytes).await.unwrap();
                std::future::pending::<()>().await;
            }
            Peer::Close => drop(server),
        }
    });
    client
}

async fn connected(stream: DuplexStream, after: Duration) -> std::io::Result<DuplexStream> {
    tokio::time::sleep(after).await;
    Ok(stream)
}

#[tokio::test(start_paused = true)]
async fn confirmed_call_records_connect_dispatch_and_reply_times() {
    let request = release();
    let stream = serve(Peer::Reply(Duration::from_millis(120), confirmed(&request)));
    let mut call = GitCall::new(correlation(), &request, DEADLINE);
    let result = call
        .call(connected(stream, Duration::from_millis(30)), &request)
        .await;
    assert_eq!(result.unwrap(), json!({"state":"released"}));
    assert_eq!(call.operation, "retention.release");
    assert_eq!(
        call.request_id,
        request["request_id"].as_str().unwrap().parse().ok()
    );
    assert_eq!(call.operation_id, call.request_id);
    assert_eq!(call.outcome, Some(Outcome::Confirmed));
    assert_eq!(call.stage, Stage::Confirm);
    assert_eq!(call.arrival, Arrival::Complete);
    assert_eq!(call.reply_bytes, confirmed(&request).len());
    assert_eq!(
        (
            call.connected,
            call.dispatched,
            call.first_byte,
            call.replied
        ),
        (ms(30), ms(30), ms(150), ms(150))
    );
    assert_eq!(call.elapsed, Duration::from_millis(150));
}

#[tokio::test(start_paused = true)]
async fn delayed_reply_inside_the_deadline_is_confirmed_with_its_delay() {
    let request = release();
    let stream = serve(Peer::Reply(
        Duration::from_millis(4_900),
        confirmed(&request),
    ));
    let mut call = GitCall::new(correlation(), &request, DEADLINE);
    call.call(connected(stream, Duration::ZERO), &request)
        .await
        .unwrap();
    assert_eq!(call.outcome, Some(Outcome::Confirmed));
    assert_eq!((call.dispatched, call.replied), (ms(0), ms(4_900)));
    assert_eq!(call.elapsed, Duration::from_millis(4_900));
}

#[tokio::test(start_paused = true)]
async fn silent_peer_times_out_waiting_for_a_reply_that_never_arrived() {
    let request = release();
    // Also the shape of a reply that arrives only after the deadline.
    let stream = serve(Peer::Reply(
        Duration::from_millis(5_001),
        confirmed(&request),
    ));
    let mut call = GitCall::new(correlation(), &request, DEADLINE);
    let error = call
        .call(connected(stream, Duration::from_millis(2)), &request)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, AppError::Maintenance(m) if m == "source retention aq-git deadline elapsed"),
        "a timeout is a typed retryable deferral, not Internal: {error:?}"
    );
    assert_eq!(call.outcome, Some(Outcome::TimedOut));
    assert_eq!(call.stage, Stage::Reply);
    assert_eq!(call.arrival, Arrival::None);
    assert_eq!(call.reply_bytes, 0);
    assert_eq!((call.connected, call.dispatched), (ms(2), ms(2)));
    assert_eq!((call.first_byte, call.replied), (None, None));
    assert_eq!(call.elapsed, DEADLINE);
}

#[tokio::test(start_paused = true)]
async fn partial_reply_times_out_as_arrived_but_incomplete() {
    let request = release();
    let reply = confirmed(&request);
    let half = reply[..reply.len() / 2].to_vec();
    let mut call = GitCall::new(correlation(), &request, DEADLINE);
    let stream = serve(Peer::Hold(half.clone()));
    assert!(
        call.call(connected(stream, Duration::ZERO), &request)
            .await
            .is_err()
    );
    assert_eq!(call.outcome, Some(Outcome::TimedOut));
    assert_eq!(call.stage, Stage::Reply);
    assert_eq!(call.arrival, Arrival::Partial);
    assert_eq!(call.reply_bytes, half.len());
    assert_eq!((call.first_byte, call.replied), (ms(0), None));
    assert_eq!(call.elapsed, DEADLINE);
}

#[tokio::test(start_paused = true)]
async fn stalled_connect_times_out_before_dispatch() {
    let request = release();
    let mut call = GitCall::new(correlation(), &request, DEADLINE);
    let never = std::future::pending::<std::io::Result<DuplexStream>>();
    assert!(call.call(never, &request).await.is_err());
    assert_eq!(call.outcome, Some(Outcome::TimedOut));
    assert_eq!(call.stage, Stage::Connect);
    assert_eq!((call.connected, call.dispatched), (None, None));
    assert_eq!(call.arrival, Arrival::None);
    assert_eq!(call.elapsed, DEADLINE);
}

#[tokio::test(start_paused = true)]
async fn closed_failed_and_unconfirmed_calls_are_distinguished() {
    let request = release();
    let mut closed = GitCall::new(correlation(), &request, DEADLINE);
    let stream = serve(Peer::Close);
    let error = closed
        .call(connected(stream, Duration::ZERO), &request)
        .await
        .unwrap_err();
    assert!(
        matches!(error, AppError::Conflict(_)),
        "frame error is unchanged"
    );
    assert_eq!(
        (closed.outcome, closed.stage, closed.arrival),
        (Some(Outcome::Closed), Stage::Confirm, Arrival::None)
    );

    let mut refused = GitCall::new(correlation(), &request, DEADLINE);
    let reply = format!(
        "{}\n",
        json!({"protocol_version":1,"request_id":request["request_id"],"ok":false})
    );
    let stream = serve(Peer::Reply(Duration::from_millis(7), reply.into_bytes()));
    let error = refused
        .call(connected(stream, Duration::ZERO), &request)
        .await
        .unwrap_err();
    assert!(matches!(error, AppError::Conflict(_)));
    assert_eq!(
        (refused.outcome, refused.arrival, refused.replied),
        (Some(Outcome::Unconfirmed), Arrival::Complete, ms(7))
    );

    let mut failed = GitCall::new(correlation(), &request, DEADLINE);
    let refused_connect = async {
        Err::<DuplexStream, _>(std::io::Error::from(std::io::ErrorKind::ConnectionRefused))
    };
    assert!(failed.call(refused_connect, &request).await.is_err());
    assert_eq!(
        (failed.outcome, failed.stage, failed.elapsed),
        (Some(Outcome::Failed), Stage::Connect, Duration::ZERO)
    );
}

/// A release intent saved before the budget was raised, as the stopped attempts' were.
fn legacy_release() -> Value {
    let mut request = release();
    request["deadline_ms"] = json!(5000);
    request
}

fn deadline_exceeded(request: &Value) -> Vec<u8> {
    let mut reply = serde_json::to_vec(&json!({"protocol_version":1,
        "request_id":request["request_id"],"ok":false,"operation_id":request["operation_id"],
        "operation_state":"pending","error":{"code":"deadline_exceeded"}}))
    .unwrap();
    reply.push(b'\n');
    reply
}

/// The production signature: aq-git needs about 6 s to release; the saved 5 s
/// budget made aq-server give up at exactly 5.0 s with `Internal`. Replayed now,
/// the same intent carries aq-git's whole release budget and is confirmed.
#[tokio::test(start_paused = true)]
async fn slow_release_of_a_saved_intent_completes_within_the_release_budget() {
    let saved = legacy_release();
    let request = with_release_deadline(&saved);
    let mut identity = request.clone();
    identity["deadline_ms"] = saved["deadline_ms"].clone();
    assert_eq!(identity, saved, "only the budget changes on replay");
    assert_eq!(request["deadline_ms"], 10_000);
    let wait = reply_wait(&request, DEADLINE);
    assert_eq!(wait, Duration::from_secs(15));

    let slow = Duration::from_millis(6_000);
    let stream = serve(Peer::Reply(slow, confirmed(&request)));
    let mut call = GitCall::new(correlation(), &request, wait);
    let result = call.call(connected(stream, Duration::ZERO), &request).await;
    assert_eq!(result.unwrap(), json!({"state":"released"}));
    assert_eq!(call.outcome, Some(Outcome::Confirmed));
    assert_eq!(call.replied, ms(6_000));
    assert_eq!(call.git_deadline, ms(10_000));

    // The former wait on the same slow peer: the 5.0 s timeout, now a typed
    // retryable deferral instead of the opaque `Internal`.
    let stream = serve(Peer::Reply(slow, confirmed(&saved)));
    let mut old = GitCall::new(correlation(), &saved, DEADLINE);
    let error = old.call(connected(stream, Duration::ZERO), &saved).await;
    assert!(matches!(error.unwrap_err(), AppError::Maintenance(_)));
    assert_eq!(old.outcome, Some(Outcome::TimedOut));
    assert_eq!(old.elapsed, DEADLINE);
}

/// aq-git finishes its journal scan before it checks the budget, so its own
/// `deadline_exceeded` arrives after the budget. It is read within the grace
/// as an unconfirmed outcome (the operation stays pending and is replayed),
/// never as a release.
#[tokio::test(start_paused = true)]
async fn aq_git_overrun_answer_is_read_after_its_budget_and_is_not_a_release() {
    let request = with_release_deadline(&legacy_release());
    let stream = serve(Peer::Reply(
        Duration::from_millis(11_400),
        deadline_exceeded(&request),
    ));
    let mut call = GitCall::new(correlation(), &request, reply_wait(&request, DEADLINE));
    let error = call
        .call(connected(stream, Duration::ZERO), &request)
        .await
        .unwrap_err();
    assert!(
        matches!(error, AppError::Conflict(_)),
        "outcome unconfirmed"
    );
    assert_eq!(call.outcome, Some(Outcome::Unconfirmed));
    assert_eq!(
        (call.arrival, call.replied),
        (Arrival::Complete, ms(11_400))
    );

    // A peer that never answers is still bounded: budget plus grace.
    let stream = serve(Peer::Hold(Vec::new()));
    let mut silent = GitCall::new(correlation(), &request, reply_wait(&request, DEADLINE));
    assert!(
        silent
            .call(connected(stream, Duration::ZERO), &request)
            .await
            .is_err()
    );
    assert_eq!(silent.outcome, Some(Outcome::TimedOut));
    assert_eq!(silent.elapsed, Duration::from_secs(15));
}

#[test]
fn reply_waits_are_bounded_by_the_release_budget() {
    let mut inspect = release();
    inspect["operation"] = json!("retention.inspect");
    inspect["deadline_ms"] = json!(5000);
    assert_eq!(reply_wait(&inspect, DEADLINE), Duration::from_secs(10));
    inspect["deadline_ms"] = json!(u64::MAX);
    assert_eq!(reply_wait(&inspect, DEADLINE), Duration::from_secs(15));
    inspect["deadline_ms"] = json!("5000");
    assert_eq!(reply_wait(&inspect, DEADLINE), Duration::from_secs(10));
    inspect.as_object_mut().unwrap().remove("deadline_ms");
    assert_eq!(reply_wait(&inspect, DEADLINE), Duration::from_secs(10));
}

/// The GC socket deadline Setting is the inspection budget and the grace past
/// any budget; the release keeps aq-git's whole release budget.
#[test]
fn reply_waits_follow_the_configured_gc_socket_deadline() {
    let second = Duration::from_secs(1);
    let mut inspect = release();
    inspect["operation"] = json!("retention.inspect");
    inspect["deadline_ms"] = json!(1000);
    assert_eq!(reply_wait(&inspect, second), Duration::from_secs(2));
    let release = with_release_deadline(&release());
    assert_eq!(reply_wait(&release, second), Duration::from_secs(11));
    // A deadline above the release budget still bounds an inspection by itself.
    let long = Duration::from_secs(30);
    inspect["deadline_ms"] = json!(30_000);
    assert_eq!(reply_wait(&inspect, long), Duration::from_secs(60));
    assert_eq!(reply_wait(&release, long), Duration::from_secs(40));
}

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);
impl std::io::Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Captured {
    type Writer = Captured;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

#[tokio::test(start_paused = true)]
async fn evidence_events_are_correlated_and_carry_no_payload_paths_or_credentials() {
    // Sensitive values are assembled at run time; none may reach the log.
    let secret = ["tok", "en-", &"q".repeat(24)].concat();
    let oid = "c0ffee".repeat(6) + "abcd";
    let refname = format!("refs/aq-git/transfers/{}", Uuid::new_v4());
    let path = "/srv/aq/private/git.sock";
    let mut request = release();
    request["params"]["refs"] = json!([{"name":refname,"oid":oid}]);
    request["params"]["credential"] = json!(secret);
    request["params"]["socket"] = json!(path);
    let correlation = correlation();

    let captured = Captured::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(captured.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let mut call = GitCall::new(correlation, &request, DEADLINE);
    call.configured_deadline = Some(DEADLINE);
    let stream = serve(Peer::Hold(
        format!("{{\"secret\":\"{secret}\"").into_bytes(),
    ));
    assert!(
        call.call(connected(stream, Duration::from_millis(1)), &request)
            .await
            .is_err()
    );
    call.emit();
    let mut checkpoint = Checkpoint::new(correlation, "source_retention.keep_per_task");
    checkpoint.intent = Intent::Saved;
    checkpoint.operation_id = call.operation_id;
    checkpoint.step = Step::Release;
    tokio::time::advance(Duration::from_millis(5_003)).await;
    checkpoint.finish(Disposition::Deferred);
    checkpoint.emit();

    let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    let lines: Vec<&str> = log.lines().filter(|l| l.contains(TARGET)).collect();
    assert_eq!(
        lines.len(),
        2,
        "one bounded event per call and checkpoint: {log}"
    );
    let operation = call.operation_id.unwrap().to_string();
    for line in &lines {
        assert!(line.contains(" WARN "), "{line}");
        for id in [
            correlation.sweep.to_string(),
            correlation.task.to_string(),
            correlation.transfer.unwrap().to_string(),
            operation.clone(),
        ] {
            assert!(line.contains(&id), "{id} missing from {line}");
        }
        let handle = format!("handle={}", correlation.handle.unwrap());
        for id in [handle] {
            assert!(line.contains(&id), "{id} missing from {line}");
        }
    }
    for field in [
        "event=\"git_call\"",
        "operation=\"retention.release\"",
        "stage=\"reply\"",
        "outcome=\"timed_out\"",
        "reply=\"partial\"",
        "connected_ms=1 dispatched_ms=1 first_byte_ms=1 replied_ms=- elapsed_ms=5000 deadline_ms=5000 git_deadline_ms=5000 configured_deadline_ms=5000",
    ] {
        assert!(
            lines[0].contains(field),
            "{field} missing from {}",
            lines[0]
        );
    }
    for field in [
        "event=\"checkpoint\"",
        "intent=\"saved\"",
        "step=\"release\"",
        "disposition=\"deferred\"",
        "inspected_ms=- intent_recorded_ms=-",
        "elapsed_ms=5003",
    ] {
        assert!(
            lines[1].contains(field),
            "{field} missing from {}",
            lines[1]
        );
    }
    for sensitive in [
        secret.as_str(),
        &oid,
        &refname,
        path,
        "handle_id",
        "\"secret\"",
    ] {
        assert!(!log.contains(sensitive), "{sensitive} leaked into {log}");
    }
}
