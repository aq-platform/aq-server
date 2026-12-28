//! What a failed host command leaves in the receipt and the host log: the
//! command, how it ended and the last lines it wrote to stderr and stdout,
//! with credentials redacted and the whole bounded to a receipt's detail. A
//! command that wrote nothing is reported as such, so a failure never reads
//! as a bare exit status.
use crate::protocol::{DETAIL_MAX_BYTES, bounded};

/// The last bytes kept of each stream while a command runs.
pub const KEEP_BYTES: usize = 8192;
const REDACTED: &str = "[redacted]";
/// Longest command line shown; the rest of the budget is for the output.
const COMMAND_MAX_BYTES: usize = 256;
/// Substrings of a variable or assignment name that mark its value as a credential.
const SECRET_NAMES: [&str; 11] = [
    "password",
    "passwd",
    "secret",
    "token",
    "api_key",
    "apikey",
    "api-key",
    "access_key",
    "private_key",
    "credential",
    "database_url",
];
/// Prefixes of provider keys; a word with one, 16 bytes or longer, is redacted.
const KEY_PREFIXES: [&str; 14] = [
    "sk-",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "glpat-",
    "xox",
    "aqa_",
    "aqsv1_",
    "aqn_",
    "aqp_",
    "aqe_",
];

/// The last `keep` bytes of one stream ([`KEEP_BYTES`] by default); `cut` when
/// earlier bytes were dropped.
#[derive(Debug)]
pub struct Tail {
    bytes: Vec<u8>,
    cut: bool,
    keep: usize,
}
impl Default for Tail {
    fn default() -> Self {
        Self::keeping(KEEP_BYTES)
    }
}
impl Tail {
    pub(crate) fn keeping(keep: usize) -> Self {
        Self {
            bytes: Vec::new(),
            cut: false,
            keep,
        }
    }
    pub(crate) fn cut(&self) -> bool {
        self.cut
    }
    pub fn push(&mut self, chunk: &[u8]) {
        self.bytes.extend_from_slice(chunk);
        let excess = self.bytes.len().saturating_sub(self.keep);
        if excess > 0 {
            self.bytes.drain(..excess);
            self.cut = true;
        }
    }
    /// The kept text, controls stripped; a first line that was cut is dropped.
    pub(crate) fn text(&self) -> String {
        let text = String::from_utf8_lossy(&self.bytes);
        let text = match self.cut {
            true => text.split_once('\n').map_or("", |(_, rest)| rest),
            false => &text,
        };
        strip_controls(text)
    }
}

/// The credential values in this process's environment.
pub fn env_secrets() -> Vec<String> {
    secret_values(
        std::env::vars_os().filter_map(|(name, value)| {
            Some((name.into_string().ok()?, value.into_string().ok()?))
        }),
    )
}

/// Values of variables in `vars` whose name marks a credential, so a command
/// that echoes its environment does not put them in the receipt.
pub fn secret_values(vars: impl IntoIterator<Item = (String, String)>) -> Vec<String> {
    let mut values: Vec<String> = vars
        .into_iter()
        .filter(|(name, value)| value.len() >= 8 && secret_name(&name.to_ascii_lowercase()))
        .map(|(_, value)| value)
        .collect();
    // Longest first, so a value that contains another is replaced whole.
    values.sort_by_key(|value| std::cmp::Reverse(value.len()));
    values
}
fn secret_name(lower: &str) -> bool {
    SECRET_NAMES.iter().any(|name| lower.contains(name))
}

const LOGS_LABEL: &str = "\n--- host logs (last lines) ---\n";

/// A private build log's last 40 lines. Redact before selecting the suffix so
/// truncation cannot separate a credential value from its assignment name.
/// The receipt formatter applies its tighter byte budget afterwards.
pub(crate) fn diagnostic_tail(text: &str, secrets: &[String]) -> String {
    let text = redact(&strip_controls(text), secrets);
    let text = text.trim_end();
    let start = text.rmatch_indices('\n').nth(39).map_or(0, |(i, _)| i + 1);
    take_tail(&text[start..], KEEP_BYTES).to_string()
}

