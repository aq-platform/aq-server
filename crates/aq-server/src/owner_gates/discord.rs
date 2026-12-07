use super::*;
use aq_notifications::discord_inbound::{Binding, Bot, Config, Event, Input};
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tracing::{instrument::WithSubscriber, subscriber::NoSubscriber};

const PROMPTS_INTERVAL: Duration = Duration::from_secs(5);

async fn mapped_owner(tx: &mut Transaction<'_, Postgres>, config: &Config) -> Result<User> {
    let owner = current_owner(tx, config.binding.owner_id).await?;
    if owner.issuer.as_deref() != Some(config.owner_issuer.as_str())
        || owner.subject.as_deref() != Some(config.owner_subject.as_str())
    {
        return Err(denied());
    }
    Ok(owner)
}

fn custom_id(decision: Uuid, revision: i64, code: &str) -> String {
    format!("aq-gate/{decision}/{revision}/{code}")
}

fn button(custom_id: &str) -> Option<(Uuid, i64, &str)> {
    let mut fields = custom_id.strip_prefix("aq-gate/")?.split('/');
    let text = fields.next()?;
    let decision: Uuid = text.parse().ok()?;
    if decision.is_nil() || decision.to_string() != text {
        return None;
    }
    let text = fields.next()?;
    let revision: i64 = text.parse().ok()?;
    if revision < 1 || revision.to_string() != text {
        return None;
    }
    let code = fields.next()?;
    let valid = (1..=16).contains(&code.len())
        && code
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    (valid && fields.next().is_none()).then_some((decision, revision, code))
}

