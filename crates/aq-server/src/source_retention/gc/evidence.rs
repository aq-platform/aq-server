//! Bounded, sanitized timing evidence for the settled-task GC request lifecycle.
//!
//! A sweep tick gets one sweep UUID. Every aq-git call emits one `git_call`
//! event and every checkpoint the sweep acts on emits one `checkpoint` event,
//! both on the [`TARGET`] log target and both carrying the sweep, task,
//! transfer and retention handle UUIDs plus the aq-git request and operation
//! UUIDs. Times are cumulative milliseconds from the start of that call or
//! checkpoint, so the last recorded mark shows which stage consumed the budget. A call's
//! `deadline_ms` is how long aq-server waits for the reply and its
//! `git_deadline_ms` the budget the request gave aq-git: a reply after the
//! latter but before the former is aq-git's own answer to an overrun.
//! `configured_deadline_ms` is the GC socket deadline Setting in force. Fields
//! are fixed: UUIDs, fixed stage and outcome names, millisecond counts and a
//! reply byte count. Request and reply payloads, refs, object IDs, error text, credentials
//! and filesystem paths are never recorded. Elapsed time uses tokio's clock,
//! so tests with paused time observe exact values.
use super::*;
use std::{fmt, future::Future};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    time::Instant,
};

pub const TARGET: &str = "aq_server::source_retention::gc::evidence";

/// The sweep, task and (once known) checkpoint transfer an event belongs to.
#[derive(Clone, Copy, Debug)]
pub struct Correlation {
    pub sweep: Uuid,
    pub task: Uuid,
    pub transfer: Option<Uuid>,
    /// The checkpoint's aq-git retention handle.
    pub handle: Option<Uuid>,
}

/// The aq-git call stage in flight (or reached) when the call ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Admission,
    Connect,
    Dispatch,
    Reply,
    Confirm,
}

/// Whether aq-git's reply arrived: no byte, some bytes without a complete
/// frame, or a complete newline-terminated frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arrival {
    None,
    Partial,
    Complete,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// aq-git confirmed the request (and operation, when it has one).
    Confirmed,
    /// Bulk transport capacity was exhausted; no call was made.
    Busy,
    /// Connect, write or read failed with an I/O error at `stage`.
    Failed,
    /// aq-git closed the connection without sending a byte.
    Closed,
    /// The reply frame was oversized, truncated or not JSON.
    Invalid,
    /// A reply arrived but did not confirm the request or operation.
    Unconfirmed,
    /// The call deadline elapsed at `stage`.
    TimedOut,
}

/// Evidence for one aq-git call made by the GC sweep.
#[derive(Debug)]
pub struct GitCall {
    pub correlation: Correlation,
    pub operation: &'static str,
    pub request_id: Option<Uuid>,
    pub operation_id: Option<Uuid>,
    /// How long this call waits locally for aq-git's reply.
    pub deadline: Duration,
    /// The budget the request gave aq-git (`deadline_ms`), when it carries one.
    pub git_deadline: Option<Duration>,
    /// The GC socket deadline Setting this call was made under.
    pub configured_deadline: Option<Duration>,
    started: Instant,
    pub stage: Stage,
    pub connected: Option<Duration>,
    pub dispatched: Option<Duration>,
    pub first_byte: Option<Duration>,
    pub replied: Option<Duration>,
    pub elapsed: Duration,
    pub reply_bytes: usize,
    pub arrival: Arrival,
    pub outcome: Option<Outcome>,
}

fn uuid_field(request: &Value, key: &str) -> Option<Uuid> {
    request.get(key)?.as_str()?.parse().ok()
}

impl GitCall {
    pub fn new(correlation: Correlation, request: &Value, deadline: Duration) -> Self {
        // Only the fixed operations this sweep builds are named.
        let operation = match request["operation"].as_str() {
            Some("retention.inspect") => "retention.inspect",
            Some("retention.release") => "retention.release",
            _ => "other",
        };
        Self {
            correlation,
            operation,
            request_id: uuid_field(request, "request_id"),
            operation_id: uuid_field(request, "operation_id"),
            deadline,
            git_deadline: request["deadline_ms"].as_u64().map(Duration::from_millis),
            configured_deadline: None,
            started: Instant::now(),
            stage: Stage::Admission,
            connected: None,
            dispatched: None,
            first_byte: None,
            replied: None,
            elapsed: Duration::ZERO,
            reply_bytes: 0,
            arrival: Arrival::None,
            outcome: None,
        }
    }
    fn mark(&self) -> Option<Duration> {
        Some(self.started.elapsed())
    }
    pub fn busy(&mut self) {
        self.elapsed = self.started.elapsed();
        self.outcome = Some(Outcome::Busy);
    }

