//! What failed, read from a failed job's log line by line as it streams in,
//! so that the next attempt sees the failure and not only the end of the job.
//!
//! A GitHub Actions job log is read in steps: each starts at a `##[group]Run`
//! line, and the job's own cleanup at `Post job cleanup.`. The first step with
//! an `##[error]` line is the failed step and only it is excerpted; a log with
//! no failed step is excerpted whole.
//!
//! When the step has Rust output, its excerpt is cargo-nextest's `FAIL [...]`
//! and `Summary [...]` lines, each `thread '...' panicked at <file>:<line>`
//! line with the lines of its message (assertion, left, right), rustc's
//! `error[...]` and `error:` lines with their `-->` location, and GitHub's
//! `##[error]` lines. Otherwise (vitest, Playwright, pytest, shell scripts,
//! Docker) it is the step's `##[group]Run` line, the lines that look like
//! errors with a few lines around each, and the step's last lines, in step
//! order, with `...` where lines were left out. Lines lose GitHub's timestamp
//! prefix and their control sequences, and a private key block is replaced
//! whole; the caller still redacts the result ([`super::log_tail::log_tail`]).
use super::log_tail::{fit, strip_controls};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Lines of a panic's message kept after its `panicked at` line.
const PANIC_LINES: usize = 5;
/// Lines after a compiler error searched for its `-->` location.
const LOCATION_LINES: usize = 3;
/// Lines kept before and after a line that looks like an error.
const CONTEXT_BEFORE: usize = 2;
const CONTEXT_AFTER: usize = 3;
/// Lower-case parts of a line that looks like an error, from any tool.
const MARKERS: [&str; 11] = [
    "error",
    "fail",
    "panic",
    "assert",
    "traceback",
    "exception",
    "exit code",
    "exit status",
    "fatal",
    "unauthorized",
    "not found",
];
/// Marks lines left out between two kept lines.
const GAP: &str = "...";

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Line,
    Panic,
    Error,
}

/// The excerpt of one log, at most `max` bytes.
pub(super) struct Excerpt {
    max: usize,
    in_key: bool,
    whole: Step,
    step: Step,
    failed: Option<Step>,
}

impl Excerpt {
    pub(super) fn new(max: usize) -> Self {
        Self {
            max,
            in_key: false,
            whole: Step::new(max),
            step: Step::new(max),
            failed: None,
        }
    }

    /// One line of the log, with or without its line end.
    pub(super) fn line(&mut self, raw: &str) {
        if self.failed.is_some() {
            // Later steps and the job's cleanup.
            return;
        }
        let Some(line) = self.unkeyed(raw) else {
            return;
        };
        let text = line.trim();
        if text.starts_with("##[group]Run ") || text == "Post job cleanup." {
            let ended = std::mem::replace(&mut self.step, Step::new(self.max));
            if ended.failed {
                self.failed = Some(ended);
                return;
            }
        }
        self.step.line(&line);
        self.whole.line(&line);
    }

    /// The failed step's excerpt, or the whole log's.
    pub(super) fn finish(self) -> String {
        let step = match (self.failed, self.step.failed) {
            (Some(failed), _) => failed,
            (None, true) => self.step,
            (None, false) => self.whole,
        };
        step.finish()
    }

    /// `raw` cleaned and cut to the bound, or `None` inside a private key
    /// block, which becomes one `[redacted private key]` line: lines left out
    /// around it could otherwise split it past the redaction.
    fn unkeyed(&mut self, raw: &str) -> Option<String> {
        let mut line = clean(raw);
        if self.in_key {
            self.in_key = !line.contains("-----END");
            return None;
        }
        if line.contains("-----BEGIN") && line.contains("PRIVATE KEY") {
            self.in_key = !line.contains("-----END");
            return Some("[redacted private key]".to_owned());
        }
        cut(&mut line, self.max);
        Some(line)
    }
}

/// One step of the log (or the whole log), read both ways.
struct Step {
    failed: bool,
    rust: Rust,
    general: General,
}

impl Step {
    fn new(max: usize) -> Self {
        Self {
            failed: false,
            rust: Rust::new(max),
            general: General::new(max),
        }
    }

    fn line(&mut self, line: &str) {
        self.failed |= line.trim().starts_with("##[error]");
        self.rust.line(line);
        self.general.line(line);
    }