/// The receipt detail of a failed step: `<step>: `<command>` failed: <ended>`,
/// then the tails of stderr and stdout and the host's `logs` (already
/// redacted), redacted and at most [`DETAIL_MAX_BYTES`].
pub fn failure(
    step: &str,
    argv: &[String],
    ended: &str,
    stderr: &Tail,
    stdout: &Tail,
    logs: &str,
    secrets: &[String],
) -> String {
    let command = redact(&argv.join(" "), secrets);
    let command = fit_front(&command, COMMAND_MAX_BYTES);
    let head = format!("{step}: `{command}` failed: {ended}");
    let (err, out) = (
        redact(&stderr.text(), secrets),
        redact(&stdout.text(), secrets),
    );
    let (err, out) = (err.trim(), out.trim());
    if err.is_empty() && out.is_empty() {
        let head = format!(
            "{head}; it wrote nothing to stdout or stderr (the {step} command must print why it failed)"
        );
        return with_logs(&head, logs);
    }
    const ERR_LABEL: &str = "\n--- stderr (last lines) ---\n";
    const OUT_LABEL: &str = "\n--- stdout (last lines) ---\n";
    let mut room = DETAIL_MAX_BYTES.saturating_sub(head.len() + ERR_LABEL.len() + OUT_LABEL.len());
    // The host's logs hold the probe and log tail it chose: up to half the room.
    let logs = match logs.trim() {
        "" => "",
        logs => take_tail(logs, room.saturating_sub(LOGS_LABEL.len()) / 2),
    };
    if !logs.is_empty() {
        room -= LOGS_LABEL.len() + logs.len();
    }
    // Errors are usually on stderr: it gets two thirds unless stdout is empty,
    // and stdout gets what stderr leaves.
    let err_room = if out.is_empty() { room } else { room * 2 / 3 };
    let err = take_tail(err, err_room);
    let out = take_tail(out, room - err.len());
    let mut detail = head;
    for (label, text) in [(ERR_LABEL, err), (OUT_LABEL, out), (LOGS_LABEL, logs)] {
        if !text.is_empty() {
            detail.push_str(label);
            detail.push_str(text);
        }
    }
    bounded(&detail)
}

/// `head`, then as much of the end of the host's `logs` (already redacted) as
/// fits in [`DETAIL_MAX_BYTES`].
pub fn with_logs(head: &str, logs: &str) -> String {
    let logs = take_tail(
        logs.trim(),
        DETAIL_MAX_BYTES.saturating_sub(head.len() + LOGS_LABEL.len()),
    );
    match logs {
        "" => bounded(head),
        logs => bounded(&format!("{head}{LOGS_LABEL}{logs}")),
    }
}

/// The end of `text` in at most `max` bytes: whole lines while any fit, else
/// the last bytes at a character boundary.
pub(crate) fn take_tail(text: &str, max: usize) -> &str {
    let mut text = text.trim_end();
    while text.len() > max {
        match text.find('\n') {
            Some(newline) => text = &text[newline + 1..],
            None => return fit_back(text, max),
        }
    }
    text
}
fn fit_back(text: &str, max: usize) -> &str {
    let mut start = text.len().saturating_sub(max);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}
fn fit_front(text: &str, max: usize) -> &str {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Removes ANSI escape sequences and every control character but newline and
/// tab; a carriage return only ends a progress line.
pub(crate) fn strip_controls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => {
                if chars.next_if_eq(&'[').is_some() {
                    chars.find(|c| ('@'..='~').contains(c));
                }
            }
            '\n' | '\t' => out.push(c),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// `text` with the given secret values, credential assignments, URL
/// passwords, bearer tokens, provider keys and JWTs replaced by `[redacted]`.
pub fn redact(text: &str, secrets: &[String]) -> String {
    let mut text = text.to_string();
    for secret in secrets {
        text = text.replace(secret.as_str(), REDACTED);
    }
    let mut in_key_block = false;
    let mut lines = Vec::new();
    for line in text.split('\n') {
        if in_key_block || (line.contains("-----BEGIN") && line.contains("PRIVATE KEY")) {
            if !in_key_block {
                lines.push("[redacted private key]".to_string());
            }
            in_key_block = !line.contains("-----END");
            continue;
        }
        lines.push(redact_words(&redact_assignments(&redact_url_passwords(
            line,
        ))));
    }
    lines.join("\n")
}

/// `scheme://user:password@host` keeps the user and loses the password.
fn redact_url_passwords(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(at) = rest.find("://") {
        let (before, after) = rest.split_at(at + 3);
        out.push_str(before);
        let authority_end = after
            .find(['/', ' ', '\t', '"', '\''])
            .unwrap_or(after.len());
        let authority = &after[..authority_end];
        match (authority.rfind('@'), authority.find(':')) {
            (Some(at), Some(colon)) if colon < at => {
                out.push_str(&authority[..=colon]);
                out.push_str(REDACTED);
                out.push_str(&authority[at..]);
            }
            _ => out.push_str(authority),
        }
        rest = &after[authority_end..];
    }
    out.push_str(rest);
    out
}

/// `NAME=value` and `name: value` where the name marks a credential keep the
/// name and lose the value.
fn redact_assignments(line: &str) -> String {
    let lower = line.to_ascii_lowercase();
    let mut out = String::with_capacity(line.len());
    let mut at = 0;
    while let Some(found) = SECRET_NAMES
        .iter()
        .filter_map(|name| lower[at..].find(name).map(|i| at + i + name.len()))
        .min()
    {
        let name_end = found
            + lower[found..]
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || b"_-".contains(b))
                .count();
        let rest = line[name_end..].trim_start_matches(['"', '\'', ' ', '\t']);
        let Some(value) = rest.strip_prefix(['=', ':']) else {
            out.push_str(&line[at..name_end]);
            at = name_end;
            continue;
        };
        let value = value.trim_start_matches([' ', '\t', '"', '\'']);
        let start = line.len() - value.len();
        let length = value
            .find([' ', '\t', '"', '\'', '&', ',', ';', ')'])
            .unwrap_or(value.len());
        out.push_str(&line[at..start]);
        if length > 0 && &value[..length] != REDACTED {
            out.push_str(REDACTED);
        } else {
            out.push_str(&value[..length]);
        }
        at = start + length;
    }
    out.push_str(&line[at..]);
    out
}

