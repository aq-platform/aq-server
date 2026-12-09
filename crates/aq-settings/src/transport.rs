//! Settings REST request and refusal shapes shared by both listeners.
use crate::{Backend, Error, List, Service, Set};
use aq_agent_grants::Refusal;
use axum::{
    Json,
    http::{Method, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

pub const LIST: &str = "settings.list";
pub const GET: &str = "settings.get";
pub const SET: &str = "settings.set";

pub fn is_settings(name: &str) -> bool {
    matches!(name, LIST | GET | SET)
}

pub fn command(method: &Method, uri: &Uri) -> &'static str {
    if method == Method::PUT {
        SET
    } else if uri.path().ends_with("/list") {
        LIST
    } else {
        GET
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Get {
    pub key: String,
    pub after: Option<i64>,
}

pub enum Request {
    List(List),
    Get(Get),
    Set(Set),
}

impl Request {
    pub fn parse(command: &str, uri: &Uri, body: &[u8]) -> Result<Self, Error> {
        let query = uri.query().unwrap_or_default();
        let invalid_query = |_| Error::Request("Invalid settings query parameters.");
        match command {
            LIST => serde_urlencoded::from_str(query)
                .map(Self::List)
                .map_err(invalid_query),
            GET => serde_urlencoded::from_str(query)
                .map(Self::Get)
                .map_err(invalid_query),
            SET => serde_json::from_slice(body).map(Self::Set).map_err(|_| {
                Error::Request("Supply key, value, expected_revision and operation_id.")
            }),
            _ => unreachable!("settings command"),
        }
    }

    pub fn operation_id(&self) -> Option<Uuid> {
        match self {
            Self::Set(set) => Some(set.operation_id),
            _ => None,
        }
    }

    pub async fn run<B: Backend>(
        &self,
        service: &Service<'_, B>,
        actor: crate::Actor,
        now_ms: i64,
    ) -> Result<Value, Error> {
        match self {
            Self::List(query) => service.list(actor.caller, query).await,
            Self::Get(query) => service.get(actor.caller, &query.key, query.after).await,
            Self::Set(set) => Ok(serde_json::to_value(service.set(actor, set, now_ms).await?)
                .expect("settings receipt serializes")),
        }
    }
}

pub fn respond(refusal: Refusal, details: Value) -> Response {
    let status = StatusCode::from_u16(refusal.code.status()).expect("refusal status");
    let mut body = refusal.body();
    if let (Some(body), Value::Object(details)) = (body.as_object_mut(), details) {
        body.extend(details);
    }
    (status, [("Cache-Control", "no-store")], Json(body)).into_response()
}
