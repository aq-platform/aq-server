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

fn custom_id(decision: Uuid, choice: Choice) -> String {
    format!("aq-gate/{decision}/{REVISION}/{}", choice.code())
}

fn button(custom_id: &str) -> Option<(Uuid, i64, Choice)> {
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
    let option = fields.next()?;
    let choice = Choice::ALL
        .into_iter()
        .find(|choice| choice.code() == option)?;
    fields
        .next()
        .is_none()
        .then_some((decision, revision, choice))
}

async fn dispatch(state: &AppState, config: &Config, event: &Event) -> Result<Receipt> {
    let mut tx = state.store.pool.begin().await.map_err(crate::error::db)?;
    let owner = mapped_owner(&mut tx, config).await?;
    let b = &config.binding;
    let (decision, revision): (Uuid, i64) = sqlx::query_as(
        "SELECT decision_id,revision FROM owner_gate_discord_prompts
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
    if maintenance(state) {
        return Err(AppError::Maintenance(
            "Discord decisions are paused for maintenance".into(),
        ));
    }
    let (source, revision, answer) = match &event.input {
        Input::Button { custom_id, .. } => {
            let (selected, shown_revision, choice) = button(custom_id).ok_or_else(not_found)?;
            if selected != decision || event.channel != b.channel_id {
                return Err(not_found());
            }
            ("discord_button", shown_revision, Answer::Button(choice))
        }
        Input::Text(text) => ("discord_reply", revision, Answer::Text(text)),
    };
    let reply = Reply {
        source,
        event: &event.id,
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
    Ok(receipt)
}

async fn pending(state: &AppState, config: &Config) -> Result<Option<Decision>> {
    let mut tx = state.store.pool.begin().await.map_err(crate::error::db)?;
    let owner = mapped_owner(&mut tx, config).await?;
    let b = &config.binding;
    sqlx::query_as(
        "SELECT d.* FROM owner_gate_decisions d
         JOIN task_offer_refusals r ON r.owner_gate_decision=d.id
         JOIN project_execution_bindings p ON p.project_id=d.project_id
            AND p.revision=d.project_revision AND p.binding @> '{\"enabled\":true}'
         WHERE NOT EXISTS(SELECT 1 FROM owner_gate_replies a WHERE a.decision_id=d.id
           AND a.disposition IN ('released','kept'))
         AND NOT EXISTS(SELECT 1 FROM owner_gate_discord_prompts m WHERE m.decision_id=d.id
           AND m.owner_id=$1 AND m.discord_user=$2 AND m.guild_id=$3 AND m.channel_id=$4)
         ORDER BY d.created_at_ms,d.id LIMIT 1",
    )
    .bind(owner.id)
    .bind(&b.user_id)
    .bind(&b.guild_id)
    .bind(&b.channel_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(crate::error::db)
}

async fn publish(state: &AppState, config: &Config, bot: &Bot) -> Result<()> {
    let Some(decision) = pending(state, config).await? else {
        return Ok(());
    };
    let buttons = Choice::ALL.map(|choice| {
        json!({
            "type":2,"style":2,"label":choice.label(),"custom_id":custom_id(decision.id, choice)
        })
    });
    let content = format!(
        "{} Use a button or reply to this message with “go ahead” or “keep blocked”.",
        decision.description()
    );
    let nonce = decision.id.simple().to_string();
    let prompt = bot
        .prompt(
            &nonce[..25],
            &content,
            json!([{"type":1,"components":buttons}]),
        )
        .with_subscriber(NoSubscriber::default())
        .await
        .map_err(|_| AppError::IdentityUnavailable("Discord decision prompt deferred".into()))?;
    record_prompt(state, &config.binding, decision.id, &prompt).await
}

async fn record_prompt(state: &AppState, b: &Binding, decision: Uuid, prompt: &str) -> Result<()> {
    sqlx::query(
        "INSERT INTO owner_gate_discord_prompts
            (message_id,decision_id,revision,owner_id,discord_user,guild_id,channel_id)
         VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT DO NOTHING",
    )
    .bind(prompt)
    .bind(decision)
    .bind(REVISION)
    .bind(b.owner_id)
    .bind(&b.user_id)
    .bind(&b.guild_id)
    .bind(&b.channel_id)
    .execute(&state.store.pool)
    .await
    .map_err(crate::error::db)?;
    Ok(())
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
    record_prompt(state, &config.binding, decision, message)
        .await
        .unwrap();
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
