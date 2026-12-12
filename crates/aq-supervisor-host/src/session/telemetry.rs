//! Persist controller observations and the metadata subset of native transcripts.
mod native;

use super::{Controller, State, context};
use anyhow::Result;
use aq_supervisor_control::telemetry::{Event, append};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};
use uuid::Uuid;

// Telemetry should make bounded progress without holding up delivery on a
// contended database. Transcript captures retry from their committed cursor.
const WRITE_BUDGET: Duration = Duration::from_millis(250);

pub(super) fn elapsed(now: u64, since: Instant) -> u64 {
    now.saturating_add(since.elapsed().as_millis().min(u128::from(u64::MAX)) as u64)
}

pub(super) struct Transcript {
    instance: Uuid,
    path: PathBuf,
    cli: Uuid,
    cursor: native::Cursor,
}

impl Controller {
    pub(super) async fn observe(
        &self,
        state: &State,
        key: String,
        kind: &'static str,
        at_ms: u64,
        detail: Value,
    ) {
        self.observe_events(
            state,
            &[Event {
                key,
                at_ms,
                kind,
                detail,
            }],
        )
        .await;
    }

    pub(super) async fn observe_events(&self, state: &State, events: &[Event]) {
        let write = async {
            let mut tx = self.pool.begin().await?;
            append(&mut tx, state.conversation, state.instance, events).await?;
            tx.commit().await
        };
        if !matches!(tokio::time::timeout(WRITE_BUDGET, write).await, Ok(Ok(()))) {
            eprintln!("Supervisor telemetry markers could not be recorded");
        }
    }

    pub(super) async fn lifecycle(
        &self,
        state: &State,
        kind: &'static str,
        now: u64,
        detail: Value,
    ) {
        self.observe(
            state,
            format!("{}:{kind}", state.instance),
            kind,
            now,
            detail,
        )
        .await;
    }

    pub(super) async fn capture_transcript(&mut self, state: &State) {
        let result = tokio::time::timeout(WRITE_BUDGET, self.capture(state)).await;
        let failed = !matches!(result, Ok(Ok(())));
        if failed && !self.transcript_failed {
            eprintln!("Supervisor transcript telemetry could not be recorded; retrying");
        }
        self.transcript_failed = failed;
    }

    async fn capture(&mut self, state: &State) -> Result<()> {
        let claude = state.profile["harness"] == "claude";
        let uid = self.identity.run_as;
        if self
            .transcript
            .as_ref()
            .is_none_or(|source| source.instance != state.instance)
        {
            let home = self.home(state);
            let source = if claude {
                context::transcript(&home, true, &state.cli_id, uid)?
                    .map(|path| (path, state.cli_id.clone()))
            } else {
                context::latest_codex_transcript(&home, uid)?
            };
            let Some((path, cli)) = source else {
                return Ok(());
            };
            let cli = Uuid::parse_str(&cli)?;
            let cursor = sqlx::query_scalar::<_, sqlx::types::Json<native::Cursor>>(
                "SELECT parser FROM supervisor_transcript_cursor WHERE conversation_id=$1 AND cli_session_id=$2",
            )
            .bind(state.conversation)
            .bind(cli)
            .fetch_optional(&self.pool)
            .await?
            .map(|saved| saved.0)
            .unwrap_or_default();
            self.transcript = Some(Transcript {
                instance: state.instance,
                path,
                cli,
                cursor,
            });
        }
        let source = self.transcript.as_mut().expect("transcript selected");
        let context::Native::File(file) = context::open_native(&source.path, uid)? else {
            self.transcript = None;
            return Ok(());
        };
        let Some((cursor, events)) = source.cursor.read(file, source.cli, claude)? else {
            return Ok(());
        };
        let mut tx = self.pool.begin().await?;
        append(&mut tx, state.conversation, state.instance, &events).await?;
        sqlx::query(
            "INSERT INTO supervisor_transcript_cursor(conversation_id,cli_session_id,parser)
             VALUES($1,$2,$3) ON CONFLICT(conversation_id) DO UPDATE
             SET cli_session_id=EXCLUDED.cli_session_id,parser=EXCLUDED.parser",
        )
        .bind(state.conversation)
        .bind(source.cli)
        .bind(sqlx::types::Json(&cursor))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        source.cursor = cursor;
        Ok(())
    }

    pub(super) async fn observe_idle(&self, state: &State, marker: &str, now: u64) {
        let source = self
            .transcript
            .as_ref()
            .filter(|source| source.instance == state.instance);
        self.observe(
            state,
            format!("{}:idle:{marker}", state.instance),
            "idle_observed",
            now,
            json!({"cli_session_id":source.map(|s| s.cli),
                   "turn_id":source.and_then(|s| s.cursor.turn_id())}),
        )
        .await;
    }
}