async fn dispatch(state: &AppState, config: &Config, event: &Event) -> Result<Receipt> {
    let mut tx = state.store.pool.begin().await.map_err(crate::error::db)?;
    let owner = mapped_owner(&mut tx, config).await?;
    let b = &config.binding;
    let (decision, revision, kind): (Uuid, i64, String) = sqlx::query_as(
        "SELECT decision_id,revision,subject_kind FROM owner_gate_discord_prompts
         WHERE message_id=$1 AND owner_id=$2 AND discord_user=$3 AND guild_id=$4 AND channel_id=$5",
    )
    .bind(&event.prompt)
    .bind(owner.id)
    .bind(&b.user_id)
    .bind(&b.guild_id)
    .bind(&b.channel_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(crate::error::db)?
    .ok_or_else(not_found)?;
    let kind = Kind::parse(&kind).ok_or(AppError::Internal)?;
    if maintenance(state) {
        return Err(AppError::Maintenance(
            "Discord decisions are paused for maintenance".into(),
        ));
    }
    let (source, revision, answer) = match &event.input {
        Input::Button { custom_id, .. } => {
            let (selected, shown_revision, code) = button(custom_id).ok_or_else(not_found)?;
            if selected != decision || event.channel != b.channel_id {
                return Err(not_found());
            }
            ("discord_button", shown_revision, Answer::Button(code))
        }
        Input::Text(text) => ("discord_reply", revision, Answer::Text(text)),
    };
    let reply = Reply {
        source,
        event: &event.id,
        kind,
        decision,
        revision,
        origin: json!({
            "discord_user":b.user_id,"guild_id":b.guild_id,"channel_id":event.channel,
            "prompt_channel_id":b.channel_id,"prompt_message_id":event.prompt
        }),
        answer,
    };
    let receipt = apply(
        state,
        &mut tx,
        &owner,
        reply,
        (state.clock)().timestamp_millis(),
    )
    .await?;
    tx.commit().await.map_err(crate::error::db)?;
    Ok(receipt.committed(state).await)
}

/// One prompt to send: the open decision's revision, its own buttons and text.
struct Outgoing {
    decision: Uuid,
    revision: i64,
    kind: Kind,
    project: Uuid,
    content: String,
    items: Vec<Item>,
}

impl Outgoing {
    /// One button per choice, each naming this decision revision.
    fn components(&self) -> Value {
        let buttons: Vec<Value> = self
            .items
            .iter()
            .enumerate()
            .map(|(index, item)| {
                let mut label = item.label.clone();
                if label.encode_utf16().count() > 80 {
                    label = format!("{}. ", index + 1);
                    let mut units = label.len();
                    for ch in item.label.chars() {
                        units += ch.len_utf16();
                        if units > 79 {
                            break;
                        }
                        label.push(ch);
                    }
                    label.push('…');
                }
                json!({
                    "type":2,"style":2,"label":label,
                    "custom_id":custom_id(self.decision, self.revision, &item.code)
                })
            })
            .collect();
        // Discord takes at most five buttons in one action row.
        let rows: Vec<Value> = buttons
            .chunks(5)
            .map(|row| json!({"type":1,"components":row}))
            .collect();
        json!(rows)
    }

    /// Discord's 25-character idempotency nonce for this decision revision.
    fn nonce(&self) -> String {
        let digest = Sha256::digest(format!("{}/{}", self.decision, self.revision));
        hex::encode(digest)[..25].to_owned()
    }
}

/// The open decision without a prompt for this binding that failed least
/// often, oldest first. A prompt that keeps failing cannot hold up the rest.
async fn pending(state: &AppState, config: &Config) -> Result<Option<Outgoing>> {
    let mut tx = state.store.pool.begin().await.map_err(crate::error::db)?;
    let owner = mapped_owner(&mut tx, config).await?;
    let b = &config.binding;
    let startup: Option<(Uuid, i64, i64)> = sqlx::query_as(
        "SELECT d.id,COALESCE(f.failures,0),d.created_at_ms FROM owner_gate_decisions d
         JOIN task_offer_refusals r ON r.owner_gate_decision=d.id
         JOIN project_execution_bindings p ON p.project_id=d.project_id
            AND p.revision=d.project_revision AND p.binding @> '{\"enabled\":true}'
         LEFT JOIN owner_decision_prompt_failures f ON f.decision_id=d.id AND f.revision=$5
         WHERE NOT EXISTS(SELECT 1 FROM owner_gate_replies a WHERE a.decision_id=d.id
           AND a.disposition IN ('released','kept'))
         AND NOT EXISTS(SELECT 1 FROM owner_gate_discord_prompts m WHERE m.decision_id=d.id
           AND m.revision=$5 AND m.owner_id=$1 AND m.discord_user=$2 AND m.guild_id=$3 AND m.channel_id=$4)
         ORDER BY 2,d.created_at_ms,d.id LIMIT 1",
    )
    .bind(owner.id)
    .bind(&b.user_id)
    .bind(&b.guild_id)
    .bind(&b.channel_id)
    .bind(REVISION)
    .fetch_optional(&mut *tx)
    .await
    .map_err(crate::error::db)?;
    let question: Option<(Uuid, i64, i64, i64)> = sqlx::query_as(
        "SELECT e.decision_id,e.revision,COALESCE(f.failures,0),e.created_at_ms
         FROM owner_decision_escalations e
         JOIN question_decisions q ON q.decision_id=e.decision_id AND q.state='pending'
            AND q.decision_revision=e.revision AND q.project_id=e.project_id AND q.expires_at_ms>$5
         JOIN project_execution_bindings p ON p.project_id=e.project_id
            AND p.binding @> '{\"enabled\":true}'
         LEFT JOIN owner_decision_prompt_failures f ON f.decision_id=e.decision_id AND f.revision=e.revision
         WHERE e.subject_kind='question'
         AND NOT EXISTS(SELECT 1 FROM owner_gate_discord_prompts m WHERE m.decision_id=e.decision_id
           AND m.revision=e.revision AND m.owner_id=$1 AND m.discord_user=$2 AND m.guild_id=$3 AND m.channel_id=$4)
         ORDER BY 3,e.created_at_ms,e.decision_id LIMIT 1",
    )
    .bind(owner.id)
    .bind(&b.user_id)
    .bind(&b.guild_id)
    .bind(&b.channel_id)
    .bind((state.clock)().timestamp_millis())
    .fetch_optional(&mut *tx)
    .await
    .map_err(crate::error::db)?;
    let startup_first = match (startup, question) {
        (None, None) => return Ok(None),
        (Some(_), None) => true,
        (None, Some(_)) => false,
        (Some((_, sf, st)), Some((_, _, qf, qt))) => (sf, st) <= (qf, qt),
    };
    let outgoing = if startup_first {
        let (id, _, _) = startup.ok_or(AppError::Internal)?;
        let decision: Decision = sqlx::query_as("SELECT * FROM owner_gate_decisions WHERE id=$1")
            .bind(id)
            .fetch_one(&mut *tx)
            .await
            .map_err(crate::error::db)?;
        let content = escalated_content(&mut tx, id, REVISION)
            .await?
            .unwrap_or_else(|| {
                format!(
                    "{} Use a button or reply to this message with “go ahead” or “keep blocked”.",
                    decision.description()
                )
            });
        Outgoing {
            decision: id,
            revision: REVISION,
            kind: Kind::Startup,
            project: decision.project_id,
            content,
            items: choices::startup(),
        }
    } else {
        let (id, revision, _, _) = question.ok_or(AppError::Internal)?;
        let (project, choices, content): (Uuid, Value, String) = sqlx::query_as(
            "SELECT project_id,choices,content FROM owner_decision_escalations
             WHERE decision_id=$1 AND revision=$2",
        )
        .bind(id)
        .bind(revision)
        .fetch_one(&mut *tx)
        .await
        .map_err(crate::error::db)?;
        let choices: Vec<String> =
            serde_json::from_value(choices).map_err(|_| AppError::Internal)?;
        Outgoing {
            decision: id,
            revision,
            kind: Kind::Question,
            project,
            content,
            items: choices::creator(&choices),
        }
    };
    Ok(Some(outgoing))
}

async fn escalated_content(
    tx: &mut Transaction<'_, Postgres>,
    decision: Uuid,
    revision: i64,
) -> Result<Option<String>> {
    sqlx::query_scalar(
        "SELECT content FROM owner_decision_escalations WHERE decision_id=$1 AND revision=$2",
    )
    .bind(decision)
    .bind(revision)
    .fetch_optional(&mut **tx)
    .await
    .map_err(crate::error::db)
}

async fn publish(state: &AppState, config: &Config, bot: &Bot) -> Result<()> {
    let Some(outgoing) = pending(state, config).await? else {
        return Ok(());
    };
    let sent = bot
        .prompt(&outgoing.nonce(), &outgoing.content, outgoing.components())
        .with_subscriber(NoSubscriber::default())
        .await;
    match sent {
        Ok(prompt) => record_prompt(state, &config.binding, &outgoing, &prompt).await,
        Err(_) => {
            record_failure(state, &outgoing).await?;
            Err(AppError::IdentityUnavailable(
                "Discord decision prompt deferred".into(),
            ))
        }
    }
}

/// The Discord receipt of a prompt, recorded once. Replies resolve through it
/// to this decision revision.
async fn record_prompt(
    state: &AppState,
    b: &Binding,
    outgoing: &Outgoing,
    prompt: &str,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO owner_gate_discord_prompts
            (message_id,decision_id,revision,owner_id,discord_user,guild_id,channel_id,subject_kind)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8) ON CONFLICT DO NOTHING",
    )
    .bind(prompt)
    .bind(outgoing.decision)
    .bind(outgoing.revision)
    .bind(b.owner_id)
    .bind(&b.user_id)
    .bind(&b.guild_id)
    .bind(&b.channel_id)
    .bind(outgoing.kind.as_str())
    .execute(&state.store.pool)
    .await
    .map_err(crate::error::db)?;
    Ok(())
}

