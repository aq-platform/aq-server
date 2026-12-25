//! `server.logs`: a bounded, redacted tail of one log the host file names.
//!
//! A separate request type in the existing spool (`requests/<id>.logs`,
//! `receipts/<id>.logs`), served beside the operations, so a log can be read
//! while a deploy runs. Only a source's name and a line count cross the spool:
//! which command reads a source is the host file's.
use crate::{
    host::{drain, ended},
    output::{Tail, redact, take_tail},
    spool::{Spool, read_bounded, write_new},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs, io,
    path::Path,
    process::Stdio,
    sync::Mutex,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{process::Command, time::sleep};
use uuid::Uuid;

const DEFAULT_LINES: u32 = 300;
const DEFAULT_BYTES: usize = 32 * 1024;
const EXTENSION: &str = "logs";
/// The longest one source's command may run.
const READ_LIMIT: Duration = Duration::from_secs(15);
/// How long the server waits for the host; longer than one read.
const ANSWER_LIMIT: Duration = Duration::from_secs(30);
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
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// The server's side: asks the host and waits for its answer. Without a
/// `source` the answer only lists the sources.
pub async fn read(
    spool_dir: &Path,
    source: Option<String>,
    lines: Option<u32>,
) -> io::Result<Answer> {
    let file = format!("{}.{EXTENSION}", Uuid::new_v4());
    let (request, answer) = (
        spool_dir.join("requests").join(&file),
        spool_dir.join("receipts").join(&file),
    );
    let ask = Ask {
        source,
        lines,
        expires: now() + ANSWER_LIMIT.as_secs(),
    };
    fs::create_dir_all(spool_dir.join("requests"))?;
    write_new(&request, &ask)?;
    let waited = tokio::time::timeout(ANSWER_LIMIT, async {
        loop {
            // Not `read_bounded`: the host file sets this bound.
            match fs::read(&answer) {
                Ok(bytes) => return Ok(serde_json::from_slice(&bytes)?),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            sleep(Duration::from_millis(200)).await;
        }
    })
    .await;
    // The host removes both files too; it may own them.
    let _ = fs::remove_file(&request);
    let _ = fs::remove_file(&answer);
    waited.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "host control did not answer"))?
}

/// The host's side, for as long as the daemon runs.
pub async fn serve(spool: Spool, config: Config, secrets: Vec<String>) {
    loop {
        if let Err(error) = answer_waiting(&spool, &config, &secrets).await {
            tracing::error!(%error, "cannot answer a log request");
        }
        sleep(Duration::from_secs(1)).await;
    }
}

/// Answers the log requests now waiting.
pub async fn answer_waiting(spool: &Spool, config: &Config, secrets: &[String]) -> io::Result<()> {
    let receipts = spool.dir.join("receipts");
    for path in files(&receipts)? {
        let age = fs::metadata(&path).and_then(|m| m.modified());
        if age.is_ok_and(|at| at.elapsed().is_ok_and(|age| age > KEEP_ANSWER)) {
            let _ = fs::remove_file(path);
        }
    }
    for path in files(&spool.dir.join("requests"))? {
        let ask = read_bounded(&path).and_then(|b| Ok(serde_json::from_slice::<Ask>(&b)?));
        if let (Ok(ask), Some(name)) = (ask, path.file_name())
            && now() < ask.expires
        {
            let answer = answer(ask, config, secrets).await;
            fs::create_dir_all(&receipts)?;
            write_new(&receipts.join(name), &answer)?;
        }
        // The server may have given up and removed it.
        let _ = fs::remove_file(path);
    }
    Ok(())
}

fn files(dir: &Path) -> io::Result<Vec<std::path::PathBuf>> {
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

async fn answer(ask: Ask, config: &Config, secrets: &[String]) -> Answer {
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
    let failed = run(&argv, &tail).await.err();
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
async fn run(argv: &[String], tail: &Mutex<Tail>) -> Result<(), String> {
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
    let finished = tokio::time::timeout(READ_LIMIT, async {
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
                READ_LIMIT.as_secs()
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
        answer(ask, config, &["host-only-value".into()]).await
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
