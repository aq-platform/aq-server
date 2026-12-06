//! The Discord v10 bot transport. Only the configured owner and guild are
//! forwarded to AQ. AQ still verifies the channel, prompt and decision.
mod gateway;

use crate::config::{open_secret, read_secret};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::mpsc;
use uuid::Uuid;

const API: &str = "https://discord.com/api/v10";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Binding {
    pub owner_id: Uuid,
    pub guild_id: String,
    pub channel_id: String,
    pub user_id: String,
}

pub struct Config {
    pub binding: Binding,
    pub owner_issuer: String,
    pub owner_subject: String,
    token: String,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiscordDecisionConfig")
            .finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    owner_id: Uuid,
    owner_issuer: String,
    owner_subject: String,
    guild_id: String,
    channel_id: String,
    user_id: String,
    token_file: PathBuf,
}

impl FileConfig {
    fn load(self) -> Result<Arc<Config>, &'static str> {
        if self.owner_id.is_nil()
            || [&self.owner_issuer, &self.owner_subject]
                .iter()
                .any(|s| s.trim().is_empty() || s.len() > 512 || s.chars().any(char::is_control))
            || [&self.guild_id, &self.channel_id, &self.user_id]
                .iter()
                .any(|s| !snowflake(s))
            || !self.token_file.is_absolute()
        {
            return Err("invalid Discord owner mapping");
        }
        let token = read_secret(
            open_secret(&self.token_file).map_err(|_| "cannot open protected Discord bot token")?,
        )?;
        let token = token.trim().to_owned();
        if !opaque_token(&token) {
            return Err("invalid protected Discord bot token");
        }
        Ok(Arc::new(Config {
            binding: Binding {
                owner_id: self.owner_id,
                guild_id: self.guild_id,
                channel_id: self.channel_id,
                user_id: self.user_id,
            },
            owner_issuer: self.owner_issuer,
            owner_subject: self.owner_subject,
            token,
        }))
    }
}

pub fn deserialize<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Arc<Config>>, D::Error> {
    Option::<FileConfig>::deserialize(d)?
        .map(FileConfig::load)
        .transpose()
        .map_err(serde::de::Error::custom)
}

fn snowflake(s: &str) -> bool {
    !s.starts_with('0') && s.bytes().all(|b| b.is_ascii_digit()) && s.parse::<u64>().is_ok()
}

fn id(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| snowflake(s))
}

