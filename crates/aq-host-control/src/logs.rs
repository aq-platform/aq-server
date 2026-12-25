//! `server.logs`: a bounded, redacted tail of one log the host file names.
//!
//! A separate request type in the existing spool (`requests/<id>.logs`,
//! `receipts/<id>.logs`), served beside the operations, so a log can be read
//! while a deploy runs. Only a source's name and a line count cross the spool:
//! which command reads a source is the host file's.
//!
//! Every bound here sits inside the server's request deadline (15 s for the
//! route's lane): the host answers each request on its own, so a listing never
//! waits behind a read, one read takes at most [`READ_LIMIT`], and the server
//! stops waiting after [`ANSWER_LIMIT`] with an error that says which stage
//! did not answer, before the deadline turns it into a generic refusal.
use crate::{
    host::{drain, ended},
    output::{Tail, redact, take_tail},
    spool::{Spool, read_bounded, write_new},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{process::Command, sync::Semaphore, task::JoinSet, time::sleep};
use uuid::Uuid;

const DEFAULT_LINES: u32 = 300;
const DEFAULT_BYTES: usize = 32 * 1024;
const EXTENSION: &str = "logs";
/// The longest one source's command may run; shorter than [`ANSWER_LIMIT`],
/// so a source that hangs is answered as unavailable, not as no answer.
pub const READ_LIMIT: Duration = Duration::from_secs(8);
/// How long the server waits for the host: one read and two polls, and well
/// within the server's 15 s request deadline.
pub const ANSWER_LIMIT: Duration = Duration::from_secs(11);
/// How often the host looks for log requests.
const POLL: Duration = Duration::from_millis(200);
/// Sources read at once; a request beyond them is answered as unavailable.
const READERS: usize = 4;
/// An answer nobody took is removed after this.
const KEEP_ANSWER: Duration = Duration::from_secs(120);

/// The host file's `[server_logs]`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The most lines one read returns. 0: the default, 300.
    #[serde(default)]
    pub max_lines: u32,
    /// The most bytes one read returns. 0: the default, 32768.
    #[serde(default)]
    pub max_bytes: usize,
    /// Name to argument vector (no shell). `{lines}` is the line count.
    pub sources: BTreeMap<String, Vec<String>>,
}