/// Counts an unsuccessful prompt delivery. The first one tells the global
/// supervisor, so it can reach the owner another way.
async fn record_failure(state: &AppState, outgoing: &Outgoing) -> Result<()> {
    let now = (state.clock)().timestamp_millis();
    let mut tx = state.store.pool.begin().await.map_err(crate::error::db)?;
    let failures: i64 = sqlx::query_scalar(
        "INSERT INTO owner_decision_prompt_failures
            (decision_id,revision,failures,first_failed_at_ms,last_failed_at_ms)
         VALUES($1,$2,1,$3,$3)
         ON CONFLICT (decision_id,revision) DO UPDATE SET
            failures=owner_decision_prompt_failures.failures+1,last_failed_at_ms=$3
         RETURNING failures",
    )
    .bind(outgoing.decision)
    .bind(outgoing.revision)
    .bind(now)
    .fetch_one(&mut *tx)
    .await
    .map_err(crate::error::db)?;
    if failures == 1 {
        let message = format!(
            "Discord did not accept the owner prompt for {} decision {} revision {} in project {}. AQ keeps retrying. Follow up with the owner: {}",
            outgoing.kind.as_str(),
            outgoing.decision,
            outgoing.revision,
            outgoing.project,
            escalation::link(state, outgoing.decision)
        );
        system_message_in(&mut tx, None, &message, now as u64).await?;
    }
    tx.commit().await.map_err(crate::error::db)
}

async fn respond(state: &AppState, config: &Config, bot: &Bot, event: &Event) {
    let result =
        tokio::time::timeout(Duration::from_millis(2000), dispatch(state, config, event)).await;
    let text = match result {
        Ok(Ok(receipt)) => receipt.acknowledgment,
        Ok(Err(AppError::NotFound(_) | AppError::Forbidden(_))) => return,
        Ok(Err(AppError::Maintenance(_))) => {
            "AQ is in maintenance. Reply again when it returns.".into()
        }
        Ok(Err(AppError::Conflict(_))) => {
            "That reply ID was already used for a different decision reply.".into()
        }
        _ => {
            tracing::warn!("Discord decision reply was not confirmed");
            return;
        }
    };
    if bot
        .acknowledge(event, &text)
        .with_subscriber(NoSubscriber::default())
        .await
        .is_err()
    {
        tracing::warn!("Discord decision acknowledgment was not confirmed");
    }
}