fn opaque_token(token: &str) -> bool {
    (1..=512).contains(&token.len())
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

pub struct Event {
    pub id: String,
    pub channel: String,
    pub prompt: String,
    pub input: Input,
}

pub enum Input {
    Button {
        custom_id: String,
        response_token: String,
    },
    Text(String),
}

impl Event {
    pub fn from_dispatch(binding: &Binding, name: &str, data: &Value) -> Option<Self> {
        if id(&data["guild_id"])? != binding.guild_id {
            return None;
        }
        let (event, channel) = (id(&data["id"])?, id(&data["channel_id"])?);
        let (prompt, input) = match name {
            "INTERACTION_CREATE"
                if channel == binding.channel_id
                    && id(&data["member"]["user"]["id"])? == binding.user_id
                    && data["member"]["user"]["bot"] != true
                    && data["type"] == 3
                    && data["data"]["component_type"] == 2 =>
            {
                let custom_id = data["data"]["custom_id"].as_str()?;
                let response_token = data["token"].as_str().filter(|t| opaque_token(t))?;
                if !custom_id.starts_with("aq-gate/") || custom_id.len() > 100 {
                    return None;
                }
                (
                    id(&data["message"]["id"])?,
                    Input::Button {
                        custom_id: custom_id.into(),
                        response_token: response_token.into(),
                    },
                )
            }
            "MESSAGE_CREATE"
                if id(&data["author"]["id"])? == binding.user_id
                    && data["author"]["bot"] != true
                    && data["webhook_id"].is_null() =>
            {
                let content = data["content"].as_str()?.trim();
                if content.is_empty() || content.len() > 2048 || content.contains('\0') {
                    return None;
                }
                let prompt = if channel == binding.channel_id {
                    let reference = &data["message_reference"];
                    if data["type"] != 19
                        || id(&reference["channel_id"])? != binding.channel_id
                        || (!reference["type"].is_null() && reference["type"] != 0)
                        || (!reference["guild_id"].is_null()
                            && id(&reference["guild_id"])? != binding.guild_id)
                    {
                        return None;
                    }
                    id(&reference["message_id"])?
                } else {
                    if data["type"] != 0 && data["type"] != 19 {
                        return None;
                    }
                    // A public thread started from a channel message has the
                    // same ID as its starter. AQ checks that ID in its outbox.
                    channel
                };
                (prompt, Input::Text(content.into()))
            }
            _ => return None,
        };
        Some(Self {
            id: event.into(),
            channel: channel.into(),
            prompt: prompt.into(),
            input,
        })
    }
}

#[derive(Clone)]
pub struct Bot {
    config: Arc<Config>,
    http: reqwest::Client,
    authorization: reqwest::header::HeaderValue,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("Discord bot transport unavailable")]
pub struct Error;

impl Bot {
    pub fn new(config: Arc<Config>) -> Result<Self, Error> {
        let mut authorization =
            reqwest::header::HeaderValue::from_str(&format!("Bot {}", config.token))
                .map_err(|_| Error)?;
        authorization.set_sensitive(true);
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .http1_only()
            .timeout(Duration::from_secs(4))
            .build()
            .map_err(|_| Error)?;
        Ok(Self {
            config,
            http,
            authorization,
        })
    }

    pub async fn gateway(&self, sender: mpsc::Sender<Event>) {
        gateway::run(&self.config, sender).await;
    }

    pub async fn prompt(
        &self,
        nonce: &str,
        content: &str,
        components: Value,
    ) -> Result<String, Error> {
        let channel = &self.config.binding.channel_id;
        let response = self
            .channel_message(
                channel,
                json!({
                    "content":content, "components":components, "nonce":nonce, "enforce_nonce":true,
                    "allowed_mentions":{"parse":[],"replied_user":false}
                }),
            )
            .await?;
        if id(&response["channel_id"]) != Some(channel) {
            return Err(Error);
        }
        id(&response["id"]).map(str::to_owned).ok_or(Error)
    }

    pub async fn acknowledge(&self, event: &Event, content: &str) -> Result<(), Error> {
        match &event.input {
            Input::Button { response_token, .. } => {
                self.http
                    .post(format!(
                        "{API}/interactions/{}/{response_token}/callback",
                        event.id
                    ))
                    .json(&json!({"type":4,"data":{
                        "flags":64,"content":content,"allowed_mentions":{"parse":[]}
                    }}))
                    .send()
                    .await
                    .map_err(|_| Error)?
                    .error_for_status()
                    .map_err(|_| Error)?;
            }
            Input::Text(_) => {
                self.channel_message(
                    &event.channel,
                    json!({
                        "content":content,
                        "nonce":format!("aq-{}", event.id), "enforce_nonce":true,
                        "message_reference":{"message_id":event.id,"channel_id":event.channel},
                        "allowed_mentions":{"parse":[],"replied_user":false}
                    }),
                )
                .await?;
            }
        }
        Ok(())
    }

    async fn channel_message(&self, channel: &str, body: Value) -> Result<Value, Error> {
        let mut response = self
            .http
            .post(format!("{API}/channels/{channel}/messages"))
            .header(reqwest::header::AUTHORIZATION, self.authorization.clone())
            .json(&body)
            .send()
            .await
            .map_err(|_| Error)?
            .error_for_status()
            .map_err(|_| Error)?;
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| Error)? {
            if bytes.len().saturating_add(chunk.len()) > 65536 {
                return Err(Error);
            }
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes).map_err(|_| Error)
    }
}
