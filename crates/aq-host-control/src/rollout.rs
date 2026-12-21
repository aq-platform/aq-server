//! Why a supervisor rollout failed, kept with the deploy operation.
//!
//! The host's `activate` command rolls the supervisor fleet after the server
//! comes up, and that rollout runs `prove_delivery` probes against a canary
//! (for example `cursor_advanced` or `fresh_command`). Its own failure line
//! (`Supervisor rollout exited 1`) does not say which probe failed, so a
//! credit-exhausted canary reads like a code regression. When a host command
//! fails, the host reads the rollout log the host file names
//! (`supervisor_rollout_log`, only when written during the command) and the
//! command's own output, and keeps:
//!
//! - the failing probe and, when known, the scope and canary it ran against;
//! - the last [`LOG_TAIL_MAX_LINES`] lines (at most [`LOG_TAIL_MAX_BYTES`]) of
//!   the rollout log, with credentials redacted.
//!
//! The probe comes from the structured contract first: a line
//! `aq-rollout-failure: {"probe":"fresh_command","scope":"…","canary":"…"}`
//! that the rollout script prints last (to the log or its output). Without
//! one, a log line naming `prove_delivery` with a failure word is read
//! conservatively. Every value is checked; one that is not a plain name, or
//! that looks like a credential, is dropped.
use crate::output::{redact, strip_controls, take_tail};
use serde::{Deserialize, Serialize};

/// The line prefix of the structured contract.
pub const MARKER: &str = "aq-rollout-failure:";
/// The most bytes of the kept log tail.
pub const LOG_TAIL_MAX_BYTES: usize = 4096;
/// The most lines of the kept log tail.
pub const LOG_TAIL_MAX_LINES: usize = 50;
const PROBE_MAX: usize = 64;
const TARGET_MAX: usize = 128;

/// The failing probe and the redacted log tail. `probe` is absent when the
/// failure could not be identified; the tail is kept either way.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolloutFailure {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canary: Option<String>,
    #[serde(default)]
    pub log_tail: String,
}

impl RolloutFailure {
    /// Within the bounds the host keeps, with plain names only.
    pub fn well_formed(&self) -> bool {
        self.log_tail.len() <= LOG_TAIL_MAX_BYTES
            && self.log_tail.lines().count() <= LOG_TAIL_MAX_LINES
            && self.probe.as_deref().is_none_or(|p| name(p, PROBE_MAX))
            && self.scope.as_deref().is_none_or(|s| name(s, TARGET_MAX))
            && self.canary.as_deref().is_none_or(|c| name(c, TARGET_MAX))
    }

    /// The cause as one line, naming the probe; `None` when none is known.
    pub fn cause(&self) -> Option<String> {
        let probe = self.probe.as_deref()?;
        let mut on = Vec::new();
        if let Some(scope) = &self.scope {
            on.push(format!("scope {scope}"));
        }
        if let Some(canary) = &self.canary {
            on.push(format!("canary {canary}"));
        }
        let on = match on.is_empty() {
            true => String::new(),
            false => format!(" ({})", on.join(", ")),
        };
        Some(format!(
            "supervisor rollout failed: prove_delivery probe {probe}{on} failed"
        ))
    }

    /// The same, with the tail redacted again and names checked, for a value
    /// read from a receipt.
    pub fn sanitized(&self) -> Self {
        let keep = |v: &Option<String>, max| v.clone().filter(|v| name(v, max) && plain(v, &[]));
        Self {
            probe: keep(&self.probe, PROBE_MAX),
            scope: keep(&self.scope, TARGET_MAX),
            canary: keep(&self.canary, TARGET_MAX),
            log_tail: bound_tail(&redact(&self.log_tail, &[])),
        }
    }
}

/// A plain name: ASCII letters, digits and `_ . - : / @`, at most `max` bytes.
fn name(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-:/@".contains(&b))
}
/// Nothing in it would be redacted.
fn plain(value: &str, secrets: &[String]) -> bool {
    redact(value, secrets) == value
}