    fn finish(self) -> String {
        if self.rust.found {
            self.rust.finish()
        } else {
            self.general.finish()
        }
    }
}

/// Rust test and compiler output: whole entries, first come first kept, each
/// once.
struct Rust {
    max: usize,
    kept: String,
    seen: BTreeSet<String>,
    entry: String,
    kind: Kind,
    /// Lines the open entry may still take.
    after: usize,
    /// A test failure, panic or compiler error was kept.
    found: bool,
}

impl Rust {
    fn new(max: usize) -> Self {
        Self {
            max,
            kept: String::new(),
            seen: BTreeSet::new(),
            entry: String::new(),
            kind: Kind::Line,
            after: 0,
            found: false,
        }
    }

    fn line(&mut self, line: &str) {
        let text = line.trim();
        if let Some(kind) = kind(text) {
            self.close();
            self.entry = text.to_owned();
            self.kind = kind;
            self.after = match kind {
                Kind::Line => 0,
                Kind::Panic => PANIC_LINES,
                Kind::Error => LOCATION_LINES,
            };
        } else if self.after > 0 {
            let location = text.starts_with("-->");
            let ends = text.is_empty()
                || text.starts_with("note: ")
                || text.starts_with("stack backtrace:");
            if ends {
                self.after = 0;
            } else if self.kind == Kind::Panic || location {
                self.entry.push('\n');
                self.entry.push_str(line.trim_end());
                self.after = if location { 0 } else { self.after - 1 };
            } else {
                self.after -= 1;
            }
        }
        if self.after == 0 {
            self.close();
        }
    }

    fn finish(mut self) -> String {
        self.close();
        self.kept
    }

    fn close(&mut self) {
        let entry = std::mem::take(&mut self.entry);
        let fits = self.kept.len() + entry.len() < self.max;
        if !entry.is_empty() && fits && !self.seen.contains(&entry) {
            if !self.kept.is_empty() {
                self.kept.push('\n');
            }
            self.kept.push_str(&entry);
            // A bare `error:` line (git, just) is not Rust output; a
            // compiler error has a code or a location.
            self.found |= match self.kind {
                Kind::Panic => true,
                Kind::Line => !entry.starts_with("##[error]"),
                Kind::Error => entry.starts_with("error[") || entry.contains('\n'),
            };
            self.seen.insert(entry);
        }
    }
}

/// Any tool's output: the step's `##[group]Run` line, the lines that look
/// like errors with their context (the latest when they do not all fit), and
/// the last lines.
struct General {
    max: usize,
    count: usize,
    title: Option<String>,
    /// The last lines not kept, for the context before the next error.
    before: VecDeque<(usize, String)>,
    /// Lines of context still to keep after an error.
    after: usize,
    marked: Lines,
    tail: Lines,
}

impl General {
    fn new(max: usize) -> Self {
        Self {
            max,
            count: 0,
            title: None,
            before: VecDeque::new(),
            after: 0,
            marked: Lines::default(),
            tail: Lines::default(),
        }
    }

    fn line(&mut self, line: &str) {
        let at = self.count;
        self.count += 1;
        let line = line.trim_end().to_owned();
        if at == 0 && line.trim_start().starts_with("##[group]Run ") {
            self.title = Some(line);
            return;
        }
        let lower = line.to_ascii_lowercase();
        if MARKERS.iter().any(|marker| lower.contains(marker)) {
            for (before, text) in self.before.drain(..) {
                self.marked.push(before, text, self.max);
            }
            self.marked.push(at, line.clone(), self.max);
            self.after = CONTEXT_AFTER;
        } else if self.after > 0 {
            self.after -= 1;
            self.marked.push(at, line.clone(), self.max);
        } else {
            self.before.push_back((at, line.clone()));
            if self.before.len() > CONTEXT_BEFORE {
                self.before.pop_front();
            }
        }
        self.tail.push(at, line, self.max);
    }

