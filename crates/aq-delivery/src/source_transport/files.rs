//! Filesystem access to an aq-git installation and its exported artifacts.
use super::{GitManifest, Uuid, Value};
use sha2::{Digest as _, Sha256};
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::Path,
};

#[derive(Debug, thiserror::Error)]
#[error("invalid or inconsistent aq-git artifact")]
pub struct InvalidArtifact;
type Result<T> = std::result::Result<T, InvalidArtifact>;

pub struct Installation(File);
pub struct ArtifactDirectory(File);
const BUNDLE: &str = "objects.bundle";

#[derive(Default)]
pub struct BundleInventory {
    pub bundles: Vec<(Uuid, u64)>,
    pub unreadable: Vec<Uuid>,
}

impl Installation {
    pub fn open(path: &Path) -> Result<Self> {
        open_root(path).map(Self)
    }
    pub fn id(&self) -> Result<Uuid> {
        let format = bounded_file(&self.0, "format.json", 65_536)?;
        let format: Value = serde_json::from_slice(&format).map_err(|_| InvalidArtifact)?;
        if format["format_version"] != 1 {
            return Err(InvalidArtifact);
        }
        format["installation_id"]
            .as_str()
            .and_then(|s| Uuid::parse_str(s).ok())
            .filter(|id| !id.is_nil())
            .ok_or(InvalidArtifact)
    }
    pub fn artifact(&self, operation: Uuid) -> Result<ArtifactDirectory> {
        self.artifacts()
            .and_then(|root| artifact_directory(&root, operation))
            .map_err(|_| InvalidArtifact)
    }
    fn artifacts(&self) -> io::Result<File> {
        private_directory(&self.0, "artifacts")
    }
    /// Read sizes without opening any bundle outside the checked directory.
    pub fn bundles(&self) -> io::Result<BundleInventory> {
        let Some(artifacts) = missing(self.artifacts())? else {
            return Ok(BundleInventory::default());
        };
        let mut entries = nix::dir::Dir::from(artifacts.try_clone()?)?;
        let mut inventory = BundleInventory::default();
        for entry in entries.iter() {
            let entry = entry?;
            let Ok(name) = entry.file_name().to_str() else {
                continue;
            };
            let Ok(id) = Uuid::parse_str(name) else {
                continue;
            };
            if name == id.to_string() {
                match self.bundle_bytes_in(&artifacts, id) {
                    Ok(Some(bytes)) => inventory.bundles.push((id, bytes)),
                    Ok(None) => {}
                    Err(_) => inventory.unreadable.push(id),
                }
            }
        }
        Ok(inventory)
    }
    pub fn profiled_bundle_bytes(&self, operation: Uuid, project: Uuid) -> io::Result<Option<u64>> {
        Ok(self
            .profiled_bundle(operation, project)?
            .and_then(|(_, bytes)| bytes))
    }
    fn bundle_bytes_in(&self, artifacts: &File, operation: Uuid) -> io::Result<Option<u64>> {
        missing(artifact_directory(artifacts, operation).and_then(|dir| dir.bundle_bytes()))
    }
    /// Only the fixed bundle member is removed. The caller owns the durable
    /// export release and retries until this unlink is synced.
    pub fn delete_released_bundle(
        &self,
        operation: Uuid,
        project: Uuid,
    ) -> io::Result<Option<u64>> {
        use nix::unistd::{UnlinkatFlags, unlinkat};
        use std::os::fd::AsRawFd;
        let Some((dir, bytes)) = self.profiled_bundle(operation, project)? else {
            return Ok(None);
        };
        let deleted = match bytes {
            Some(bytes) => missing(
                unlinkat(Some(dir.0.as_raw_fd()), BUNDLE, UnlinkatFlags::NoRemoveDir)
                    .map(|()| bytes)
                    .map_err(io::Error::from),
            )?,
            None => None,
        };
        dir.0.sync_all()?;
        Ok(deleted)
    }
    fn profiled_bundle(
        &self,
        operation: Uuid,
        project: Uuid,
    ) -> io::Result<Option<(ArtifactDirectory, Option<u64>)>> {
        let Some(dir) = missing(
            self.artifacts()
                .and_then(|artifacts| artifact_directory(&artifacts, operation)),
        )?
        else {
            return Ok(None);
        };
        let bytes = missing(dir.bundle_bytes())?;
        if bytes.is_some() {
            // The server can release a reservation even when aq-git refused
            // its UUID as already owned by a different operation.
            let journal = private_directory(&self.0, "operations")?;
            let record = bounded_file(&journal, &format!("{operation}.json"), 2 * 1024 * 1024)
                .map_err(|error| {
                    io::Error::other(format!("cannot read aq-git export journal: {error}"))
                })?;
            let record: Value = serde_json::from_slice(&record)?;
            let correlation = &record["payload"]["params"]["caller_correlation"];
            if record["version"] != 1
                || record["id"] != operation.to_string()
                || record["payload"]["operation"] != "artifact.export"
                || correlation["owner"] != "aq.profiled-base-v1"
                || correlation["project_id"] != project.to_string()
            {
                return Err(io::Error::other(
                    "aq-git operation does not own this profiled export",
                ));
            }
        }
        Ok(Some((dir, bytes)))
    }
}
fn missing<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}
fn private_directory(parent: &File, name: &str) -> io::Result<File> {
    let dir = open_member_io(parent, std::ffi::OsStr::new(name), true)?;
    private_metadata(&dir, true).map_err(io::Error::other)?;
    Ok(dir)
}
fn artifact_directory(artifacts: &File, operation: Uuid) -> io::Result<ArtifactDirectory> {
    private_directory(artifacts, &operation.to_string()).map(ArtifactDirectory)
}