    /// Run one request over `connect`'s stream within the call deadline. The
    /// errors are the sweep's original errors, except that an elapsed deadline
    /// is a typed retryable deferral rather than `Internal`; only the evidence
    /// is added.
    pub async fn call<S, C>(&mut self, connect: C, request: &Value) -> Result<Value>
    where
        C: Future<Output = std::io::Result<S>>,
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let mut frame = Vec::new();
        let deadline = self.deadline;
        let attempt = async {
            self.stage = Stage::Connect;
            let socket = connect.await.map_err(internal)?;
            self.connected = self.mark();
            self.stage = Stage::Dispatch;
            let mut stream = BufReader::new(socket);
            let mut bytes = serde_json::to_vec(request).map_err(internal)?;
            bytes.push(b'\n');
            stream.get_mut().write_all(&bytes).await.map_err(internal)?;
            self.dispatched = self.mark();
            self.stage = Stage::Reply;
            let mut reader = stream.take(32769);
            if !reader.fill_buf().await.map_err(internal)?.is_empty() {
                self.first_byte = self.mark();
            }
            reader
                .read_until(b'\n', &mut frame)
                .await
                .map_err(internal)?;
            self.replied = self.mark();
            self.stage = Stage::Confirm;
            if frame.len() > 32768 || frame.last() != Some(&b'\n') {
                self.outcome = Some(if frame.is_empty() {
                    Outcome::Closed
                } else {
                    Outcome::Invalid
                });
                return Err(conflict("invalid aq-git GC frame"));
            }
            let reply: Value = serde_json::from_slice(&frame).map_err(|e| {
                self.outcome = Some(Outcome::Invalid);
                internal(e)
            })?;
            confirm_operation(&reply, request).inspect_err(|_| {
                self.outcome = Some(Outcome::Unconfirmed);
            })?;
            Ok(reply["result"].clone())
        };
        let result = tokio::time::timeout(deadline, attempt).await;
        self.elapsed = self.started.elapsed();
        self.reply_bytes = frame.len();
        self.arrival = if frame.last() == Some(&b'\n') {
            Arrival::Complete
        } else if frame.is_empty() && self.first_byte.is_none() {
            Arrival::None
        } else {
            Arrival::Partial
        };
        self.outcome = Some(match &result {
            Err(_) => Outcome::TimedOut,
            Ok(Ok(_)) => Outcome::Confirmed,
            Ok(Err(_)) => self.outcome.unwrap_or(Outcome::Failed),
        });
        result.map_err(|_| deferred("source retention aq-git deadline elapsed"))?
    }

    pub fn emit(&self) {
        let c = &self.correlation;
        macro_rules! event {
            ($level:ident) => {
                tracing::$level!(
                    target: TARGET,
                    event = "git_call",
                    sweep = %c.sweep,
                    task = %c.task,
                    transfer = %Id(c.transfer),
                    handle = %Id(c.handle),
                    operation = self.operation,
                    request_id = %Id(self.request_id),
                    operation_id = %Id(self.operation_id),
                    stage = self.stage.as_str(),
                    outcome = self.outcome.map_or("unknown", Outcome::as_str),
                    reply = self.arrival.as_str(),
                    reply_bytes = self.reply_bytes,
                    connected_ms = %Ms(self.connected),
                    dispatched_ms = %Ms(self.dispatched),
                    first_byte_ms = %Ms(self.first_byte),
                    replied_ms = %Ms(self.replied),
                    elapsed_ms = %Ms(Some(self.elapsed)),
                    deadline_ms = %Ms(Some(self.deadline)),
                    git_deadline_ms = %Ms(self.git_deadline),
                    configured_deadline_ms = %Ms(self.configured_deadline),
                    "source retention GC git call"
                )
            };
        }
        if self.outcome == Some(Outcome::Confirmed) {
            event!(info);
        } else {
            event!(warn);
        }
    }
}

/// How the checkpoint's release request was obtained.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Intent {
    /// Not reached.
    None,
    /// An earlier sweep recorded the request; it is replayed unchanged.
    Saved,
    /// This sweep recorded the request.
    Created,
    /// Another sweep recorded the request first; its request is used.
    Existing,
}