    fn finish(mut self) -> String {
        let title = self.title.take();
        let room = self.max - title.as_ref().map_or(0, |t| t.len() + 1).min(self.max);
        // With errors to show, the last lines get a quarter of the room.
        let tail = match self.marked.lines.is_empty() {
            true => room,
            false => room / 4,
        };
        self.tail.keep(tail);
        self.marked.keep(room.saturating_sub(self.tail.bytes));
        let lines: BTreeMap<usize, String> = (title.map(|t| (0, t)).into_iter())
            .chain(self.marked.lines)
            .chain(self.tail.lines)
            .collect();
        let mut out = String::new();
        let mut next = None;
        for (at, line) in lines {
            if next.is_some_and(|next| next != at) {
                out.push_str(GAP);
                out.push('\n');
            }
            out.push_str(&line);
            out.push('\n');
            next = Some(at + 1);
        }
        fit(&out, self.max).to_owned()
    }
}

/// Numbered lines, the oldest dropped first; each counts the gap that may
/// come before it.
#[derive(Default)]
struct Lines {
    lines: VecDeque<(usize, String)>,
    bytes: usize,
}

impl Lines {
    fn push(&mut self, at: usize, line: String, max: usize) {
        self.bytes += cost(&line);
        self.lines.push_back((at, line));
        self.keep(max);
    }

    fn keep(&mut self, max: usize) {
        while self.bytes > max {
            let Some((_, old)) = self.lines.pop_front() else {
                break;
            };
            self.bytes -= cost(&old);
        }
    }
}

fn cost(line: &str) -> usize {
    line.len() + 1 + GAP.len() + 1
}

fn kind(text: &str) -> Option<Kind> {
    const NEXTEST: [&str; 6] = [
        "FAIL [",
        "TIMEOUT [",
        "SIGSEGV [",
        "SIGABRT [",
        "ABORT [",
        "Summary [",
    ];
    if text.starts_with("thread '") && text.contains(" panicked at ") {
        Some(Kind::Panic)
    } else if text.starts_with("error[E") || text.starts_with("error:") {
        Some(Kind::Error)
    } else if NEXTEST.iter().any(|p| text.starts_with(p))
        || (text.starts_with("TRY ") && text.contains(" FAIL ["))
        || text.starts_with("##[error]")
    {
        Some(Kind::Line)
    } else {
        None
    }
}

/// `raw` without its line end, control sequences and GitHub's
/// `2026-11-27T09:32:01.9700000Z ` timestamp prefix.
fn clean(raw: &str) -> String {
    let line = strip_controls(raw);
    let line = line.trim_end_matches('\n');
    let stamped = line.split_once(' ').filter(|(stamp, _)| {
        let b = stamp.as_bytes();
        b.len() >= 20
            && b[..4].iter().all(u8::is_ascii_digit)
            && b[4] == b'-'
            && b[10] == b'T'
            && stamp.ends_with('Z')
    });
    stamped.map_or(line, |(_, rest)| rest).to_owned()
}