fn maintenance(state: &AppState) -> bool {
    crate::updates::spool_dir(state)
        .is_some_and(|path| crate::updates::marker_present(&path.join("status/maintenance")))
}

async fn publish_pending(state: &AppState, config: &Config, bot: &Bot) {
    let mut timer = tokio::time::interval(PROMPTS_INTERVAL);
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        timer.tick().await;
        if !maintenance(state) && publish(state, config, bot).await.is_err() {
            tracing::warn!("Discord decision publish deferred");
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
    }
}

async fn consume(state: &AppState, config: &Config, bot: &Bot, mut events: mpsc::Receiver<Event>) {
    while let Some(event) = events.recv().await {
        respond(state, config, bot, &event).await;
    }
}

pub(crate) async fn run(state: AppState, mut shutdown: watch::Receiver<bool>) {
    let Some(config) = state.config.discord_decisions.clone() else {
        return;
    };
    let Ok(bot) = Bot::new(config.clone()) else {
        tracing::warn!("Discord decision client unavailable");
        return;
    };
    let (send, receive) = mpsc::channel(32);
    // WebSocket trace output includes full Identify and interaction frames.
    // The REST callback URL can carry a token as well.
    tokio::select! {
        _ = shutdown.wait_for(|stop| *stop) => {}
        _ = bot.gateway(send).with_subscriber(NoSubscriber::default()) => tracing::warn!("Discord decision gateway stopped"),
        _ = publish_pending(&state, &config, &bot) => {}
        _ = consume(&state, &config, &bot, receive) => {}
    }
}

#[cfg(feature = "test-support")]
pub async fn fixture_prompt(state: &AppState, decision: Uuid, message: &str) {
    let config = state
        .config
        .discord_decisions
        .as_ref()
        .expect("fixture Discord configuration");
    let startup: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM owner_gate_decisions WHERE id=$1)")
            .bind(decision)
            .fetch_one(&state.store.pool)
            .await
            .unwrap();
    let (kind, revision) = if startup {
        (Kind::Startup, REVISION)
    } else {
        let revision: i64 = sqlx::query_scalar(
            "SELECT max(revision) FROM owner_decision_escalations WHERE decision_id=$1",
        )
        .bind(decision)
        .fetch_one(&state.store.pool)
        .await
        .unwrap();
        (Kind::Question, revision)
    };
    let outgoing = Outgoing {
        decision,
        revision,
        kind,
        project: Uuid::nil(),
        content: String::new(),
        items: Vec::new(),
    };
    record_prompt(state, &config.binding, &outgoing, message)
        .await
        .unwrap();
}

/// The publisher's next prompt as Discord would receive it. `sent` is the
/// message ID Discord answered, or `None` when Discord refused the prompt.
#[cfg(feature = "test-support")]
pub async fn fixture_publish(state: &AppState, sent: Option<&str>) -> Result<Option<Value>> {
    let config = state
        .config
        .discord_decisions
        .as_ref()
        .expect("fixture Discord configuration");
    let Some(outgoing) = pending(state, config).await? else {
        return Ok(None);
    };
    let view = json!({
        "decision_id":outgoing.decision,"revision":outgoing.revision,"kind":outgoing.kind.as_str(),
        "content":outgoing.content,"components":outgoing.components(),"nonce":outgoing.nonce()
    });
    match sent {
        Some(message) => record_prompt(state, &config.binding, &outgoing, message).await?,
        None => record_failure(state, &outgoing).await?,
    }
    Ok(Some(view))
}

#[cfg(feature = "test-support")]
pub async fn fixture_dispatch(state: &AppState, name: &str, data: &Value) -> Result<Option<Value>> {
    let config = state
        .config
        .discord_decisions
        .as_ref()
        .expect("fixture Discord configuration");
    let Some(event) = Event::from_dispatch(&config.binding, name, data) else {
        return Ok(None);
    };
    match dispatch(state, config, &event).await {
        Ok(receipt) => Ok(Some(json!(receipt))),
        Err(AppError::NotFound(_)) => Ok(None),
        Err(error) => Err(error),
    }
}