/// Provider keys, JWTs and the word after `Bearer`.
fn redact_words(line: &str) -> String {
    let token_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.');
    let mut out = String::with_capacity(line.len());
    let mut previous = "";
    let mut rest = line;
    while let Some(c) = rest.chars().next() {
        let mut end = rest.find(|c: char| !token_char(c)).unwrap_or(rest.len());
        if end == 0 {
            out.push(c);
            rest = &rest[c.len_utf8()..];
            continue;
        }
        let word = &rest[..end];
        let key = word.len() >= 16 && KEY_PREFIXES.iter().any(|p| word.starts_with(p));
        let jwt = word.len() >= 24 && word.starts_with("eyJ") && word.matches('.').count() == 2;
        // `Bearer [redacted]` stays as it is, so redacting twice changes nothing.
        let bearer = previous.eq_ignore_ascii_case("bearer")
            && word.len() >= 8
            && !(word == "redacted" && out.ends_with('['));
        if bearer {
            // A base64 token has characters a word does not, such as `+` and `/`.
            end = rest
                .find(|c: char| c.is_whitespace() || "\"',;)".contains(c))
                .unwrap_or(rest.len());
        }
        out.push_str(if key || jwt || bearer { REDACTED } else { word });
        previous = word;
        rest = &rest[end..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // Credential-shaped values are assembled at run time, never written as literals.
    fn key() -> String {
        ["sk", "-", "A1b2C3d4E5f6G7h8I9j0"].concat()
    }
    fn tail(text: &str) -> Tail {
        let mut tail = Tail::default();
        tail.push(text.as_bytes());
        tail
    }

    #[test]
    fn credentials_are_redacted_and_ordinary_text_stays() {
        let key = key();
        let jwt = ["eyJhbGciOiJIUzI1NiJ9", "eyJzdWIiOiJ4In0", "c2ln"].join(".");
        let env_secret = ["host", "-only-", "value-123"].concat();
        let text = format!(
            "using {key}\nAuthorization: Bearer abcdef0123456789\nDATABASE_URL=postgres://aq:pw0rd@db:5432/aq\n\
             git clone https://bot:hunter22@github.com/x.git\nPASSWORD=hunter2hunter2 next\njwt {jwt}\n\
             echoed {env_secret}\nerror[E0425]: cannot find value `x` in this scope"
        );
        let out = redact(&text, std::slice::from_ref(&env_secret));
        for secret in [
            key.as_str(),
            &jwt,
            "abcdef0123456789",
            "pw0rd",
            "hunter22",
            "hunter2hunter2",
            &env_secret,
        ] {
            assert!(!out.contains(secret), "{secret} in {out}");
        }
        assert!(
            out.contains("https://bot:[redacted]@github.com/x.git"),
            "{out}"
        );
        assert!(out.contains("PASSWORD=[redacted] next"), "{out}");
        assert!(out.contains("error[E0425]: cannot find value `x` in this scope"));
        let block = format!(
            "a\n-----BEGIN {} KEY-----\nMIIE\n-----END KEY-----\nb",
            "PRIVATE"
        );
        assert_eq!(redact(&block, &[]), "a\n[redacted private key]\nb");
    }

    #[test]
    fn only_secret_named_variables_of_useful_length_are_collected() {
        let vars = [
            ("GH_TOKEN", "abcdefgh12345"),
            ("PATH", "/usr/bin:/bin"),
            ("DB_PASSWORD", "short"),
            ("AQ_DATABASE_URL", "postgres://a:b@c/d"),
        ]
        .map(|(n, v)| (n.to_string(), v.to_string()));
        assert_eq!(secret_values(vars), ["postgres://a:b@c/d", "abcdefgh12345"]);
    }

    #[test]
    fn private_build_tail_redacts_before_keeping_forty_lines_and_bounding_bytes() {
        let secret = key();
        let text = format!(
            "{}\x1b[31mstage: check-image\x1b[0m\nAPI_TOKEN={secret}\nerror: feature set mismatch\n",
            "old build output\n".repeat(100)
        );
        let tail = diagnostic_tail(&text, &[]);
        assert_eq!(tail.lines().count(), 40);
        assert!(
            tail.ends_with("stage: check-image\nAPI_TOKEN=[redacted]\nerror: feature set mismatch")
        );
        assert!(!tail.contains(&secret) && !tail.contains('\x1b'));
        let long = diagnostic_tail(&format!("{}\nerror: last line", "é".repeat(20000)), &[]);
        assert!(long.len() <= KEEP_BYTES);
        assert!(long.ends_with("error: last line"));
        let block = format!(
            "-----BEGIN {} KEY-----\n{}\n-----END PRIVATE KEY-----\nerror: build failed",
            "PRIVATE",
            "private material\n".repeat(60)
        );
        assert_eq!(
            diagnostic_tail(&block, &[]),
            "[redacted private key]\nerror: build failed"
        );
    }

    #[test]
    fn the_detail_names_the_command_and_ending_and_keeps_the_last_lines_within_the_bound() {
        let argv = ["/usr/local/bin/aq-host-build".to_string()];
        let mut stderr = Tail::default();
        for i in 0..2000 {
            stderr.push(format!("\x1b[1mcompiling unit {i:04}\x1b[0m\r\n").as_bytes());
        }
        stderr.push(b"error: could not compile `aq-server`\n");
        let stdout = tail("stage: docker build\n");
        let detail = failure("build", &argv, "exit code 101", &stderr, &stdout, "", &[]);
        assert!(detail.len() <= DETAIL_MAX_BYTES, "{}", detail.len());
        assert!(
            detail.starts_with("build: `/usr/local/bin/aq-host-build` failed: exit code 101\n"),
            "{detail}"
        );
        assert!(
            detail.contains("compiling unit 1999\nerror: could not compile `aq-server`"),
            "{detail}"
        );
        assert!(!detail.contains("unit 0000") && !detail.contains('\x1b'));
        assert!(detail.ends_with("--- stdout (last lines) ---\nstage: docker build"));
    }

    #[test]
    fn a_command_that_wrote_nothing_says_so() {
        let argv = ["sh".to_string(), "-c".to_string(), "exit 1".to_string()];
        let detail = failure(
            "build",
            &argv,
            "exit code 1",
            &Tail::default(),
            &tail(" \n"),
            "",
            &[],
        );
        assert_eq!(
            detail,
            "build: `sh -c exit 1` failed: exit code 1; it wrote nothing to stdout or stderr (the build command must print why it failed)"
        );
    }

    #[test]
    fn the_host_logs_keep_up_to_half_the_detail_after_the_streams() {
        let argv = ["release.py".to_string(), "activate".to_string()];
        let stderr = tail(&"Traceback line\n".repeat(400));
        let logs = format!(
            "{}scope probe: cursor_advanced=false fresh_command=false\ncanary: insufficient_quota",
            "old fleet log line\n".repeat(400)
        );
        let detail = failure(
            "activate",
            &argv,
            "exit code 1",
            &stderr,
            &Tail::default(),
            &logs,
            &[],
        );
        assert!(detail.len() <= DETAIL_MAX_BYTES, "{}", detail.len());
        let (streams, kept) = detail.split_once(LOGS_LABEL).unwrap();
        assert!(streams.contains("--- stderr (last lines) ---\nTraceback line"));
        assert!(
            kept.ends_with("cursor_advanced=false fresh_command=false\ncanary: insufficient_quota"),
            "{kept}"
        );
        assert!(kept.len() <= DETAIL_MAX_BYTES / 2 && streams.len() > DETAIL_MAX_BYTES / 3);

        let silent = failure(
            "activate",
            &argv,
            "exit code 1",
            &Tail::default(),
            &Tail::default(),
            "probe: down",
            &[],
        );
        assert!(
            silent.ends_with(
                "must print why it failed)\n--- host logs (last lines) ---\nprobe: down"
            ),
            "{silent}"
        );
        assert_eq!(with_logs("head", " \n"), "head");
    }
}
