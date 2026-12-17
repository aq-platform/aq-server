//! Context use is read from the CLI's own transcript (Claude's project JSONL in
//! its config directory, Codex's `sessions`). A renewal archives the transcript
//! under `/host/transcripts/` with its digest and removes it from the home, so a
//! fresh CLI never measures or resumes the old conversation.
use super::write_private;
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::{
    fs::File,
    io::{BufRead, Read, Seek, SeekFrom, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

/// A file the native identity wrote. The root controller never follows a
/// symlink there, nor reads another owner's file through a planted link.
pub(super) enum Native {
    Absent,
    Rejected,
    File(File),
}
pub(super) fn open_native(path: &Path, uid: u32) -> Result<Native> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path);
    match file {
        Ok(file) => {
            let meta = file.metadata()?;
            Ok(
                if meta.is_file() && meta.uid() == uid && meta.nlink() == 1 {
                    Native::File(file)
                } else {
                    Native::Rejected
                },
            )
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Native::Absent),
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => Ok(Native::Rejected),
        Err(e) => Err(e.into()),
    }
}

fn jsonl_files(path: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    let entries = match std::fs::read_dir(path) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        // DirEntry::file_type does not follow symlinks.
        if entry.file_type()?.is_dir() {
            jsonl_files(&entry.path(), out)?;
        } else if entry.path().extension().is_some_and(|s| s == "jsonl") {
            out.push(entry.path());
        }
    }
    Ok(())
}

/// Codex's session files, newest first, with the CLI UUID each one records.
fn codex_sessions(home: &Path, uid: u32) -> Result<Vec<(PathBuf, String)>> {
    let mut paths = Vec::new();
    jsonl_files(&home.join("sessions"), &mut paths)?;
    paths.sort();
    let mut found = Vec::new();
    for path in paths.into_iter().rev() {
        let Native::File(file) = open_native(&path, uid)? else {
            continue;
        };
        let mut line = String::new();
        std::io::BufReader::new(file)
            .take(65536)
            .read_line(&mut line)?;
        if let Ok(value) = serde_json::from_str::<Value>(&line)
            && value["type"] == "session_meta"
            && let Some(id) = value["payload"]["id"].as_str()
            && uuid::Uuid::parse_str(id).is_ok()
        {
            found.push((path, id.to_owned()));
        }
    }
    Ok(found)
}

/// Codex creates its own UUID. Its session_meta record is available even before
/// the first turn finishes, so a crash can resume that actual CLI session.
pub(super) fn codex_id(home: &Path, uid: u32) -> Result<Option<String>> {
    Ok(latest_codex_transcript(home, uid)?.map(|(_, id)| id))
}

pub(super) fn latest_codex_transcript(home: &Path, uid: u32) -> Result<Option<(PathBuf, String)>> {
    Ok(codex_sessions(home, uid)?.into_iter().next())
}

