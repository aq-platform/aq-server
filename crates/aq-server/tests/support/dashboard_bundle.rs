use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{fs, path::Path};

pub(super) fn write_bundle(root: &Path, index: &[u8], script: &[u8]) {
    fs::create_dir(root.join("assets")).unwrap();
    let mut files = Map::<String, Value>::new();
    for (path, bytes) in [("index.html", index), ("assets/app.js", script)] {
        fs::write(root.join(path), bytes).unwrap();
        files.insert(
            path.into(),
            json!({"sha256": hex::encode(Sha256::digest(bytes)), "bytes": bytes.len()}),
        );
    }
    let manifest = json!({"schema_version": 1, "api_version": "dashboard-read-1", "files": files});
    fs::write(
        root.join("dashboard-manifest.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
}