/// `line` cut to at most `max` bytes, on a character boundary.
fn cut(line: &mut String, max: usize) {
    if line.len() > max {
        let mut end = max;
        while !line.is_char_boundary(end) {
            end -= 1;
        }
        line.truncate(end);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn excerpt(log: &str, max: usize) -> String {
        let mut e = Excerpt::new(max);
        log.split_inclusive('\n').for_each(|l| e.line(l));
        e.finish()
    }

    /// Each line as GitHub serves a job log: a timestamp, then the step's
    /// output with its colours and CRLF line ends.
    fn github(lines: &[&str]) -> String {
        lines
            .iter()
            .map(|l| format!("2026-11-27T09:32:01.9700000Z {l}\r\n"))
            .collect()
    }

    #[test]
    fn a_nextest_log_keeps_the_failed_tests_and_their_panics_once() {
        let log = github(&[
            "##[group]Run cargo nextest run --profile ci",
            "\u{1b}[32m        PASS\u{1b}[0m [   0.120s] aq-server::it_playbook playbook_host9::delivery::ok",
            "\u{1b}[31m        FAIL\u{1b}[0m [   1.034s] aq-server::it_playbook playbook_host9::delivery::checks_failed_posts",
            "\u{1b}[31m──── \u{1b}[0mSTDERR:             aq-server::it_playbook playbook_host9::delivery::checks_failed_posts",
            "",
            "thread 'playbook_host9::delivery::checks_failed_posts' panicked at crates/aq-server/tests/it_playbook/playbook_host9/delivery.rs:212:5:",
            "assertion `left == right` failed: the comment names the test",
            "  left: None",
            " right: Some(\"posted\")",
            "note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace",
            "",
            "        PASS [   0.020s] aq-server::it_playbook playbook_host9::delivery::other",
            // The final output repeats the failure.
            "        FAIL [   1.034s] aq-server::it_playbook playbook_host9::delivery::checks_failed_posts",
            "thread 'playbook_host9::delivery::checks_failed_posts' panicked at crates/aq-server/tests/it_playbook/playbook_host9/delivery.rs:212:5:",
            "assertion `left == right` failed: the comment names the test",
            "  left: None",
            " right: Some(\"posted\")",
            "note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace",
            "------------",
            "     Summary [  42.000s] 2 tests run: 1 passed, 1 failed, 0 skipped",
            "        FAIL [   1.034s] aq-server::it_playbook playbook_host9::delivery::checks_failed_posts",
            "error: test run failed",
            "##[error]Process completed with exit code 100.",
            "Post job cleanup.",
        ]);
        assert_eq!(
            excerpt(&log, 4096),
            "FAIL [   1.034s] aq-server::it_playbook playbook_host9::delivery::checks_failed_posts\n\
             thread 'playbook_host9::delivery::checks_failed_posts' panicked at crates/aq-server/tests/it_playbook/playbook_host9/delivery.rs:212:5:\n\
             assertion `left == right` failed: the comment names the test\n  \
             left: None\n \
             right: Some(\"posted\")\n\
             Summary [  42.000s] 2 tests run: 1 passed, 1 failed, 0 skipped\n\
             error: test run failed\n\
             ##[error]Process completed with exit code 100."
        );
    }

    #[test]
    fn a_panic_with_a_thread_id_keeps_the_cause_before_the_generic_error() {
        let log = github(&[
            "FAIL [   2.626s] aq-server::it_native returned_grant",
            "\u{1b}[31;1mthread 'returned_grant' (9643) panicked at source_inventories.rs:642:5:\u{1b}[0m",
            "Downloading design/brand logo.bin",
            "Smudge error: batch request: missing protocol",
            "Authorization: Bearer test-only-value",
            "",
            "error: external filter 'git-lfs filter-process' failed",
        ]);
        let raw = excerpt(&log.repeat(2), 4096);
        let text = super::super::log_tail::log_tail(raw.as_bytes(), 4096).unwrap();
        assert_eq!(text.matches("source_inventories.rs:642:5").count(), 1);
        assert!(text.contains("[redacted]") && !text.contains("test-only-value"));
        assert!(text.contains("batch request: missing protocol"), "{text}");
    }

    #[test]
    fn a_compile_error_keeps_its_location() {
        let log = github(&[
            "   Compiling aq-delivery v0.1.0 (/home/runner/work/aq-server/crates/aq-delivery)",
            "\u{1b}[0m\u{1b}[1m\u{1b}[38;5;9merror[E0425]\u{1b}[0m\u{1b}[0m\u{1b}[1m: cannot find value `room` in this scope\u{1b}[0m",
            "\u{1b}[0m   \u{1b}[0m\u{1b}[0m\u{1b}[1m\u{1b}[38;5;12m--> \u{1b}[0m\u{1b}[0mcrates/aq-delivery/src/github/pulls.rs:301:21\u{1b}[0m",
            "    |",
            "301 |     let x = room;",
            "    |             ^^^^ not found in this scope",
            "",
            "error: could not compile `aq-delivery` (lib) due to 1 previous error",
        ]);
        assert_eq!(
            excerpt(&log, 4096),
            "error[E0425]: cannot find value `room` in this scope\n   \
             --> crates/aq-delivery/src/github/pulls.rs:301:21\n\
             error: could not compile `aq-delivery` (lib) due to 1 previous error"
        );
    }

    #[test]
    fn a_log_with_nothing_recognized_keeps_its_tail_within_the_bound() {
        let lines: Vec<String> = (0..100).map(|i| format!("step output {i:03}")).collect();
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        let tail = excerpt(&github(&lines), 60);
        assert!(tail.len() <= 60, "{}", tail.len());
        assert!(tail.ends_with("step output 099"), "{tail}");
        assert!(tail.starts_with("step output "), "whole lines: {tail}");
    }

    #[test]
    fn the_excerpt_keeps_whole_entries_within_the_bound() {
        let lines: Vec<String> = (0..50)
            .map(|i| format!("        FAIL [   0.001s] crate::bin test_{i:02}"))
            .collect();
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        let kept = excerpt(&github(&lines), 100);
        assert!(kept.len() <= 100, "{}", kept.len());
        assert_eq!(
            kept,
            "FAIL [   0.001s] crate::bin test_00\nFAIL [   0.001s] crate::bin test_01"
        );
        // A line longer than the bound is cut, never kept whole.
        let long = format!("FAIL [ {} ]", "é".repeat(100));
        assert!(excerpt(&long, 51).len() <= 51);
    }

    /// A job log as GitHub serves it: runner setup, a checkout step and a
    /// lint step that passed, the step running `run` with `output`, then the
    /// job's cleanup.
    fn job(run: &str, output: &[&str]) -> String {
        let header = format!("##[group]Run {run}");
        let mut lines = vec![
            "Current runner version: '2.321.0'",
            "##[group]Operating System",
            "Ubuntu",
            "##[endgroup]",
            "##[group]Run actions/checkout@v4",
            "with:",
            "  repository: aq-platform/aq-dashboard",
            "##[endgroup]",
            "Syncing repository: aq-platform/aq-dashboard",
            "##[group]Run pnpm lint",
            "pnpm lint",
            "shell: /usr/bin/bash -e {0}",
            "##[endgroup]",
            "> eslint . --max-warnings 0",
            "lint passed: 0 errors, 0 warnings, no failing rules",
        ];
        lines.extend([
            header.as_str(),
            run,
            "shell: /usr/bin/bash -e {0}",
            "##[endgroup]",
        ]);
        lines.extend(output);
        lines.extend([
            "##[error]Process completed with exit code 1.",
            "Post job cleanup.",
            "[command]/usr/bin/git version",
            "git version 2.47.1",
            "##[error]cleanup error that is not the failure",
            "Cleaning up orphan processes",
        ]);
        github(&lines)
    }

    /// The excerpt names the step, keeps each of `wanted`, and leaves out the
    /// steps that passed and the job's cleanup.
    fn assert_step_excerpt(text: &str, run: &str, wanted: &[&str]) {
        assert!(text.starts_with(&format!("##[group]Run {run}\n")), "{text}");
        assert!(
            text.ends_with("##[error]Process completed with exit code 1."),
            "{text}"
        );
        for line in wanted {
            assert!(text.contains(line), "{line} missing: {text}");
        }
        for other in [
            "checkout",
            "lint passed",
            "git version",
            "orphan",
            "cleanup error",
        ] {
            assert!(!text.contains(other), "{other} kept: {text}");
        }
    }

    #[test]
    fn a_pnpm_vitest_failure_keeps_the_failed_test_and_its_assertion() {
        let passing: Vec<String> = (0..300)
            .map(|i| format!(" ✓ src/lib/module_{i:03}.test.ts (4 tests) 3ms"))
            .collect();
        let mut output = vec![
            "> aq-dashboard@0.1.8 test /home/runner/work/aq-dashboard/aq-dashboard",
            "> vitest run",
            "",
            " RUN  v2.1.8 /home/runner/work/aq-dashboard/aq-dashboard",
            "",
        ];
        output.extend(passing.iter().map(String::as_str));
        output.extend([
            " ❯ src/components/TaskList.test.tsx (4 tests | 1 failed) 120ms",
            "   × TaskList > shows the empty state 35ms",
            "     → expected 'Loading' to be 'No tasks' // Object.is equality",
            "",
            "⎯⎯⎯⎯⎯⎯⎯ Failed Tests 1 ⎯⎯⎯⎯⎯⎯⎯",
            "",
            " FAIL  src/components/TaskList.test.tsx > TaskList > shows the empty state",
            "AssertionError: expected 'Loading' to be 'No tasks' // Object.is equality",
            "",
            "- Expected",
            "+ Received",
            "",
            "- No tasks",
            "+ Loading",
            "",
            " ❯ src/components/TaskList.test.tsx:42:31",
            "     40|     render(<TaskList tasks={[]} />);",
            "     41|     const empty = screen.getByRole('status');",
            "     42|     expect(empty.textContent).toBe('No tasks');",
            "       |                               ^",
            "     43|   });",
            "",
            "⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯[1/1]⎯",
            "",
            " Test Files  1 failed | 75 passed (76)",
            "      Tests  1 failed | 303 passed (304)",
            "   Start at  09:31:58",
            "   Duration  12.52s",
            "",
            "/home/runner/work/aq-dashboard/aq-dashboard:",
            " ERR_PNPM_RECURSIVE_RUN_FIRST_FAIL  aq-dashboard@0.1.8 test: `vitest run`",
            "Exit status 1",
        ]);
        let text = excerpt(&job("pnpm test", &output), 2048);
        assert!(text.len() <= 2048, "{}", text.len());
        assert_step_excerpt(
            &text,
            "pnpm test",
            &[
                "× TaskList > shows the empty state",
                "FAIL  src/components/TaskList.test.tsx > TaskList > shows the empty state",
                "AssertionError: expected 'Loading' to be 'No tasks'",
                "Tests  1 failed | 303 passed (304)",
                "ERR_PNPM_RECURSIVE_RUN_FIRST_FAIL",
            ],
        );
        assert!(
            !text.contains("module_000"),
            "passing tests left out: {text}"
        );
        // Kept lines stay in step order, with the left-out lines marked.
        let order = [
            "× TaskList",
            " FAIL  src/",
            "AssertionError",
            "Test Files",
            "Exit status 1",
        ];
        let at: Vec<usize> = order.iter().map(|l| text.find(l).unwrap()).collect();
        assert!(at.is_sorted(), "{text}");
        assert!(text.contains("\n...\n"), "{text}");
    }

    #[test]
    fn a_playwright_failure_keeps_the_test_title_and_its_error() {
        let output = [
            "Running 24 tests using 2 workers",
            "",
            "  ✓   1 [chromium] › tests/home.spec.ts:5:3 › home › loads (1.2s)",
            "  ✘   2 [chromium] › tests/tasks.spec.ts:18:3 › tasks › opens a task (5.1s)",
            "",
            "  1) [chromium] › tests/tasks.spec.ts:18:3 › tasks › opens a task ──────────────",
            "",
            "    Error: Timed out 5000ms waiting for expect(locator).toBeVisible()",
            "",
            "    Locator: getByRole('heading', { name: 'Task detail' })",
            "    Expected: visible",
            "    Received: <element(s) not found>",
            "    Call log:",
            "      - expect.toBeVisible with timeout 5000ms",
            "      - waiting for getByRole('heading', { name: 'Task detail' })",
            "",
            "      20 |     await page.getByText('First task').click();",
            "    > 21 |     await expect(page.getByRole('heading', { name: 'Task detail' })).toBeVisible();",
            "         |                                                                      ^",
            "      22 |   });",
            "",
            "        at /home/runner/work/aq-dashboard/aq-dashboard/tests/tasks.spec.ts:21:70",
            "",
            "  1 failed",
            "    [chromium] › tests/tasks.spec.ts:18:3 › tasks › opens a task ───────────────",
            "  23 passed (41.3s)",
        ];
        let run = "pnpm exec playwright test";
        let text = excerpt(&job(run, &output), 4096);
        assert_step_excerpt(
            &text,
            run,
            &[
                "1) [chromium] › tests/tasks.spec.ts:18:3 › tasks › opens a task",
                "Error: Timed out 5000ms waiting for expect(locator).toBeVisible()",
                "Received: <element(s) not found>",
                "  1 failed",
            ],
        );
    }

    #[test]
    fn a_pytest_failure_keeps_the_assertion_and_the_summary() {
        let output = [
            "============================= test session starts ==============================",
            "platform linux -- Python 3.12.8, pytest-8.3.4, pluggy-1.5.0",
            "collected 4 items",
            "",
            "tests/test_parse.py .F..                                                 [100%]",
            "",
            "=================================== FAILURES ===================================",
            "__________________________________ test_parse __________________________________",
            "",
            "    def test_parse():",
            ">       assert parse(\"1\") == 2",
            "E       AssertionError: assert 1 == 2",
            "E        +  where 1 = parse('1')",
            "",
            "tests/test_parse.py:4: AssertionError",
            "=========================== short test summary info ============================",
            "FAILED tests/test_parse.py::test_parse - AssertionError: assert 1 == 2",
            "========================= 1 failed, 3 passed in 0.12s ==========================",
        ];
        let text = excerpt(&job("python -m pytest", &output), 4096);
        assert_step_excerpt(
            &text,
            "python -m pytest",
            &[
                ">       assert parse(\"1\") == 2",
                "E       AssertionError: assert 1 == 2",
                "FAILED tests/test_parse.py::test_parse - AssertionError: assert 1 == 2",
                "1 failed, 3 passed",
            ],
        );
    }

    #[test]
    fn a_python_traceback_keeps_its_frames_and_exception() {
        let output = [
            "Traceback (most recent call last):",
            "  File \"/home/runner/work/aq-server/scripts/migration_catalog.py\", line 88, in <module>",
            "    main()",
            "KeyError: 'version'",
        ];
        let run = "python3 scripts/migration_catalog.py";
        let text = excerpt(&job(run, &output), 4096);
        assert_step_excerpt(&text, run, &output);
    }

    #[test]
    fn a_shell_step_failing_under_set_e_keeps_its_last_lines() {
        let output = [
            "Building aq-dashboard into dist/",
            "vite v6.0.7 building for production...",
            "✓ 812 modules transformed.",
            "cp: cannot stat 'dist/index.html': No such file or directory",
        ];
        let run = "set -euo pipefail\n./scripts/package.sh";
        let text = excerpt(&job(run, &output), 4096);
        assert!(text.contains("cp: cannot stat 'dist/index.html'"), "{text}");
        assert!(text.contains("./scripts/package.sh"), "{text}");
        assert!(
            !text.contains("orphan") && !text.contains("lint passed"),
            "{text}"
        );
    }

    #[test]
    fn a_step_that_failed_with_only_an_exit_code_shows_the_step() {
        let text = excerpt(&job("./scripts/check-migrations.sh", &[]), 4096);
        assert_eq!(
            text,
            "##[group]Run ./scripts/check-migrations.sh\n\
             ./scripts/check-migrations.sh\n\
             shell: /usr/bin/bash -e {0}\n\
             ##[endgroup]\n\
             ##[error]Process completed with exit code 1."
        );
    }

    #[test]
    fn a_docker_pull_refused_keeps_the_daemon_error() {
        let output = [
            "ci: Pulling from aq-platform/aq-sandbox",
            "Error response from daemon: Head \"https://ghcr.io/v2/aq-platform/aq-sandbox/manifests/ci\": unauthorized",
        ];
        let run = "docker pull ghcr.io/aq-platform/aq-sandbox:ci";
        let text = excerpt(&job(run, &output), 4096);
        assert_step_excerpt(&text, run, &output);
    }

    #[test]
    fn a_rust_step_keeps_the_rust_excerpt_and_only_its_own_step() {
        let output = [
            "        FAIL [   0.010s] widgets::it unit::adds",
            "thread 'unit::adds' panicked at tests/unit.rs:12:5:",
            "assertion `left == right` failed",
            "error: test run failed",
        ];
        let text = excerpt(&job("cargo nextest run", &output), 4096);
        assert_eq!(
            text,
            "FAIL [   0.010s] widgets::it unit::adds\n\
             thread 'unit::adds' panicked at tests/unit.rs:12:5:\n\
             assertion `left == right` failed\n\
             error: test run failed\n\
             ##[error]Process completed with exit code 1."
        );
    }

    #[test]
    fn a_private_key_block_is_left_out_whole_even_across_a_gap() {
        let begin = format!("-----BEGIN RSA {} KEY-----", "PRIVATE");
        let body: Vec<String> = (0..40).map(|i| format!("MIIEvQIBADANBgkq{i:02}")).collect();
        let mut output = vec![begin.as_str()];
        output.extend(body.iter().map(String::as_str));
        output.extend(["-----END RSA PRIVATE KEY-----", "error: deploy key refused"]);
        let text = excerpt(&job("./deploy.sh", &output), 4096);
        assert!(!text.contains("MIIEvQIBADANBgkq"), "{text}");
        assert!(
            text.contains("[redacted private key]\nerror: deploy key refused"),
            "{text}"
        );
    }
}
