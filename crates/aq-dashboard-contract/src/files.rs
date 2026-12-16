//! Shared confined file walk for dashboard bundles and operator plugin assets.
use crate::release_manifest::assets::MAX_TOTAL;
use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::File,
    io::Read,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt},
        },
    },
    path::Path,
};

/// Pin dashboard directories for the validated startup catalog.
pub fn plugin_directories<'a>(
    root: &Path,
    names: impl Iterator<Item = &'a str>,
) -> BTreeMap<String, File> {
    let root = File::options()
        .read(true)
        .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW | nix::libc::O_CLOEXEC)
        .open(root)
        .ok();
    names
        .filter_map(|name| {
            let package = open_at(root.as_ref()?, name, true).ok()?;
            let directory = open_at(&package, "dashboard", true).ok()?;
            Some((name.to_owned(), directory))
        })
        .collect()
}

/// Build a strong entity tag and check a conditional dashboard GET.
pub fn plugin_etag(bytes: &[u8], condition: Option<&str>) -> (String, bool) {
    let etag = format!("\"{}\"", hex::encode(Sha256::digest(bytes)));
    let matched = condition.is_some_and(|h| {
        h.split(',')
            .map(str::trim)
            .any(|v| v == "*" || v.strip_prefix("W/").unwrap_or(v) == etag)
    });
    (etag, matched)
}

pub fn open_at(directory: &File, name: &str, is_directory: bool) -> Result<File> {
    ensure!(
        !name.is_empty()
            && !name.contains('/')
            && !name.contains('\0')
            && name != "."
            && name != "..",
        "dashboard member name"
    );
    let name = std::ffi::CString::new(std::ffi::OsStr::new(name).as_bytes())?;
    let flags = nix::libc::O_RDONLY
        | nix::libc::O_NOFOLLOW
        | nix::libc::O_NONBLOCK
        | nix::libc::O_CLOEXEC
        | if is_directory {
            nix::libc::O_DIRECTORY
        } else {
            0
        };
    let fd = unsafe { nix::libc::openat(directory.as_raw_fd(), name.as_ptr(), flags) };
    ensure!(fd >= 0, "dashboard member unavailable");
    Ok(unsafe { File::from_raw_fd(fd) })
}
pub fn read_file(directory: &File, name: &str, limit: u64, exact: Option<u64>) -> Result<Vec<u8>> {
    ensure!(limit <= MAX_TOTAL, "dashboard file bound");
    let file = open_at(directory, name, false)?;
    let before = file.metadata()?;
    ensure!(
        before.is_file()
            && before.nlink() == 1
            && before.len() <= limit
            && exact.is_none_or(|n| n == before.len()),
        "dashboard member must be a bounded regular single-link file"
    );
    let mut bytes = Vec::with_capacity(before.len() as usize);
    file.take(limit + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= limit && exact.is_none_or(|n| n == bytes.len() as u64),
        "dashboard file changed size"
    );
    Ok(bytes)
}
pub fn plugin_mime(path: &str) -> Option<&'static str> {
    if !path
        .split('/')
        .all(|s| !s.is_empty() && s != "." && s != ".." && !s.contains(['\\', '\0']))
    {
        return None;
    }
    match path.rsplit_once('.')?.1 {
        "js" | "mjs" => Some("text/javascript"),
        "css" => Some("text/css"),
        "json" => Some("application/json"),
        "svg" => Some("image/svg+xml"),
        "png" => Some("image/png"),
        "woff2" => Some("font/woff2"),
        _ => None,
    }
}

pub fn read_path(root: &File, path: &str) -> Option<Vec<u8>> {
    let mut parts = path.split('/').peekable();
    let mut directory = root.try_clone().ok()?;
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            return read_file(&directory, part, MAX_TOTAL, None).ok();
        }
        directory = open_at(&directory, part, true).ok()?;
    }
    None
}
