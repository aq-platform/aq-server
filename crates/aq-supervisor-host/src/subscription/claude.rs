//! Claude session broker configuration.
use anyhow::{Context, Result};
use serde_json::json;
use std::path::Path;
const PATH: &str = "/usr/local/bin:/usr/bin:/bin";
pub(crate) fn broker_config(
    home: &Path,
    credential: &Path,
    origin: &str,
    actions: &Path,
) -> Result<String> {
    // Claude supplies its own environment to stdio MCP subprocesses. Start
    // the AQ client with an explicit environment so its broker and its git
    // operations never inherit the provider login.
    let binding = |key: &str, path: &Path| -> Result<String> {
        Ok(format!(
            "{key}={}",
            path.to_str().context("broker path UTF8")?
        ))
    };
    let args = [
        "-i".into(),
        binding("HOME", home)?,
        format!("PATH={PATH}"),
        binding("AQ_SUPERVISOR_CREDENTIAL_FILE", credential)?,
        format!("AQ_SUPERVISOR_ORIGIN={origin}"),
        binding("AQ_SUPERVISOR_ACTIONS_FILE", actions)?,
        "/usr/local/bin/aq-supervisor-host".into(),
        "mcp".into(),
    ];
    Ok(json!({"mcpServers": {"aq": {"command": "/usr/bin/env", "args": args}}}).to_string())
}
