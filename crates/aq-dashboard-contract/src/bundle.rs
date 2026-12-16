//! Verify the complete dashboard bundle once before serving its immutable bytes.
use crate::{
    files::{open_at, read_file},
    release_manifest::{
        Manifest,
        assets::{Files, asset_cache_control, mime},
    },
};
use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use sha2::{Digest as _, Sha256};
use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};
pub const MAX_MANIFEST: u64 = 256 * 1024;
#[derive(Clone)]
pub struct Asset {
    pub bytes: Bytes,
    pub mime: &'static str,
    pub cache_control: &'static str,
}
/// A configured trusted operator bundle, verified once before background owners
/// start. Cloned responses share bounded bytes; requests never open a pathname.
pub struct DashboardAssets {
    digest: String,
    files: BTreeMap<String, Asset>,
    manifest: Asset,
}
impl DashboardAssets {
    /// Lowercase SHA256 of the exact verified manifest bytes, not a re-encoding.
    pub fn digest(&self) -> &str {
        &self.digest
    }
    pub fn files(&self) -> &BTreeMap<String, Asset> {
        &self.files
    }
    pub fn manifest(&self) -> &Asset {
        &self.manifest
    }
    pub fn load(directory: &Path) -> Result<Self> {
        ensure!(
            !directory.as_os_str().is_empty(),
            "dashboard directory must not be empty"
        );
        let root = OpenOptions::new()
            .read(true)
            .custom_flags(
                nix::libc::O_DIRECTORY
                    | nix::libc::O_NOFOLLOW
                    | nix::libc::O_NONBLOCK
                    | nix::libc::O_CLOEXEC,
            )
            .open(directory)
            .context("dashboard root directory unavailable")?;
        let original = root.metadata()?;
        let bytes = read_file(&root, "dashboard-manifest.json", MAX_MANIFEST, None)?;
        let manifest: Manifest<Files> =
            serde_json::from_slice(&bytes).context("invalid dashboard manifest")?;
        manifest.validate_compatibility()?;
        let files = load_assets(&root, manifest.files)?;
        let current = std::fs::symlink_metadata(directory)?;
        ensure!(
            current.is_dir() && (current.dev(), current.ino()) == (original.dev(), original.ino()),
            "dashboard root changed while loading"
        );
        Ok(Self {
            files,
            digest: hex::encode(Sha256::digest(&bytes)),
            manifest: Asset {
                bytes: Bytes::from(bytes),
                mime: "application/json",
                cache_control: "no-cache",
            },
        })
    }
}
fn load_assets(root: &File, declaration: Files) -> Result<BTreeMap<String, Asset>> {
    let entries = declaration.validated()?;
    let assets = if entries.keys().any(|p| p.starts_with("assets/")) {
        Some(open_at(root, "assets", true)?)
    } else {
        None
    };
    let mut files = BTreeMap::new();
    for (name, entry) in entries {
        let bytes = if let Some(file) = name.strip_prefix("assets/") {
            read_file(
                assets
                    .as_ref()
                    .context("dashboard assets directory missing")?,
                file,
                entry.bytes,
                Some(entry.bytes),
            )?
        } else {
            read_file(root, &name, entry.bytes, Some(entry.bytes))?
        };
        ensure!(
            hex::encode(Sha256::digest(&bytes)) == entry.sha256,
            "dashboard asset integrity mismatch"
        );
        ensure!(
            name != "index.html" || !bytes.is_empty(),
            "empty dashboard index"
        );
        let asset = Asset {
            bytes: Bytes::from(bytes),
            mime: mime(&name).context("dashboard MIME missing")?,
            cache_control: asset_cache_control(&name),
        };
        files.insert(name, asset);
    }
    Ok(files)
}