/// What the probe identification found.
#[derive(Debug, Default, PartialEq, Eq)]
struct Found {
    probe: Option<String>,
    scope: Option<String>,
    canary: Option<String>,
}

/// The failing probe in `sources` (newest text last in each): the last
/// structured line in any source, else the last failing `prove_delivery` line.
fn identify(sources: &[&str], secrets: &[String]) -> Found {
    let clean = |v: Option<String>, max| v.filter(|v| name(v, max) && plain(v, secrets));
    let accept = |found: Found| Found {
        probe: clean(found.probe, PROBE_MAX),
        scope: clean(found.scope, TARGET_MAX),
        canary: clean(found.canary, TARGET_MAX),
    };
    for source in sources {
        if let Some(found) = source.lines().rev().find_map(structured).map(accept)
            && found.probe.is_some()
        {
            return found;
        }
    }
    for source in sources {
        if let Some(found) = source.lines().rev().find_map(heuristic).map(accept)
            && found.probe.is_some()
        {
            return found;
        }
    }
    Found::default()
}

/// `aq-rollout-failure: {json}`; only string members are read.
fn structured(line: &str) -> Option<Found> {
    let (_, json) = line.split_once(MARKER)?;
    let value: serde_json::Value = serde_json::from_str(json.trim()).ok()?;
    let text = |key: &str| value.get(key)?.as_str().map(str::to_string);
    Some(Found {
        probe: text("probe"),
        scope: text("scope"),
        canary: text("canary"),
    })
}

/// A line naming `prove_delivery` and a failure, such as
/// `prove_delivery fresh_command: FAIL canary=codex-canary` or
/// `prove_delivery probe=cursor_advanced failed (scope=fleet)`.
fn heuristic(line: &str) -> Option<Found> {
    let lower = line.to_ascii_lowercase();
    if !lower.contains("prove_delivery") {
        return None;
    }
    const FAILED: [&str; 6] = ["fail", "error", "✗", "not ok", "timed out", "timeout"];
    if !FAILED.iter().any(|word| lower.contains(word)) {
        return None;
    }
    const FILLER: [&str; 14] = [
        "probe", "check", "step", "failed", "fail", "failure", "error", "errored", "the", "at",
        "in", "on", "with", "-",
    ];
    let tokens: Vec<&str> = line
        .split(|c: char| c.is_whitespace() || ",;()[]{}\"'`".contains(c))
        .map(|t| t.trim_end_matches([':', '.', '!']))
        .filter(|t| !t.is_empty())
        .collect();
    let assigned = |key: &str| {
        tokens.iter().find_map(|t| {
            let (k, v) = t.split_once('=')?;
            (k.eq_ignore_ascii_case(key) && !v.is_empty()).then(|| v.to_string())
        })
    };
    let identifier = |t: &str| {
        t.starts_with(|c: char| c.is_ascii_lowercase())
            && t.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
            && !FILLER.contains(&t)
    };
    let mut probe = assigned("probe");
    if probe.is_none()
        && let Some(at) = tokens.iter().position(|t| t.contains("prove_delivery"))
    {
        let token = tokens[at];
        let suffix = token
            .split_once("prove_delivery")
            .map(|(_, rest)| rest.trim_start_matches(['.', '/', ':']))
            .filter(|rest| identifier(rest));
        probe = suffix.map(str::to_string).or_else(|| {
            tokens[at + 1..]
                .iter()
                .filter(|t| !FILLER.contains(&t.to_ascii_lowercase().as_str()))
                .take(1)
                .find(|t| identifier(t))
                .map(|t| t.to_string())
        });
    }
    Some(Found {
        probe,
        scope: assigned("scope"),
        canary: assigned("canary"),
    })
}

/// `text`, redacted already, cut to the last [`LOG_TAIL_MAX_LINES`] lines and
/// [`LOG_TAIL_MAX_BYTES`] bytes.
fn bound_tail(text: &str) -> String {
    let text = text.trim_end();
    let start = text
        .rmatch_indices('\n')
        .nth(LOG_TAIL_MAX_LINES - 1)
        .map_or(0, |(i, _)| i + 1);
    take_tail(&text[start..], LOG_TAIL_MAX_BYTES).to_string()
}