/// The transcript of CLI session `cli_id`, if the CLI has written one.
pub(super) fn transcript(
    home: &Path,
    claude: bool,
    cli_id: &str,
    uid: u32,
) -> Result<Option<PathBuf>> {
    ensure!(
        uuid::Uuid::parse_str(cli_id).is_ok(),
        "CLI session identity"
    );
    if !claude {
        return Ok(codex_sessions(home, uid)?
            .into_iter()
            .find(|(_, id)| id == cli_id)
            .map(|(path, _)| path));
    }
    // Claude keeps one directory per encoded working directory.
    let entries = match std::fs::read_dir(home.join("projects")) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let path = entry.path().join(format!("{cli_id}.jsonl"));
        if std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

fn contains(line: &[u8], needle: &[u8]) -> bool {
    line.windows(needle.len()).any(|w| w == needle)
}
fn field(value: &Value, name: &str) -> u64 {
    value[name].as_u64().unwrap_or(0)
}
/// Context size reported by one transcript record: the prompt of the latest
/// model call plus its output.
fn usage(line: &[u8], claude: bool) -> Option<u64> {
    if claude {
        if !contains(line, b"\"usage\"") {
            return None;
        }
        let value: Value = serde_json::from_slice(line).ok()?;
        if value["type"] != "assistant" || value["isSidechain"] == true {
            return None;
        }
        let usage = &value["message"]["usage"];
        usage["input_tokens"].as_u64()?;
        Some(
            [
                "input_tokens",
                "cache_creation_input_tokens",
                "cache_read_input_tokens",
                "output_tokens",
            ]
            .iter()
            .map(|name| field(usage, name))
            .fold(0u64, u64::saturating_add),
        )
    } else {
        if !contains(line, b"token_count") {
            return None;
        }
        let value: Value = serde_json::from_slice(line).ok()?;
        if value["type"] != "event_msg" || value["payload"]["type"] != "token_count" {
            return None;
        }
        let last = &value["payload"]["info"]["last_token_usage"];
        last.as_object()?;
        Some(last["total_tokens"].as_u64().unwrap_or_else(|| {
            field(last, "input_tokens").saturating_add(field(last, "output_tokens"))
        }))
    }
}

/// The context use of the newest usage record. The transcript is read backwards,
/// so a long session costs only its tail; one over-long line is skipped rather
/// than held in memory.
pub(super) fn tokens(path: &Path, claude: bool, uid: u32) -> Result<Option<u64>> {
    const CHUNK: u64 = 1 << 20;
    const LONGEST_LINE: usize = 16 << 20;
    let Native::File(mut file) = open_native(path, uid)? else {
        return Ok(None);
    };
    let mut end = file.metadata()?.len();
    // Bytes after `end` that precede the first complete line already scanned.
    let mut carry = Vec::new();
    let mut oversized = false;
    while end > 0 {
        let start = end.saturating_sub(CHUNK);
        let mut buffer = vec![0; usize::try_from(end - start)?];
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut buffer)?;
        buffer.extend_from_slice(&carry);
        let first = if start == 0 {
            0
        } else if let Some(newline) = buffer.iter().position(|b| *b == b'\n') {
            newline + 1
        } else {
            if buffer.len() > LONGEST_LINE {
                buffer.clear();
                oversized = true;
            }
            carry = buffer;
            end = start;
            continue;
        };
        let mut lines = buffer[first..].split(|b| *b == b'\n').rev();
        if oversized {
            // The tail of a line whose start was dropped above.
            lines.next();
            oversized = false;
        }
        for line in lines {
            if let Some(tokens) = usage(line, claude) {
                return Ok(Some(tokens));
            }
        }
        // The partial line before the scanned ones, without its newline.
        carry = buffer[..first.saturating_sub(1)].to_vec();
        end = start;
    }
    Ok(None)
}

