//! The spool directory both sides share:
//! `requests/` (written by the server), `claimed/` (a request the host started),
//! `progress/` (the phases it has started) and `receipts/` (written by the
//! host). Every file is written to a dot-file and renamed, so a reader never
//! sees half a file.
use crate::protocol::{Progress, Receipt, Request};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};
use uuid::Uuid;

/// The most bytes read from a file in the spool.
const MAX_FILE_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone)]
pub struct Spool {
    pub(crate) dir: PathBuf,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_string())
}

pub(crate) fn read_bounded(path: &Path) -> io::Result<Vec<u8>> {
    use io::Read;
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(invalid("spool file is too large"));
    }
    Ok(bytes)
}

/// Writes `value` to `path` as a whole: a reader never sees half a file.
pub(crate) fn write_new(path: &Path, value: &impl serde::Serialize) -> io::Result<()> {
    let bytes = serde_json::to_vec(value)?;
    let temp = path.with_extension(format!("{}.tmp", Uuid::new_v4()));
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)?;
    f.write_all(&bytes)?;
    f.sync_all()?;
    fs::rename(temp, path)
}

impl Spool {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }
    fn file(&self, folder: &str, operation: Uuid) -> PathBuf {
        self.dir.join(folder).join(format!("{operation}.json"))
    }
    fn write(&self, folder: &str, operation: Uuid, bytes: &[u8]) -> io::Result<()> {
        let folder_path = self.dir.join(folder);
        fs::create_dir_all(&folder_path)?;
        let temp = folder_path.join(format!(".{operation}.tmp"));
        let mut file = fs::File::create(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temp, self.file(folder, operation))
    }

    /// The server's side: queue a request for the host.
    pub fn write_request(&self, request: &Request) -> io::Result<()> {
        let bytes = serde_json::to_vec(request).map_err(|_| invalid("request"))?;
        self.write("requests", request.operation_id, &bytes)
    }
    /// Takes back a request the host has not started. False when the host has
    /// already claimed it (or it is gone), so the operation may still run.
    pub fn withdraw(&self, operation: Uuid) -> bool {
        fs::remove_file(self.file("requests", operation)).is_ok()
    }
    /// A claimed operation can still be changing the live service.
    pub fn is_claimed(&self, operation: Uuid) -> io::Result<bool> {
        self.file("claimed", operation).try_exists()
    }

    pub fn is_pending(&self, operation: Uuid) -> io::Result<bool> {
        self.file("requests", operation).try_exists()
    }
    /// The host's receipt, if there is one. A file that does not read as a
    /// well-formed receipt for this operation is an error, not an answer.
    pub fn receipt(&self, operation: Uuid) -> io::Result<Option<Receipt>> {
        let bytes = match read_bounded(&self.file("receipts", operation)) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let receipt: Receipt =
            serde_json::from_slice(&bytes).map_err(|_| invalid("receipt is not valid"))?;
        if receipt.operation_id != operation || !receipt.well_formed() {
            return Err(invalid("receipt is not valid"));
        }
        Ok(Some(receipt))
    }

    /// The host's side: the requests waiting, oldest file name first. A file
    /// that is not a request is moved aside so it cannot stop the queue.
    pub fn pending(&self) -> io::Result<Vec<Request>> {
        let folder = self.dir.join("requests");
        let entries = match fs::read_dir(&folder) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut names: Vec<_> = entries
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| !n.starts_with('.') && n.ends_with(".json"))
            .collect();
        names.sort();
        let mut requests = Vec::new();
        for name in names {
            let path = folder.join(&name);
            let parsed = read_bounded(&path)
                .ok()
                .and_then(|b| serde_json::from_slice::<Request>(&b).ok())
                .filter(|r| format!("{}.json", r.operation_id) == name);
            match parsed {
                Some(request) => requests.push(request),
                None => {
                    let _ = fs::create_dir_all(self.dir.join("rejected"));
                    let _ = fs::rename(&path, self.dir.join("rejected").join(&name));
                }
            }
        }
        Ok(requests)
    }
    /// Moves a request to `claimed/`. False when it is gone (the server
    /// withdrew it), so the host does not run it.
    pub fn claim(&self, operation: Uuid) -> io::Result<bool> {
        fs::create_dir_all(self.dir.join("claimed"))?;
        match fs::rename(
            self.file("requests", operation),
            self.file("claimed", operation),
        ) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }
    pub fn write_receipt(&self, receipt: &Receipt) -> io::Result<()> {
        let bytes = serde_json::to_vec(receipt).map_err(|_| invalid("receipt"))?;
        self.write("receipts", receipt.operation_id, &bytes)
    }
    /// The host's side: the phases started so far.
    pub fn write_progress(&self, progress: &Progress) -> io::Result<()> {
        let bytes = serde_json::to_vec(progress).map_err(|_| invalid("progress"))?;
        self.write("progress", progress.operation_id, &bytes)
    }
    /// The host's progress on an operation, if it has started one. Like a
    /// receipt, a file that is not well-formed progress for it is an error.
    pub fn progress(&self, operation: Uuid) -> io::Result<Option<Progress>> {
        let bytes = match read_bounded(&self.file("progress", operation)) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let progress: Progress =
            serde_json::from_slice(&bytes).map_err(|_| invalid("progress is not valid"))?;
        if progress.operation_id != operation || !progress.well_formed() {
            return Err(invalid("progress is not valid"));
        }
        Ok(Some(progress))
    }
    /// Whether a claimed request has no receipt: the host stopped part-way.
    pub fn claimed_without_receipt(&self) -> io::Result<Vec<Uuid>> {
        let entries = match fs::read_dir(self.dir.join("claimed")) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        Ok(entries
            .filter_map(Result::ok)
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                let id = name.strip_suffix(".json")?.parse::<Uuid>().ok()?;
                (!self.file("receipts", id).exists()).then_some(id)
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{ErrorCode, Kind, Outcome, REQUEST_SCHEMA};

    fn request(id: u128) -> Request {
        Request {
            schema: REQUEST_SCHEMA.into(),
            operation_id: Uuid::from_u128(id),
            kind: Kind::Restart,
            commit: None,
            previous_commit: None,
            health_timeout_secs: 30,
            requested_at_ms: 1,
            expires_at_ms: 2,
            reason: "reload credentials".into(),
            worker: None,
        }
    }

    #[test]
    fn a_request_goes_to_the_host_and_a_receipt_comes_back() {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::new(dir.path());
        let req = request(1);
        assert_eq!(spool.receipt(req.operation_id).unwrap(), None);
        spool.write_request(&req).unwrap();
        assert_eq!(spool.pending().unwrap(), vec![req.clone()]);
        assert!(spool.claim(req.operation_id).unwrap());
        assert!(spool.pending().unwrap().is_empty());
        assert!(!spool.claim(req.operation_id).unwrap(), "claimed once");
        assert_eq!(
            spool.claimed_without_receipt().unwrap(),
            vec![req.operation_id]
        );
        let receipt = Receipt::new(&req, Outcome::Succeeded, None);
        spool.write_receipt(&receipt).unwrap();
        assert_eq!(spool.receipt(req.operation_id).unwrap(), Some(receipt));
        assert!(spool.claimed_without_receipt().unwrap().is_empty());
    }

    #[test]
    fn progress_round_trips_and_a_foreign_or_overlong_file_is_refused() {
        use crate::protocol::{Mark, PROGRESS_MAX_PHASES, PROGRESS_SCHEMA, Phase, Progress};
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::new(dir.path());
        let id = Uuid::from_u128(1);
        assert_eq!(spool.progress(id).unwrap(), None);
        let mark = Mark {
            phase: Phase::Build,
            at_ms: 5,
        };
        let progress = Progress {
            schema: PROGRESS_SCHEMA.into(),
            operation_id: id,
            phases: vec![mark.clone()],
        };
        spool.write_progress(&progress).unwrap();
        assert_eq!(spool.progress(id).unwrap(), Some(progress.clone()));
        let other = Progress {
            operation_id: Uuid::from_u128(2),
            ..progress.clone()
        };
        fs::write(
            dir.path().join("progress").join(format!("{id}.json")),
            serde_json::to_vec(&other).unwrap(),
        )
        .unwrap();
        assert!(spool.progress(id).is_err());
        let long = Progress {
            phases: vec![mark; PROGRESS_MAX_PHASES + 1],
            ..progress
        };
        spool.write_progress(&long).unwrap();
        assert!(spool.progress(id).is_err());
    }

    #[test]
    fn the_server_can_withdraw_only_a_request_the_host_has_not_claimed() {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::new(dir.path());
        spool.write_request(&request(1)).unwrap();
        spool.write_request(&request(2)).unwrap();
        assert!(spool.withdraw(Uuid::from_u128(1)));
        assert!(!spool.withdraw(Uuid::from_u128(1)));
        assert!(spool.claim(Uuid::from_u128(2)).unwrap());
        assert!(!spool.withdraw(Uuid::from_u128(2)));
        assert!(
            !spool.claim(Uuid::from_u128(1)).unwrap(),
            "a withdrawn request is not run"
        );
    }

    #[test]
    fn a_file_that_is_not_a_request_or_receipt_is_set_aside_or_refused() {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::new(dir.path());
        fs::create_dir_all(dir.path().join("requests")).unwrap();
        fs::write(dir.path().join("requests").join("junk.json"), b"{").unwrap();
        // A well-formed request under another operation's name is not trusted either.
        let misnamed = serde_json::to_vec(&request(5)).unwrap();
        fs::write(
            dir.path()
                .join("requests")
                .join(format!("{}.json", Uuid::from_u128(6))),
            misnamed,
        )
        .unwrap();
        spool.write_request(&request(1)).unwrap();
        assert_eq!(spool.pending().unwrap(), vec![request(1)]);
        assert!(dir.path().join("rejected").join("junk.json").exists());

        // A receipt for another operation, or with an outcome and error that
        // disagree, is an error rather than an answer.
        let other = Receipt::new(&request(9), Outcome::Succeeded, None);
        fs::create_dir_all(dir.path().join("receipts")).unwrap();
        fs::write(
            dir.path()
                .join("receipts")
                .join(format!("{}.json", Uuid::from_u128(1))),
            serde_json::to_vec(&other).unwrap(),
        )
        .unwrap();
        assert!(spool.receipt(Uuid::from_u128(1)).is_err());
        let contradictory = Receipt::new(&request(2), Outcome::Failed, None);
        spool.write_receipt(&contradictory).unwrap();
        assert!(spool.receipt(Uuid::from_u128(2)).is_err());
        let typed = Receipt::new(&request(3), Outcome::Failed, Some(ErrorCode::BuildFailed));
        spool.write_receipt(&typed).unwrap();
        assert_eq!(spool.receipt(Uuid::from_u128(3)).unwrap(), Some(typed));
    }
}