/// The rollout failure of a failed host command, from the rollout log text
/// (`None` when no fresh log was found) and the command's stderr and stdout.
/// `None` when there is no fresh log and no probe can be identified.
pub fn from_failure(
    log: Option<&str>,
    stderr: &str,
    stdout: &str,
    secrets: &[String],
) -> Option<RolloutFailure> {
    let log = log.map(strip_controls);
    let sources: Vec<&str> = log
        .iter()
        .map(String::as_str)
        .chain([stderr, stdout])
        .collect();
    let found = identify(&sources, secrets);
    let tail_of = match (&log, &found.probe) {
        (Some(log), _) => log.as_str(),
        (None, None) => return None,
        // No log file: the stream that named the probe.
        (None, Some(_)) if identify(&[stderr], secrets).probe.is_some() => stderr,
        (None, Some(_)) => stdout,
    };
    Some(RolloutFailure {
        probe: found.probe,
        scope: found.scope,
        canary: found.canary,
        log_tail: bound_tail(&redact(tail_of, secrets)),
    })
}

/// The last bytes of the file at `path` if it was written at or after
/// `since`, the first, possibly cut, line dropped. `None` when it is missing,
/// unreadable or older.
pub fn read_fresh_log(path: &std::path::Path, since: std::time::SystemTime) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    const READ_MAX: u64 = 64 * 1024;
    let mut file = std::fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    // Coarse file-system clocks: a second of slack.
    let since = since.checked_sub(std::time::Duration::from_secs(1))?;
    if meta.modified().ok()? < since {
        return None;
    }
    let cut = meta.len() > READ_MAX;
    if cut {
        file.seek(SeekFrom::End(-(READ_MAX as i64))).ok()?;
    }
    let mut bytes = Vec::new();
    file.take(READ_MAX).read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    Some(match cut {
        true => text
            .split_once('\n')
            .map_or("", |(_, rest)| rest)
            .to_string(),
        false => text,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_structured_line_names_the_probe_and_wins_over_the_heuristic() {
        let log = "roll: canary codex-canary\nprove_delivery cursor_advanced: FAIL\n\
                   aq-rollout-failure: {\"probe\":\"fresh_command\",\"scope\":\"fleet\",\"canary\":\"codex-canary\",\"extra\":1}\n";
        let found = from_failure(Some(log), "Supervisor rollout exited 1", "", &[]).unwrap();
        assert_eq!(found.probe.as_deref(), Some("fresh_command"));
        assert_eq!(found.scope.as_deref(), Some("fleet"));
        assert_eq!(found.canary.as_deref(), Some("codex-canary"));
        assert_eq!(
            found.cause().unwrap(),
            "supervisor rollout failed: prove_delivery probe fresh_command (scope fleet, canary codex-canary) failed"
        );
        assert!(found.well_formed());
    }

    #[test]
    fn a_failing_prove_delivery_line_is_read_and_passing_lines_are_not() {
        for (line, probe, canary) in [
            (
                "prove_delivery fresh_command: FAIL canary=codex-canary",
                "fresh_command",
                Some("codex-canary"),
            ),
            (
                "[roll] prove_delivery probe=cursor_advanced failed (scope=global)",
                "cursor_advanced",
                None,
            ),
            (
                "ERROR prove_delivery.fresh_command timed out",
                "fresh_command",
                None,
            ),
            (
                "prove_delivery: probe fresh_command failed: insufficient credits",
                "fresh_command",
                None,
            ),
        ] {
            let log =
                format!("prove_delivery cursor_advanced ok\n{line}\nSupervisor rollout exited 1\n");
            let found = from_failure(Some(&log), "", "", &[]).unwrap();
            assert_eq!(found.probe.as_deref(), Some(probe), "{line}");
            assert_eq!(found.canary.as_deref(), canary, "{line}");
        }
        let passing = "prove_delivery cursor_advanced ok\nprove_delivery fresh_command passed\n";
        assert_eq!(
            from_failure(Some(passing), "", "", &[]).unwrap().probe,
            None
        );
    }

    #[test]
    fn bad_or_secret_looking_names_are_dropped() {
        let key = format!("sk-{}", "a".repeat(30));
        for line in [
            format!("aq-rollout-failure: {{\"probe\":\"{key}\"}}"),
            "aq-rollout-failure: {\"probe\":\"rm -rf /\"}".to_string(),
            "aq-rollout-failure: not json".to_string(),
            format!("aq-rollout-failure: {{\"probe\":\"{}\"}}", "p".repeat(65)),
        ] {
            let found = from_failure(Some(&line), "", "", &[]).unwrap();
            assert_eq!(found.probe, None, "{line}");
        }
    }

    #[test]
    fn an_unidentified_failure_keeps_the_tail_and_no_log_and_no_probe_is_nothing() {
        let found =
            from_failure(Some("pulling\nSupervisor rollout exited 1\n"), "", "", &[]).unwrap();
        assert_eq!(found.probe, None);
        assert_eq!(found.cause(), None);
        assert_eq!(found.log_tail, "pulling\nSupervisor rollout exited 1");
        assert_eq!(
            from_failure(None, "Supervisor rollout exited 1", "", &[]),
            None
        );
        let from_stderr =
            from_failure(None, "prove_delivery fresh_command FAIL", "ok", &[]).unwrap();
        assert_eq!(from_stderr.probe.as_deref(), Some("fresh_command"));
        assert_eq!(from_stderr.log_tail, "prove_delivery fresh_command FAIL");
    }

    #[test]
    fn the_tail_is_bounded_by_lines_and_bytes_and_redacted() {
        let secret = format!("v{}", "9".repeat(20));
        let mut log: String = (0..500).map(|i| format!("line {i:04}\n")).collect();
        log.push_str(&format!("token={secret} PASSWORD=hunter2hunter2\n"));
        log.push_str(&format!("Authorization: Bearer {}\n", "b".repeat(40)));
        let found = from_failure(Some(&log), "", "", std::slice::from_ref(&secret)).unwrap();
        assert_eq!(found.log_tail.lines().count(), LOG_TAIL_MAX_LINES);
        assert!(found.log_tail.len() <= LOG_TAIL_MAX_BYTES);
        assert!(!found.log_tail.contains(&secret) && !found.log_tail.contains("hunter2"));
        assert!(
            !found.log_tail.contains(&"b".repeat(40)),
            "{}",
            found.log_tail
        );
        assert!(
            found.log_tail.starts_with("line 0452\n"),
            "{}",
            found.log_tail
        );

        let long: String = (0..40)
            .map(|i| format!("{i:02} {}\n", "x".repeat(300)))
            .collect();
        let found = from_failure(Some(&long), "", "", &[]).unwrap();
        assert!(
            found.log_tail.len() <= LOG_TAIL_MAX_BYTES,
            "{}",
            found.log_tail.len()
        );
        assert!(found.log_tail.ends_with(&"x".repeat(300)));
        assert!(found.well_formed());

        let tampered = RolloutFailure {
            probe: Some("fresh_command".into()),
            log_tail: format!("{log}{long}"),
            ..RolloutFailure::default()
        };
        assert!(!tampered.well_formed());
        let clean = tampered.sanitized();
        assert!(clean.well_formed() && !clean.log_tail.contains("hunter2"));
    }

    #[test]
    fn only_a_log_written_during_the_command_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("roll-supervisors.log");
        assert_eq!(read_fresh_log(&path, std::time::SystemTime::now()), None);
        std::fs::write(&path, "x\n".repeat(40_000)).unwrap();
        let earlier = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        let text = read_fresh_log(&path, earlier).unwrap();
        assert!(text.len() < 64 * 1024 && text.starts_with("x\n"));
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
        assert_eq!(read_fresh_log(&path, later), None, "an older log is stale");
    }
}