impl ArtifactDirectory {
    fn bundle_bytes(&self) -> io::Result<u64> {
        let file = open_member_io(&self.0, std::ffi::OsStr::new(BUNDLE), false)?;
        Ok(private_metadata(&file, false)
            .map_err(io::Error::other)?
            .len())
    }
    pub fn manifest(&self, max: usize) -> Result<Vec<u8>> {
        bounded_file(&self.0, "manifest.json", max)
    }
    pub fn verify_bundle(&self, manifest: &GitManifest) -> Result<(u64, String)> {
        let mut bundle = open_member(&self.0, std::ffi::OsStr::new(BUNDLE), false)?;
        let before = private_metadata(&bundle, false)?;
        if before.len() != manifest.bundle_size {
            return Err(InvalidArtifact);
        }
        let (total, hash) = hash_stream(&mut bundle, manifest.bundle_size)?;
        let contents_match =
            total == manifest.bundle_size && manifest.bundle_sha256.as_deref() == Some(&hash);
        if !contents_match || !unchanged(&before, &bundle.metadata().map_err(|_| InvalidArtifact)?)
        {
            return Err(InvalidArtifact);
        }
        Ok((total, hash))
    }
    pub fn read_bundle(&self, expected: u64, offset: u64, count: usize) -> Result<Vec<u8>> {
        if count > 1_048_576
            || offset
                .checked_add(count as u64)
                .is_none_or(|end| end > expected)
        {
            return Err(InvalidArtifact);
        }
        let mut file = open_member(&self.0, std::ffi::OsStr::new(BUNDLE), false)?;
        let before = private_metadata(&file, false)?;
        if before.len() != expected {
            return Err(InvalidArtifact);
        }
        file.seek(SeekFrom::Start(offset))
            .map_err(|_| InvalidArtifact)?;
        let mut bytes = vec![0; count];
        file.read_exact(&mut bytes).map_err(|_| InvalidArtifact)?;
        if !unchanged(&before, &file.metadata().map_err(|_| InvalidArtifact)?) {
            return Err(InvalidArtifact);
        }
        Ok(bytes)
    }
}
fn hash_stream(bundle: &mut File, size: u64) -> Result<(u64, String)> {
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 65_536];
    let mut total = 0u64;
    loop {
        let remaining = size
            .checked_add(1)
            .and_then(|n| n.checked_sub(total))
            .ok_or(InvalidArtifact)?;
        let cap = buffer
            .len()
            .min(usize::try_from(remaining).unwrap_or(usize::MAX));
        if cap == 0 {
            return Err(InvalidArtifact);
        }
        let count = bundle
            .read(&mut buffer[..cap])
            .map_err(|_| InvalidArtifact)?;
        if count == 0 {
            break;
        }
        total += count as u64;
        if total > size {
            return Err(InvalidArtifact);
        }
        hasher.update(&buffer[..count]);
    }
    Ok((total, hex::encode(hasher.finalize())))
}

