//! Owner login uploads read the provider CLI file on the caller's machine.
use crate::{
    Ctx, Result, error,
    surface::{self, Invocation},
};
use clap::Subcommand;
use serde_json::json;
use std::path::PathBuf;
use uuid::Uuid;

#[derive(Subcommand)]
pub enum Provider {
    #[command(subcommand)]
    Login(Login),
    #[command(external_subcommand)]
    Other(Vec<String>),
}
#[derive(Subcommand)]
pub enum Login {
    /// Upload the file written by the provider's own CLI.
    Import {
        provider: String,
        #[arg(long)]
        file: PathBuf,
        /// Select an account when this provider has several records.
        #[arg(long)]
        record_id: Option<Uuid>,
        /// Repeat this ID with the same file to retry safely.
        #[arg(long)]
        operation_id: Option<Uuid>,
    },
}
pub async fn run(ctx: &Ctx, command: &Provider) -> Result<serde_json::Value> {
    let Provider::Login(Login::Import {
        provider,
        file,
        record_id,
        operation_id,
    }) = command
    else {
        let Provider::Other(rest) = command else {
            unreachable!()
        };
        let tokens = std::iter::once("provider".to_owned())
            .chain(rest.iter().cloned())
            .collect::<Vec<_>>();
        return surface::external(ctx, &tokens).await;
    };
    let bad = || {
        error(
            "invalid_arguments",
            "Expected a regular UTF-8 login file of 1..=65536 bytes",
        )
    };
    let bytes = crate::actions::payload_bytes(file, bad)?;
    if bytes.is_empty() {
        return Err(bad());
    }
    let login = String::from_utf8(bytes).map_err(|_| bad())?;
    let id = operation_id.unwrap_or_else(Uuid::new_v4);
    let mut params = json!({"operation_id": id, "provider": provider, "login": login});
    if let Some(record) = record_id {
        params["record_id"] = json!(record);
    }
    let mut invocation =
        Invocation::read("provider.login.import", params.as_object().unwrap().clone());
    invocation.operation_id = Some(id);
    invocation.request.insert("operation_id".into(), json!(id));
    surface::invoke(ctx, &invocation).await
}