impl Config {
    pub fn validate(&self) -> Result<(), String> {
        for (name, argv) in &self.sources {
            if argv.first().is_none_or(String::is_empty)
                || !argv.iter().any(|a| a.contains("{lines}"))
            {
                return Err(format!(
                    "server_logs.sources.{name} must be a command with a {{lines}} argument"
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ask {
    source: Option<String>,
    lines: Option<u32>,
    expires: u64,
}

/// What the host read. `available` is false, with the `reason`, for a source
/// that is not configured or could not be read.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Answer {
    /// Every source the host file names.
    pub sources: Vec<String>,
    pub source: Option<String>,
    pub available: bool,
    pub reason: Option<String>,
    pub text: String,
    /// Older output was left out to stay within the byte bound.
    pub truncated: bool,
    /// Sources whose last read failed, with the reason, and those a read is
    /// still waiting on. Listing reads no source; this is what the host saw.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub unavailable: BTreeMap<String, String>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// The server's side: asks the host and waits for its answer, at most
/// [`ANSWER_LIMIT`]. Without a `source` the answer only lists the sources.
pub async fn read(
    spool_dir: &Path,
    source: Option<String>,
    lines: Option<u32>,
) -> io::Result<Answer> {
    read_within(spool_dir, source, lines, ANSWER_LIMIT).await
}

/// [`read`] with its own bound. An [`io::ErrorKind::TimedOut`] error names
/// the stage that did not answer and the source.
pub async fn read_within(
    spool_dir: &Path,
    source: Option<String>,
    lines: Option<u32>,
    limit: Duration,
) -> io::Result<Answer> {
    let file = format!("{}.{EXTENSION}", Uuid::new_v4());
    let (request, answer) = (
        spool_dir.join("requests").join(&file),
        spool_dir.join("receipts").join(&file),
    );
    let what = match &source {
        Some(name) => format!("source {name:?}"),
        None => "the list of sources".to_owned(),
    };
    let ask = Ask {
        source,
        lines,
        // Whole seconds, rounded up: the host drops an ask past it.
        expires: now() + limit.as_secs() + 1,
    };
    fs::create_dir_all(spool_dir.join("requests"))?;
    write_new(&request, &ask)?;
    let waited = tokio::time::timeout(limit, async {
        loop {
            // Not `read_bounded`: the host file sets this bound.
            match fs::read(&answer) {
                Ok(bytes) => return Ok(serde_json::from_slice(&bytes)?),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    // The host takes the request file when it starts on it.
    let taken = !request.exists();
    let _ = fs::remove_file(&request);
    let _ = fs::remove_file(&answer);
    waited.map_err(|_| {
        let secs = limit.as_secs_f32();
        let stage = if taken {
            format!("host control took the request for {what} but did not answer in {secs} s")
        } else {
            format!(
                "host control did not take the request for {what} in {secs} s; \
                 it may be stopped or an older build"
            )
        };
        io::Error::new(io::ErrorKind::TimedOut, stage)
    })?
}

/// The host's side of `server.logs`: answers each request on its own.
#[derive(Clone)]
pub struct Reader {
    config: Arc<Config>,
    secrets: Arc<[String]>,
    readers: Arc<Semaphore>,
    read_limit: Duration,
    /// Source to the reason its last read failed, or that a read is running.
    seen: Arc<Mutex<BTreeMap<String, String>>>,
}

impl Reader {
    pub fn new(config: Config, secrets: Vec<String>) -> Self {
        Self::with_read_limit(config, secrets, READ_LIMIT)
    }
    pub fn with_read_limit(config: Config, secrets: Vec<String>, read_limit: Duration) -> Self {
        Self {
            config: Arc::new(config),
            secrets: secrets.into(),
            readers: Arc::new(Semaphore::new(READERS)),
            read_limit,
            seen: Arc::default(),
        }
    }

    /// Starts on the log requests now waiting, each in its own task in `into`.
    pub fn start(&self, spool: &Spool, into: &mut JoinSet<()>) -> io::Result<()> {
        let receipts = spool.dir.join("receipts");
        for path in files(&receipts)? {
            let age = fs::metadata(&path).and_then(|m| m.modified());
            if age.is_ok_and(|at| at.elapsed().is_ok_and(|age| age > KEEP_ANSWER)) {
                let _ = fs::remove_file(path);
            }
        }
        for path in files(&spool.dir.join("requests"))? {
            let ask = read_bounded(&path).and_then(|b| Ok(serde_json::from_slice::<Ask>(&b)?));
            let receipt = path.file_name().map(|name| receipts.join(name));
            // Taken now, so the next pass does not start it again; the
            // server reads its absence as "started on".
            let _ = fs::remove_file(&path);
            let (Ok(ask), Some(receipt)) = (ask, receipt) else {
                continue;
            };
            if now() >= ask.expires {
                // The server has given up on it.
                continue;
            }
            let reader = self.clone();
            into.spawn(async move {
                let answer = reader.answer(ask).await;
                let written = fs::create_dir_all(receipt.parent().unwrap_or(Path::new(".")))
                    .and_then(|()| write_new(&receipt, &answer));
                if let Err(error) = written {
                    tracing::error!(%error, "cannot answer a log request");
                }
            });
        }
        Ok(())
    }

    /// One request's answer. Only a read of a named source runs a command,
    /// and at most [`READERS`] run at once; listing never waits for one.
    async fn answer(&self, ask: Ask) -> Answer {
        let source = ask
            .source
            .clone()
            .filter(|s| self.config.sources.contains_key(s));
        let Some(name) = source else {
            let mut answer = read_source(ask, &self.config, &self.secrets, self.read_limit).await;
            answer.unavailable = lock(&self.seen).clone();
            return answer;
        };
        let Ok(_permit) = self.readers.clone().try_acquire_owned() else {
            return Answer {
                sources: self.config.sources.keys().cloned().collect(),
                source: Some(name),
                reason: Some(format!(
                    "host control is already reading {READERS} logs; retry when one ends"
                )),
                unavailable: lock(&self.seen).clone(),
                ..Answer::default()
            };
        };
        let running = format!("a read started at {} (Unix seconds) has not ended", now());
        lock(&self.seen).insert(name.clone(), running);
        let mut answer = read_source(ask, &self.config, &self.secrets, self.read_limit).await;
        let mut seen = lock(&self.seen);
        match (&answer.reason, answer.available) {
            (Some(reason), false) => seen.insert(name, reason.clone()),
            _ => seen.remove(&name),
        };
        answer.unavailable = seen.clone();
        answer
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// The host's side, for as long as the daemon runs.
pub async fn serve(spool: Spool, config: Config, secrets: Vec<String>) {
    serve_with(spool, Reader::new(config, secrets)).await
}

/// [`serve`] with a given [`Reader`].
pub async fn serve_with(spool: Spool, reader: Reader) {
    let mut answering = JoinSet::new();
    loop {
        if let Err(error) = reader.start(&spool, &mut answering) {
            tracing::error!(%error, "cannot answer a log request");
        }
        while answering.try_join_next().is_some() {}
        sleep(POLL).await;
    }
}

/// Answers the log requests now waiting, and waits until they are answered.
pub async fn answer_waiting(spool: &Spool, config: &Config, secrets: &[String]) -> io::Result<()> {
    let reader = Reader::new(config.clone(), secrets.to_vec());
    let mut answering = JoinSet::new();
    reader.start(spool, &mut answering)?;
    while answering.join_next().await.is_some() {}
    Ok(())
}

fn files(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    Ok(entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == EXTENSION))
        .collect())
}

/// Reads one source, its command bounded by `limit`.
async fn read_source(ask: Ask, config: &Config, secrets: &[String], limit: Duration) -> Answer {
    let mut answer = Answer {
        sources: config.sources.keys().cloned().collect(),
        source: ask.source,
        ..Answer::default()
    };
    let Some(name) = &answer.source else {
        answer.reason = Some("no source was named; sources lists them".into());
        return answer;
    };
    let Some(argv) = config.sources.get(name) else {
        answer.reason = Some("the host file's [server_logs.sources] does not name it".into());
        return answer;
    };
    let or = |value: u32, default| if value == 0 { default } else { value };
    let max_lines = or(config.max_lines, DEFAULT_LINES);
    let lines = ask.lines.unwrap_or(max_lines).clamp(1, max_lines);
    let max_bytes = match config.max_bytes {
        0 => DEFAULT_BYTES,
        bytes => bytes,
    };
    tracing::info!(source = %name, lines, "reading a log for the server");
    let argv: Vec<String> = argv
        .iter()
        .map(|a| a.replace("{lines}", &lines.to_string()))
        .collect();
    // Twice the bound: the partial first line and redaction take some of it.
    let tail = Mutex::new(Tail::keeping(max_bytes.saturating_mul(2)));
    let failed = run(&argv, &tail, limit).await.err();
    let tail = tail.into_inner().unwrap_or_else(|e| e.into_inner());
    // Redacted before it is cut, so a cut cannot part a value from its name.
    let text = redact(without_cut_key(&tail.text()), secrets);
    let kept = take_tail(&text, max_bytes);
    answer.available = failed.is_none();
    answer.truncated = tail.cut() || kept.len() < text.trim_end().len();
    answer.text = kept.to_owned();
    answer.reason = failed;
    answer
}

/// A tail can start inside a private key whose first line it lost, which
/// [`redact`] cannot recognize: drops the lines up to the key's end.
fn without_cut_key(text: &str) -> &str {
    let Some(marker) = text.find("PRIVATE KEY-----") else {
        return text;
    };
    let line = text[..marker].rfind('\n').map_or(0, |i| i + 1);
    let marked = &text[line..marker];
    if marked.contains("-----BEGIN") || !marked.contains("-----END") {
        return text;
    }
    text[marker..].split_once('\n').map_or("", |(_, rest)| rest)
}

/// Runs a source's command into `tail`; Err says why it cannot be read.
async fn run(argv: &[String], tail: &Mutex<Tail>, limit: Duration) -> Result<(), String> {
    let cannot = |e: io::Error| format!("cannot run `{}`: {e}", argv[0]);
    // One pipe for both streams: lines stay whole and in order.
    let (reader, writer) = io::pipe().map_err(cannot)?;
    let reader = tokio::net::unix::pipe::Receiver::from_owned_fd(reader.into()).map_err(cannot)?;
    let mut child = {
        let mut command = Command::new(&argv[0]);
        command
            .args(&argv[1..])
            .stdin(Stdio::null())
            .stdout(writer.try_clone().map_err(cannot)?)
            .stderr(writer)
            .process_group(0)
            .kill_on_drop(true);
        // Dropped here with its ends of the pipe, so the read below can end.
        command.spawn().map_err(cannot)?
    };
    let group = child.id().map(|id| nix::unistd::Pid::from_raw(id as i32));
    let finished = tokio::time::timeout(limit, async {
        drain(reader, tail).await;
        child.wait().await
    })
    .await;
    match finished {
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(Ok(status)) => Err(format!("`{}` ended with {}", argv[0], ended(status))),
        Ok(Err(e)) => Err(cannot(e)),
        Err(_) => {
            if let Some(group) = group {
                let _ = nix::sys::signal::killpg(group, nix::sys::signal::Signal::SIGKILL);
            }
            Err(format!(
                "`{}` gave no answer in {} s",
                argv[0],
                limit.as_secs_f32()
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(text: &str) -> Config {
        let config: Config = toml::from_str(text).unwrap();
        config.validate().unwrap();
        config
    }
    async fn ask(config: &Config, source: &str, lines: Option<u32>) -> Answer {
        let ask = Ask {
            source: Some(source.into()),
            lines,
            expires: 0,
        };
        read_source(ask, config, &["host-only-value".into()], READ_LIMIT).await
    }

    #[tokio::test]
    async fn a_read_is_bounded_and_redacted() {
        let dir = tempfile::tempdir().unwrap();
        // Assembled at run time: no credential-shaped literal in the source.
        let filler = "A1b2C3d4E5f6G7h8I9j0";
        let secrets = [
            ["ghs", "_", filler].concat(),
            ["ghp", "_", filler].concat(),
            ["github", "_pat_", filler].concat(),
            ["sk", "-", filler].concat(),
            "abcdefgh+tail/of==".into(),
            "hunter22".into(),
            "pw0rdpw0rd".into(),
            "host-only-value".into(),
        ];
        let log = format!(
            "old line\ngot {} {} {} {}\nAuthorization: Bearer {}\n\
             GET https://bot:{}@example.test/x\nPGPASSWORD={} psql\necho {}\nlast line\n",
            secrets[0],
            secrets[1],
            secrets[2],
            secrets[3],
            secrets[4],
            secrets[5],
            secrets[6],
            secrets[7]
        );
        fs::write(dir.path().join("log"), log).unwrap();
        let tail = |bounds: &str| {
            config(&format!(
                "{bounds}\n[sources]\nserver=['tail','-n','{{lines}}',{:?}]",
                dir.path().join("log")
            ))
        };
        let all = ask(&tail(""), "server", None).await;
        assert!(all.available && !all.truncated, "{all:?}");
        assert!(all.text.starts_with("old line\n") && all.text.ends_with("last line"));
        for secret in secrets.iter().map(String::as_str).chain(["tail/of"]) {
            assert!(!all.text.contains(secret), "{secret} in {}", all.text);
        }
        // The host's line bound wins over the caller's, and 0 asks for one line.
        let two = ask(&tail("max_lines=2"), "server", Some(500)).await;
        assert_eq!(two.text.lines().count(), 2);
        assert_eq!(ask(&tail(""), "server", Some(0)).await.text, "last line");
        let small = ask(&tail("max_bytes=12"), "server", None).await;
        assert_eq!((small.text.as_str(), small.truncated), ("last line", true));
    }

    #[tokio::test]
    async fn a_source_that_cannot_be_read_is_unavailable_with_the_reason() {
        let config = config(
            "[sources]\nlaptop=['sh','-c','echo no route to host >&2; exit 255 # {lines}']\n\
             gone=['/nonexistent/tool','{lines}']",
        );
        let laptop = ask(&config, "laptop", None).await;
        assert!(!laptop.available);
        assert_eq!(laptop.text, "no route to host");
        assert_eq!(
            laptop.reason.as_deref(),
            Some("`sh` ended with exit code 255")
        );
        assert!(!ask(&config, "gone", None).await.available);
        let unknown = ask(&config, "server; id", None).await;
        assert!(!unknown.available && unknown.text.is_empty());
        assert_eq!(unknown.sources, ["gone", "laptop"]);
    }

    /// A source that hangs neither holds up a listing nor fails the call: the
    /// listing answers at once, the read answers unavailable with the reason
    /// within the server's wait, and the next listing names that source.
    #[tokio::test]
    async fn a_hung_source_does_not_hold_up_listing_or_fail_the_call() {
        let dir = tempfile::tempdir().unwrap();
        let config =
            config("[sources]\nhung=['sh','-c','sleep 600 # {lines}']\nok=['echo','{lines}']");
        let reader = Reader::with_read_limit(config, Vec::new(), Duration::from_millis(1500));
        let host = serve_with(Spool::new(dir.path()), reader);
        let calls = async {
            let limit = Duration::from_secs(5);
            let hung = read_within(dir.path(), Some("hung".into()), None, limit);
            let list = async {
                // Asked after the hung read has started.
                sleep(Duration::from_millis(400)).await;
                let started = std::time::Instant::now();
                let list = read_within(dir.path(), None, None, limit).await.unwrap();
                (list, started.elapsed())
            };
            let (hung, (list, listed_in)) = tokio::join!(hung, list);
            let ok = read_within(dir.path(), Some("ok".into()), Some(3), limit).await;
            let after = read_within(dir.path(), None, None, limit).await.unwrap();
            (hung.unwrap(), list, listed_in, ok.unwrap(), after)
        };
        let (hung, list, listed_in, ok, after) = tokio::select! {
            calls = calls => calls,
            () = host => unreachable!(),
        };
        assert!(
            listed_in < Duration::from_secs(1),
            "listing took {listed_in:?}"
        );
        assert_eq!(list.sources, ["hung", "ok"]);
        assert!(
            list.unavailable["hung"].contains("has not ended"),
            "{list:?}"
        );
        assert!(!hung.available, "{hung:?}");
        assert_eq!(hung.reason.as_deref(), Some("`sh` gave no answer in 1.5 s"));
        assert!(ok.available && ok.text == "3", "{ok:?}");
        let unavailable: Vec<_> = after.unavailable.iter().collect();
        assert_eq!(
            unavailable,
            [(
                &"hung".to_owned(),
                &"`sh` gave no answer in 1.5 s".to_owned()
            )]
        );
    }

    /// A large log is read as a bounded tail well within the server's wait,
    /// both by a command that seeks to the end and by one that streams it all.
    #[tokio::test]
    async fn a_large_log_file_is_read_as_a_bounded_tail_within_the_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("big.log");
        {
            use std::io::Write;
            let mut file = io::BufWriter::new(fs::File::create(&log).unwrap());
            for n in 0..400_000 {
                writeln!(file, "line {n:07} of a large host log, padded to be long").unwrap();
            }
        }
        assert!(fs::metadata(&log).unwrap().len() > 20_000_000);
        let config = config(&format!(
            "[sources]\ntail=['tail','-n','{{lines}}',{log:?}]\n\
             all=['sh','-c','cat \"$0\" # {{lines}}',{log:?}]"
        ));
        let spool = Spool::new(dir.path().join("spool"));
        let host = serve(spool.clone(), config, Vec::new());
        let calls = async {
            let mut answers = Vec::new();
            for source in ["tail", "all"] {
                let started = std::time::Instant::now();
                let answer = read(&spool.dir, Some(source.into()), None).await.unwrap();
                answers.push((answer, started.elapsed()));
            }
            answers
        };
        let answers = tokio::select! {
            answers = calls => answers,
            () = host => unreachable!(),
        };
        let (tail, all) = (&answers[0].0, &answers[1].0);
        for (answer, took) in &answers {
            assert!(answer.available, "{answer:?}");
            assert!(*took < READ_LIMIT, "took {took:?}");
            assert!(answer.text.len() <= DEFAULT_BYTES);
            assert!(
                answer
                    .text
                    .ends_with("line 0399999 of a large host log, padded to be long")
            );
        }
        assert_eq!(tail.text.lines().count(), DEFAULT_LINES as usize);
        assert!(all.truncated && all.text.lines().count() < 400_000);
    }

    /// A host that does not take the request, or takes it and does not
    /// answer, fails with a timeout that names the stage and the source.
    #[tokio::test]
    async fn no_answer_is_a_timeout_naming_the_stage_and_the_source() {
        let dir = tempfile::tempdir().unwrap();
        let limit = Duration::from_millis(300);
        let error = read_within(dir.path(), Some("worker-main".into()), None, limit)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(
            error.to_string(),
            "host control did not take the request for source \"worker-main\" in 0.3 s; \
             it may be stopped or an older build"
        );
        // Nothing is left behind for a host that starts later.
        assert!(files(&dir.path().join("requests")).unwrap().is_empty());
        let taker = async {
            loop {
                for path in files(&dir.path().join("requests")).unwrap() {
                    fs::remove_file(path).unwrap();
                }
                sleep(Duration::from_millis(20)).await;
            }
        };
        let error = tokio::select! {
            error = read_within(dir.path(), None, None, limit) => error.unwrap_err(),
            () = taker => unreachable!(),
        };
        assert_eq!(
            error.to_string(),
            "host control took the request for the list of sources but did not answer in 0.3 s"
        );
    }

    #[test]
    fn a_key_whose_start_was_cut_off_is_dropped_and_an_unbounded_source_refused() {
        let end = ["-----END ", "PRIVATE KEY-----"].concat();
        let begin = ["-----BEGIN ", "PRIVATE KEY-----"].concat();
        assert_eq!(
            without_cut_key(&format!("bWF0ZXJpYWw\n{end}\nnext")),
            "next"
        );
        let whole = format!("a\n{begin}\nbWF0ZXJpYWw\n{end}\nnext");
        assert_eq!(without_cut_key(&whole), whole);
        let unbounded: Config = toml::from_str("[sources]\nx=['cat','/x']").unwrap();
        assert!(unbounded.validate().is_err());
    }
}