/// The checkpoint lifecycle stage in flight (or reached) when it ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Inspect,
    Intent,
    IntentConfirm,
    Authority,
    Release,
    Record,
    /// Not attempted: an earlier aq-git call for the same repository hit the
    /// deadline during this sweep.
    Held,
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disposition {
    Released,
    /// The task became protected after the intent was recorded.
    Protected,
    Deferred,
}

/// Evidence for one checkpoint release: intent creation and confirmation,
/// the authority recheck, the release call and its recorded confirmation.
#[derive(Debug)]
pub struct Checkpoint {
    pub correlation: Correlation,
    pub reason: &'static str,
    started: Instant,
    pub step: Step,
    pub intent: Intent,
    pub operation_id: Option<Uuid>,
    pub inspected: Option<Duration>,
    pub intent_recorded: Option<Duration>,
    pub intent_confirmed: Option<Duration>,
    pub authority_checked: Option<Duration>,
    pub release_replied: Option<Duration>,
    pub recorded: Option<Duration>,
    pub elapsed: Duration,
    pub disposition: Option<Disposition>,
}

impl Checkpoint {
    pub fn new(correlation: Correlation, reason: &'static str) -> Self {
        Self {
            correlation,
            reason,
            started: Instant::now(),
            step: Step::Inspect,
            intent: Intent::None,
            operation_id: None,
            inspected: None,
            intent_recorded: None,
            intent_confirmed: None,
            authority_checked: None,
            release_replied: None,
            recorded: None,
            elapsed: Duration::ZERO,
            disposition: None,
        }
    }
    pub fn mark(&self) -> Option<Duration> {
        Some(self.started.elapsed())
    }
    pub fn finish(&mut self, disposition: Disposition) {
        self.elapsed = self.started.elapsed();
        self.disposition = Some(disposition);
        if disposition != Disposition::Deferred {
            self.step = Step::Done;
        }
    }
    pub fn emit(&self) {
        let c = &self.correlation;
        macro_rules! event {
            ($level:ident) => {
                tracing::$level!(
                    target: TARGET,
                    event = "checkpoint",
                    sweep = %c.sweep,
                    task = %c.task,
                    transfer = %Id(c.transfer),
                    handle = %Id(c.handle),
                    operation_id = %Id(self.operation_id),
                    reason = self.reason,
                    intent = self.intent.as_str(),
                    step = self.step.as_str(),
                    disposition = self.disposition.map_or("unknown", Disposition::as_str),
                    inspected_ms = %Ms(self.inspected),
                    intent_recorded_ms = %Ms(self.intent_recorded),
                    intent_confirmed_ms = %Ms(self.intent_confirmed),
                    authority_checked_ms = %Ms(self.authority_checked),
                    release_replied_ms = %Ms(self.release_replied),
                    recorded_ms = %Ms(self.recorded),
                    elapsed_ms = %Ms(Some(self.elapsed)),
                    "source retention GC checkpoint"
                )
            };
        }
        if self.disposition == Some(Disposition::Deferred) {
            event!(warn);
        } else {
            event!(info);
        }
    }
}

macro_rules! names {
    ($ty:ty { $($variant:ident => $name:literal),* $(,)? }) => {
        impl $ty {
            pub fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $name),* }
            }
        }
    };
}
names!(Stage { Admission => "admission", Connect => "connect", Dispatch => "dispatch", Reply => "reply", Confirm => "confirm" });
names!(Arrival { None => "none", Partial => "partial", Complete => "complete" });
names!(Outcome { Confirmed => "confirmed", Busy => "busy", Failed => "failed", Closed => "closed", Invalid => "invalid", Unconfirmed => "unconfirmed", TimedOut => "timed_out" });
names!(Intent { None => "none", Saved => "saved", Created => "created", Existing => "existing" });
names!(Step { Inspect => "inspect", Intent => "intent", IntentConfirm => "intent_confirm", Authority => "authority", Release => "release", Record => "record", Held => "held", Done => "done" });
names!(Disposition { Released => "released", Protected => "protected", Deferred => "deferred" });

/// Whole milliseconds, or `-` for a stage that was not reached.
pub struct Ms(pub Option<Duration>);
impl fmt::Display for Ms {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(d) => write!(f, "{}", d.as_millis()),
            None => f.write_str("-"),
        }
    }
}
struct Id(Option<Uuid>);
impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(id) => id.fmt(f),
            None => f.write_str("-"),
        }
    }
}

#[cfg(test)]
mod tests;