/// Moves a dead CLI's transcript into the controller's archive, records its
/// SHA-256 beside it, and keeps the newest `retained` archives.
pub(super) fn archive(
    root: &Path,
    transcript: &Path,
    uid: u32,
    cli_id: &str,
    reason: &str,
    now: u64,
    retained: u64,
) -> Result<()> {
    let Native::File(mut source) = open_native(transcript, uid)? else {
        return Ok(());
    };
    let directory = root.join("transcripts");
    std::fs::create_dir_all(&directory)?;
    std::fs::set_permissions(
        &directory,
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )?;
    let name = format!("{now:020}-{cli_id}");
    let temporary = directory.join(format!(".{name}.tmp-{}", uuid::Uuid::new_v4()));
    let mut target = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    let mut hasher = Sha256::new();
    let mut bytes = 0u64;
    let mut buffer = vec![0; 65536];
    loop {
        let read = source.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        target.write_all(&buffer[..read])?;
        bytes += read as u64;
    }
    target.sync_all()?;
    std::fs::rename(&temporary, directory.join(format!("{name}.jsonl")))?;
    let record = json!({"cli_session_id":cli_id,"sha256":format!("{:x}", hasher.finalize()),"bytes":bytes,"archived_at_ms":now,"reason":reason});
    write_private(
        &directory.join(format!("{name}.json")),
        &serde_json::to_vec(&record)?,
        None,
    )?;
    // The CLI is stopped with proof, so nothing writes the source any more.
    std::fs::remove_file(transcript)?;
    let mut archives = std::fs::read_dir(&directory)?
        .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
        .collect::<std::io::Result<Vec<_>>>()?
        .into_iter()
        .filter_map(|name| name.strip_suffix(".jsonl").map(str::to_owned))
        .filter(|name| !name.starts_with('.'))
        .collect::<Vec<_>>();
    archives.sort();
    let excess = archives
        .len()
        .saturating_sub(usize::try_from(retained.max(1))?);
    for old in &archives[..excess] {
        std::fs::remove_file(directory.join(format!("{old}.jsonl")))?;
        match std::fs::remove_file(directory.join(format!("{old}.json"))) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => (),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uid() -> u32 {
        unsafe { libc::geteuid() }
    }
    fn write(path: &Path, lines: &[String]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, lines.join("\n") + "\n").unwrap();
    }

    #[test]
    fn claude_context_is_the_newest_main_thread_call() {
        let home = tempfile::tempdir().unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        let path = home.path().join(format!("projects/-workspace/{id}.jsonl"));
        let call = |input: u64, sidechain: bool| {
            json!({"type":"assistant","isSidechain":sidechain,"message":{"usage":{"input_tokens":input,"cache_creation_input_tokens":100,"cache_read_input_tokens":1000,"output_tokens":5}}}).to_string()
        };
        write(
            &path,
            &[
                call(1, false),
                call(7, false),
                call(900_000, true),
                json!({"type":"user"}).to_string(),
            ],
        );
        let found = transcript(home.path(), true, &id, uid()).unwrap().unwrap();
        assert_eq!(found, path);
        assert_eq!(tokens(&found, true, uid()).unwrap(), Some(1112));
        let other = uuid::Uuid::new_v4().to_string();
        assert!(
            transcript(home.path(), true, &other, uid())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn codex_context_is_the_last_token_count_of_its_session() {
        let home = tempfile::tempdir().unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        let path = home.path().join("sessions/2026/11/29/rollout-a.jsonl");
        let count = |total: u64| {
            json!({"type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":1,"output_tokens":1,"total_tokens":total}}}}).to_string()
        };
        write(
            &path,
            &[
                json!({"type":"session_meta","payload":{"id":id}}).to_string(),
                count(10),
                count(160_000),
                json!({"type":"event_msg","payload":{"type":"token_count","info":null}})
                    .to_string(),
            ],
        );
        assert_eq!(codex_id(home.path(), uid()).unwrap(), Some(id.clone()));
        let found = transcript(home.path(), false, &id, uid()).unwrap().unwrap();
        assert_eq!(tokens(&found, false, uid()).unwrap(), Some(160_000));
    }

    #[test]
    fn records_across_read_chunks_and_over_long_lines_are_handled() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        let call = |input: u64, pad: usize| {
            json!({"type":"assistant","pad":"x".repeat(pad),"message":{"usage":{"input_tokens":input}}}).to_string()
        };
        // A record that straddles the first chunk boundary, then a line too
        // long to hold; the straddling record is still the newest usable one.
        write(
            &path,
            &[call(3, 10), call(42, 1 << 20), "y".repeat(17 << 20)],
        );
        assert_eq!(tokens(&path, true, uid()).unwrap(), Some(42));
    }

    #[test]
    fn symlinked_transcripts_are_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.jsonl");
        write(
            &real,
            &[json!({"type":"assistant","message":{"usage":{"input_tokens":9}}}).to_string()],
        );
        let link = dir.path().join("link.jsonl");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(tokens(&link, true, uid()).unwrap(), None);
        assert_eq!(tokens(&real, true, uid()).unwrap(), Some(9));
    }

    #[test]
    fn archives_move_record_their_digest_and_roll() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("host");
        std::fs::create_dir(&root).unwrap();
        for now in 1..=3u64 {
            let source = dir.path().join(format!("{now}.jsonl"));
            std::fs::write(&source, format!("record {now}\n")).unwrap();
            let id = uuid::Uuid::new_v4().to_string();
            archive(&root, &source, uid(), &id, "context", now, 2).unwrap();
            assert!(!source.exists());
        }
        let mut names = std::fs::read_dir(root.join("transcripts"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        names.sort();
        assert_eq!(names.len(), 4, "{names:?}");
        assert!(names[0].starts_with(&format!("{:020}-", 2)));
        let record: Value = serde_json::from_slice(
            &std::fs::read(root.join("transcripts").join(&names[2])).unwrap(),
        )
        .unwrap();
        assert_eq!(
            record["sha256"],
            format!("{:x}", Sha256::digest(b"record 3\n"))
        );
        assert_eq!(record["bytes"], 9);
    }
}