fn open_member(
    parent: &std::fs::File,
    name: &std::ffi::OsStr,
    directory: bool,
) -> Result<std::fs::File> {
    open_member_io(parent, name, directory).map_err(|_| InvalidArtifact)
}
fn open_member_io(parent: &File, name: &std::ffi::OsStr, directory: bool) -> io::Result<File> {
    use nix::{
        fcntl::{OFlag, openat},
        sys::stat::Mode,
    };
    use std::os::fd::{AsRawFd, FromRawFd};
    let mut flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
    if directory {
        flags |= OFlag::O_DIRECTORY;
    }
    let fd = openat(Some(parent.as_raw_fd()), name, flags, Mode::empty())?;
    // openat returned a newly owned descriptor. No other owner is constructed.
    Ok(unsafe { std::fs::File::from_raw_fd(fd) })
}
fn private_metadata(file: &std::fs::File, directory: bool) -> Result<std::fs::Metadata> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata().map_err(|_| InvalidArtifact)?;
    let right_kind = if directory {
        meta.is_dir()
    } else {
        meta.is_file()
    };
    let private = meta.uid() == nix::unistd::geteuid().as_raw() && meta.mode() & 0o022 == 0;
    if !private || !right_kind {
        return Err(InvalidArtifact);
    }
    Ok(meta)
}
fn open_root(path: &std::path::Path) -> Result<std::fs::File> {
    use std::path::Component;
    if !path.is_absolute() {
        return Err(InvalidArtifact);
    }
    let mut dir = std::fs::File::open("/").map_err(|_| InvalidArtifact)?;
    for part in path.components() {
        match part {
            Component::RootDir => {}
            Component::Normal(name) => dir = open_member(&dir, name, true)?,
            _ => return Err(InvalidArtifact),
        }
    }
    private_metadata(&dir, true)?;
    Ok(dir)
}
fn unchanged(before: &std::fs::Metadata, after: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    (
        before.dev(),
        before.ino(),
        before.len(),
        before.mtime(),
        before.mtime_nsec(),
        before.ctime(),
        before.ctime_nsec(),
    ) == (
        after.dev(),
        after.ino(),
        after.len(),
        after.mtime(),
        after.mtime_nsec(),
        after.ctime(),
        after.ctime_nsec(),
    )
}
fn bounded_file(parent: &std::fs::File, name: &str, cap: usize) -> Result<Vec<u8>> {
    let mut file = open_member(parent, std::ffi::OsStr::new(name), false)?;
    let before = private_metadata(&file, false)?;
    if before.len() == 0 || before.len() > cap as u64 {
        return Err(InvalidArtifact);
    }
    let mut bytes = Vec::with_capacity(before.len() as usize);
    file.by_ref()
        .take((cap + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| InvalidArtifact)?;
    let size_matches = bytes.len() <= cap && bytes.len() as u64 == before.len();
    if !size_matches || !unchanged(&before, &file.metadata().map_err(|_| InvalidArtifact)?) {
        return Err(InvalidArtifact);
    }
    Ok(bytes)
}
