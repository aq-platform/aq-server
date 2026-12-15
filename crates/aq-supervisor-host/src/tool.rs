//! A bounded native tool client. Only file paths, never bearer bytes, are in argv.
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::io::{Read, Write};
use zeroize::Zeroizing;
pub fn origin(value: &str) -> Result<reqwest::Url> {
    let url = reqwest::Url::parse(value)?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && url.path() == "/",
        "invalid supervisor machine origin"
    );
    Ok(url)
}
/// The machine origin and the turn's bearer, from the turn environment.
pub(crate) fn machine() -> Result<(reqwest::Url, Zeroizing<Vec<u8>>)> {
    let url = origin(&std::env::var("AQ_SUPERVISOR_ORIGIN")?)?;
    let path = std::path::PathBuf::from(std::env::var("AQ_SUPERVISOR_CREDENTIAL_FILE")?);
    Ok((
        url,
        Zeroizing::new(crate::config::protected_read(&path, 70)?),
    ))
}
pub async fn run(args: &[String]) -> Result<()> {
    let name = args.first().context(
        "usage: aq-supervisor-host tool commands [NAME] | attachment-text ID | NAME < request.json",
    )?;
    let argument = args.get(1).map(String::as_str);
    let mut bytes = Vec::new();
    if !matches!(name.as_str(), "commands" | "attachment-text") {
        std::io::stdin()
            .take(MAX_REQUEST_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
    }
    let (output, succeeded) = execute(name, argument, &bytes).await?;
    serde_json::to_writer(std::io::stdout(), &output)?;
    println!();
    if !succeeded {
        return Err(Refused::of(name, &output).into());
    }
    Ok(())
}

/// AQ answered a tool command with a refusal. Its text names only the
/// command and AQ's refusal code, so `main` may print it: an agent sees
/// `AQ refused task.history: owner_only` instead of a generic failure.
#[derive(Debug, PartialEq, Eq)]
pub struct Refused {
    pub command: String,
    pub code: String,
}

impl Refused {
    /// The refusal code of a command reply (`code`, else `error`), kept only
    /// when it is a short identifier.
    pub fn of(command: &str, reply: &Value) -> Self {
        let code = ["code", "error"]
            .iter()
            .filter_map(|key| reply[*key].as_str())
            .find(|code| {
                !code.is_empty()
                    && code.len() <= 64
                    && code.bytes().all(|b| {
                        b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b)
                    })
            })
            .unwrap_or("unrecognized_refusal");
        Self {
            command: command.to_owned(),
            code: code.to_owned(),
        }
    }
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "AQ refused {}: {}", self.command, self.code)
    }
}

impl std::error::Error for Refused {}

pub(crate) const MAX_REQUEST_BYTES: usize = 131_072;

/// Returns AQ's bounded JSON result and whether AQ accepted the request.
pub(crate) async fn execute(
    name: &str,
    argument: Option<&str>,
    bytes: &[u8],
) -> Result<(Value, bool)> {
    ensure!(
        !matches!(name, "" | "." | "..")
            && name.len() <= 128
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b"._-".contains(&b)),
        "invalid command name"
    );
    let (url, token) = machine()?;
    execute_at(&url, &token, name, argument, bytes).await
}

/// [`execute`] against `url` with the bearer `token`.
pub(crate) async fn execute_at(
    url: &reqwest::Url,
    token: &[u8],
    name: &str,
    argument: Option<&str>,
    bytes: &[u8],
) -> Result<(Value, bool)> {
    let mut bearer =
        reqwest::header::HeaderValue::from_str(&format!("Bearer {}", std::str::from_utf8(token)?))?;
    bearer.set_sensitive(true);
    // A host command may spend 60 seconds running, followed by cleanup.
    // Its reserved operation can take up to two minutes to settle after a restart.
    let timeout_secs = if name == "host.exec" { 125 } else { 60 };
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(timeout_secs))
        .build()?;
    let ToolRequest {
        request,
        bound,
        operation,
        send,
    } = prepare(&client, url, name, argument, bytes)?;
    let response = request
        .header(reqwest::header::AUTHORIZATION, bearer)
        .send()
        .await;
    // A send whose answer is lost may or may not be recorded: say so, with
    // the exact request to resubmit, instead of a bare transport failure.
    if let Some(sent) = &send {
        let answer = match response {
            Ok(r) if uncertain(r.status()) => None,
            Ok(r) => {
                let succeeded = r.status().is_success();
                match bounded_json(r, bound).await {
                    Ok(value) => Some((value, succeeded)),
                    // A refusal is definite even when its text is unreadable.
                    Err(e) if !succeeded => return Err(e),
                    Err(_) => None,
                }
            }
            Err(_) => None,
        };
        return Ok(answer.unwrap_or_else(|| (unknown_outcome(name, sent), false)));
    }
    let response = response.context("supervisor tool transport failed")?;
    let succeeded = response.status().is_success();
    let value = bounded_json(response, bound).await?;
    if succeeded && matches!(name, "task.create" | "task.graph.create") {
        record_action(&value, operation)?;
    }
    let output = if let ("commands", Some(name), true) = (name, argument, succeeded) {
        describe(find_command(&value, name).context("command is not available")?)?
    } else {
        value
    };
    Ok((output, succeeded))
}

pub(crate) async fn bounded_json(mut response: reqwest::Response, bound: u64) -> Result<Value> {
    ensure!(
        response.content_length().is_none_or(|n| n <= bound),
        "tool response byte bound"
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            bytes.len() as u64 + chunk.len() as u64 <= bound,
            "tool response byte bound"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(serde_json::from_slice(&bytes)?)
}

struct ToolRequest {
    request: reqwest::RequestBuilder,
    bound: u64,
    operation: Option<uuid::Uuid>,
    /// For a send, the exact request as sent, kept to resubmit after an
    /// uncertain outcome.
    send: Option<Value>,
}

/// Commands that deliver a message. Each is idempotent under its retained
/// operation_id: resubmitting the exact request never posts twice.
const SENDS: [&str; 2] = ["supervisor.post", "message.send"];

/// An answer that does not say whether AQ recorded the request: a gateway or
/// server failure, or AQ's bounded handler timing out after it may have
/// committed.
fn uncertain(status: reqwest::StatusCode) -> bool {
    status.is_server_error() || status == reqwest::StatusCode::REQUEST_TIMEOUT
}

/// A supervisor.post without an operation_id gets one here, before it is
/// sent, so the request that may need resubmitting has a stable identity.
/// AQ would otherwise draw a fresh one per call and a retry would post twice.
fn retain_identity(name: &str, body: &mut aq_command_registry::CommandRequest) {
    if name == "supervisor.post"
        && body.operation_id.is_none()
        && !body.params.contains_key("operation_id")
    {
        body.operation_id = Some(uuid::Uuid::new_v4());
    }
}

/// The visible state of a send whose outcome is unknown, with the retained
/// request and how to reconcile it
/// (docs/operations/supervisor-send-reconciliation.md).
fn unknown_outcome(name: &str, sent: &Value) -> Value {
    let operation = sent
        .get("operation_id")
        .or_else(|| sent["params"].get("operation_id"))
        .cloned()
        .unwrap_or(Value::Null);
    serde_json::json!({
        "code": "outcome_unknown",
        "command": name,
        "outcome": "unknown",
        "operation_id": operation,
        "message_id": sent["params"].get("message_id").cloned().unwrap_or(Value::Null),
        "request": sent,
        "reconcile": "AQ may or may not have recorded this send. Do not send it again with a new operation_id or message_id. Resubmit this exact request: AQ returns the original receipt if the send was recorded and records it once if not. A conflict means this identity already holds other bytes; inspect that message instead of sending a new one."
    })
}

fn prepare(
    client: &reqwest::Client,
    url: &reqwest::Url,
    name: &str,
    argument: Option<&str>,
    bytes: &[u8],
) -> Result<ToolRequest> {
    let mut operation = None;
    let mut send = None;
    // Owner attachment contents are larger than command responses.
    let mut bound = 2097152;
    let request = if name == "commands" {
        client.get(url.join("api/v1/commands")?)
    } else if name == "attachment-text" {
        let id: uuid::Uuid = argument
            .context("usage: aq-supervisor-host tool attachment-text ID")?
            .parse()
            .context("attachment ID is not a UUID")?;
        bound = aq_supervisor_control::delivery::MAX_DELIVERY_BYTES as u64;
        client.get(url.join(&format!("v1/supervisor/conversation/attachments/{id}/text"))?)
    } else {
        ensure!(bytes.len() <= MAX_REQUEST_BYTES, "tool request byte bound");
        let mut body: aq_command_registry::CommandRequest = if bytes.is_empty() {
            Default::default()
        } else {
            serde_json::from_slice(bytes)?
        };
        if SENDS.contains(&name) {
            retain_identity(name, &mut body);
            send = Some(serde_json::to_value(&body)?);
        }
        operation = body.operation_id;
        client
            .post(url.join(&format!("api/v1/commands/{name}"))?)
            .json(&body)
    };
    Ok(ToolRequest {
        request,
        bound,
        operation,
        send,
    })
}

fn record_action(value: &Value, operation: Option<uuid::Uuid>) -> Result<()> {
    if value["data"]["disposition"] != "confirmed" {
        return Ok(());
    }
    let Some(id) = operation else {
        return Ok(());
    };
    let Ok(path) = std::env::var("AQ_SUPERVISOR_ACTIONS_FILE") else {
        return Ok(());
    };
    use std::os::unix::fs::OpenOptionsExt;
    let mut out = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(path)?;
    ensure!(out.metadata()?.len() < 4096, "action receipt bound");
    writeln!(out, "{id}")?;
    Ok(())
}
fn find_command<'a>(value: &'a Value, name: &str) -> Option<&'a Value> {
    if value["name"] == name {
        return Some(value);
    }
    match value {
        Value::Array(items) => items.iter().find_map(|v| find_command(v, name)),
        Value::Object(fields) => fields.values().find_map(|v| find_command(v, name)),
        _ => None,
    }
}

/// Discovery lists names, not input schemas. Supply the actual typed payload
/// and outer command envelope so native callers never have to guess fields.
fn describe(command: &Value) -> Result<Value> {
    let name = command["name"].as_str().context("command name")?;
    let protocol: Value =
        serde_json::from_str(include_str!("../../../protocol/commands/v1/schema.json"))?;
    let mut request = protocol["$defs"]["CommandRequest"].clone();
    let spec = aq_server::commands::registry()
        .get(name)
        .context("installed command schema")?;
    let route = spec
        .route(aq_command_registry::Principal::Supervisor)
        .context("installed supervisor command route")?;
    let instructions = if route.body == aq_command_registry::Body::Action {
        describe_action(&mut request, name)?
    } else {
        let catalog = aq_server::commands::document();
        let entry = find_command(&catalog, name).context("installed command schema")?;
        request["properties"]["params"] =
            entry["principals"]["supervisor"]["params_schema"].clone();
        let mut text = String::from(
            "Submit one CommandRequest JSON object on stdin. Use the params schema for this command.",
        );
        if SENDS.contains(&name) {
            text.push_str(" If the answer is outcome_unknown, resubmit its exact request (same operation_id and message_id); never send it again under new identities.");
        }
        text
    };
    let mut help =
        serde_json::json!({"command":command,"request_schema":request,"instructions":instructions});
    if name.starts_with("settings.") {
        describe_settings(&mut help, name);
    }
    if let Some(replacement) = spec.replaced_by {
        let mut params = serde_json::json!({});
        let field = if replacement.command == "settings.list" {
            "prefix"
        } else {
            "key"
        };
        params[field] = serde_json::json!(replacement.key);
        let mut example = serde_json::json!({"params":params});
        if replacement.command == "settings.set" {
            example["operation_id"] = serde_json::json!("550e8400-e29b-41d4-a716-446655440001");
            example["params"]["expected_revision"] = serde_json::json!("1");
            example["params"]["value"] = serde_json::json!("<new setting value>");
        }
        help["replaced_by"] =
            serde_json::json!({"command":replacement.command,"key":replacement.key});
        help["replacement_request"] = example;
        help["instructions"] = serde_json::json!(format!(
            "Deprecated: use {} {}. Invoke that command with replacement_request; discover concrete IDs and field keys with settings.list and read the revision with settings.get. {}",
            replacement.command,
            replacement.key,
            help["instructions"].as_str().unwrap_or_default()
        ));
        if name == "project.set" {
            help["instructions"] = serde_json::json!(format!(
                "{} project.set remains available for creation at expected_revision 0.",
                help["instructions"].as_str().unwrap_or_default()
            ));
        }
        if name == "internal.settings.operation.show" {
            help["instructions"] = serde_json::json!(format!(
                "{} Recover a settings.set receipt by replaying its identical request and operation_id.",
                help["instructions"].as_str().unwrap_or_default()
            ));
        }
    }
    Ok(help)
}

/// A Settings value command: `operation_id` and `reason` belong at the top of
/// the request, not in `params`, and `expected_revision` is the revision that
/// `show` reports for the same setting.
fn describe_settings(help: &mut Value, name: &str) {
    use serde_json::json;

    match name {
        "settings.list" => {
            help["example_request"] = json!({"params": {"prefix": "global"}});
            return;
        }
        "settings.get" => {
            help["request_schema"]["required"] = json!(["params"]);
            help["example_request"] =
                json!({"params": {"key": "global.intelligence.profiles.standard-high"}});
            return;
        }
        "settings.set" => {
            let request = &mut help["request_schema"];
            let params = &mut request["properties"]["params"];
            params["required"] = json!(["key", "value", "expected_revision"]);
            let properties = params["properties"]
                .as_object_mut()
                .expect("settings params");
            properties.remove("operation_id");
            properties.remove("reason");
            request["required"] = json!(["operation_id", "params"]);

            let markdown = include_str!("../../aq-profiles/defaults/intelligence/standard-high.md");
            let example = |operation_id, key, value, expected_revision| {
                json!({
                    "operation_id": operation_id, "reason": "Update the model used for ordinary work",
                    "params": {"key": key, "value": value, "expected_revision": expected_revision},
                })
            };
            let replace = example(
                "550e8400-e29b-41d4-a716-446655440001",
                "global.intelligence.profiles.standard-high",
                json!(markdown),
                "412",
            );
            let field = example(
                "550e8400-e29b-41d4-a716-446655440002",
                "global.supervisor_limits.digest_interval_ms",
                json!(600000),
                "377",
            );
            let create = example(
                "550e8400-e29b-41d4-a716-446655440003",
                "global.intelligence.profiles.standard-pilot",
                json!(markdown.replace("id: standard-high", "id: standard-pilot")),
                "0",
            );
            help["example_request"] = replace.clone();
            help["examples"] =
                json!({"replace_document": replace, "set_field": field, "create_document": create});
            help["instructions"] = json!(concat!(
                "Call settings.list first to discover available keys. Read the key with settings.get ",
                "and echo its revision as the string expected_revision. Use revision 0 to create a ",
                "collection member, and use null to delete one. Set a field by its full key when the ",
                "catalog lists it. Put operation_id and the optional reason at the top level. ",
                "Reuse the operation ID and identical request to recover the original receipt."
            ));
            return;
        }
        _ => {}
    }

    let show = name.replace(".set", ".show");
    let request = &mut help["request_schema"];
    if name.ends_with(".show") {
        help["example_request"] = json!({"params": {}});
        help["instructions"] = json!(format!(
            "Submit one CommandRequest JSON object on stdin; params is empty. The answer's `revision` is the revision that {} must send as params.expected_revision; it is 0 until the setting is first set.",
            name.replace(".show", ".set")
        ));
        return;
    }
    // The command surface copies the top-level operation_id into params.
    if let Some(required) = request["properties"]["params"]["required"].as_array_mut() {
        required.retain(|field| field != "operation_id");
    }
    request["required"] = json!(["operation_id", "params"]);
    let field = request["properties"]["params"]["required"]
        .as_array()
        .and_then(|fields| fields.iter().find(|f| *f != "expected_revision"))
        .and_then(Value::as_str)
        .unwrap_or("limits")
        .to_owned();
    let placeholder = if field == "markdown" {
        json!("<the new text>")
    } else {
        json!(format!(
            "<the {field} object from {show}, with your changes>"
        ))
    };
    let mut params = serde_json::Map::new();
    params.insert(
        "expected_revision".into(),
        json!(format!("<revision from {show}>")),
    );
    params.insert(field.clone(), placeholder);
    help["example_request"] = json!({
        "operation_id": "<a fresh UUID>",
        "reason": "<why the setting changes>",
        "params": params,
    });
    help["instructions"] = json!(format!(
        "Submit one CommandRequest JSON object on stdin. operation_id and reason go at the top of the request, not in params; params holds only {field} and expected_revision. Read {show} first and send its `revision` as the string expected_revision; a stale revision is refused with a conflict that names the current one. The answer's revision is the store-wide revision of this change (every Settings change advances one shared counter, so it can be far above the revision show reported before the first set), and its digest identifies the stored value of this setting."
    ));
}

fn describe_action(request: &mut Value, name: &str) -> Result<String> {
    use serde_json::json;
    use std::sync::OnceLock;

    static ACTIONS: OnceLock<Value> = OnceLock::new();
    let actions = ACTIONS.get_or_init(|| {
        serde_json::from_slice(&aq_server::dashboard_api::actions::schema_bytes())
            .expect("generated action schema")
    });
    let action = &actions["$defs"]["ActionRequest"];
    let variant = action["oneOf"]
        .as_array()
        .and_then(|variants| {
            variants
                .iter()
                .find(|v| v["properties"]["kind"]["const"] == name)
        })
        .context("installed action payload schema")?;
    let mut params = variant["properties"]["payload"].clone();
    // Action forwarding accepts either operation ID location, then supplies
    // the action payload's copy when the caller used only the command envelope.
    params["required"]
        .as_array_mut()
        .context("action payload required fields")?
        .retain(|field| field != "operation_id");
    request["description"] = json!("CommandRequest accepted by the supervisor's action route.");
    request["required"] = json!(["params"]);
    request["anyOf"] = json!([
        {"required":["operation_id"]},
        {"properties":{"params":{"required":["operation_id"]}}}
    ]);
    request["properties"]["subject"] = actions["$defs"]["EntityRef"].clone();
    request["properties"]["expected_versions"] = action["properties"]["expected_versions"].clone();

    let mut instructions = String::from(concat!(
        "Submit one CommandRequest JSON object on stdin. Put a fresh UUID in the outer operation_id. ",
        "AQ copies it into params.operation_id when that field is omitted. If you supply both, use the same UUID. ",
        "On uncertain transport, reuse the exact request and UUID and inspect operation.show."
    ));
    if let Some(rule) = aq_command_registry::subject_rule(name) {
        describe_subject(request, &mut params, rule, &mut instructions);
    } else {
        request["required"] = json!(["params", "subject", "expected_versions"]);
    }
    request["properties"]["params"] = params;
    Ok(instructions)
}

fn describe_subject(
    request: &mut Value,
    params: &mut Value,
    rule: aq_command_registry::SubjectRule,
    instructions: &mut String,
) {
    use aq_command_registry::SubjectId;
    use serde_json::json;

    let mut explicit = json!({"title":"Explicit subject","required":["subject"]});
    let mut derived = json!({"title":"Derived subject","not":{"required":["subject"]}});
    request["properties"]["subject"]["properties"]["type"]["const"] = json!(rule.entity);
    if let SubjectId::Param(id) = rule.id {
        params["properties"][id] = rule.describe()["id_param_schema"].clone();
        explicit["properties"]["params"] = json!({"not":{"required":[id]}});
        derived["properties"]["params"] = json!({"required":[id]});
        instructions.push_str(&format!(
            " For a derived subject, omit subject and include params.{id}. For an explicit subject, put the ID in subject.id and omit params.{id}."
        ));
    } else {
        instructions.push_str(" Omit subject to let AQ derive it from the action params.");
    }
    if let Some((field, key)) = rule.revision {
        explicit["required"] = json!(["subject", "expected_versions"]);
        explicit["properties"]["subject"] = json!({"required":["revision"]});
        explicit["properties"]["expected_versions"] = json!({"required":[key]});
        instructions.push_str(&format!(
            " Put the current revision as a decimal string in params.{field}. AQ derives expected_versions when omitted with a derived subject. For an explicit subject, use type {} and put the same revision in subject.revision and expected_versions.{key}.",
            rule.entity
        ));
    }
    request["oneOf"] = json!([derived, explicit]);
}
#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "scoped_playbooks")]
    #[test]
    fn scoped_playbook_commands_supply_native_tool_schemas_and_requests() {
        use aq_command_registry::Principal;
        use serde_json::json;
        let discovery =
            aq_server::commands::registry().discovery(Some(Principal::Supervisor), None, false);
        let client = reqwest::Client::new();
        let url = origin("http://127.0.0.1:9/").unwrap();
        for (name, params) in [
            (
                "playbook.library.create",
                json!({"name":"First","scope":{"kind":"server"},"purpose":"Review"}),
            ),
            (
                "playbook.library.edit",
                json!({"id":"first","markdown":"Review work","expected_revision":1}),
            ),
            (
                "playbook.library.answer",
                json!({"id":"first","cid":"7","answer":"intended"}),
            ),
            (
                "playbook.library.delete",
                json!({"id":"first","expected_revision":2}),
            ),
        ] {
            let command = find_command(&discovery, name).unwrap();
            let help = describe(command).unwrap();
            let schema = &help["request_schema"]["properties"]["params"];
            assert!(
                aq_agent_api::check(schema, schema, &params),
                "{name}: {schema}"
            );
            assert!(!aq_agent_api::check(schema, schema, &json!({})), "{name}");
            let envelope = json!({"params":params});
            let bytes = serde_json::to_vec(&envelope).unwrap();
            let call = prepare(&client, &url, name, None, &bytes)
                .unwrap()
                .request
                .build()
                .unwrap();
            assert_eq!(call.url().path(), format!("/api/v1/commands/{name}"));
            let body: Value =
                serde_json::from_slice(call.body().unwrap().as_bytes().unwrap()).unwrap();
            assert_eq!(body["params"], envelope["params"]);
        }
        assert!(find_command(&discovery, "playbook.source.edit").is_none());
    }

    fn retained(name: &str, request: Value) -> Value {
        let client = reqwest::Client::new();
        let url = origin("http://127.0.0.1:9/").unwrap();
        let bytes = serde_json::to_vec(&request).unwrap();
        prepare(&client, &url, name, None, &bytes)
            .unwrap()
            .send
            .unwrap()
    }
    #[test]
    fn a_post_without_an_operation_id_gets_one_that_its_resubmission_keeps() {
        let first = retained(
            "supervisor.post",
            serde_json::json!({"params":{"body":"Done."}}),
        );
        let operation = first["operation_id"].as_str().unwrap().to_owned();
        assert!(operation.parse::<uuid::Uuid>().is_ok());
        assert_eq!(first["params"], serde_json::json!({"body":"Done."}));
        // Resubmitting the retained request sends the same bytes again.
        assert_eq!(retained("supervisor.post", first.clone()), first);
        // An identity the caller chose is kept as it is, at either level.
        let inner = serde_json::json!({"params":{"operation_id":operation,"body":"Done."}});
        assert_eq!(retained("supervisor.post", inner.clone()), inner);
        let mail = serde_json::json!({"params":{"operation_id":operation,"message_id":uuid::Uuid::new_v4(),"body":"Checked."}});
        assert_eq!(retained("message.send", mail.clone()), mail);
        // Other commands keep no send state.
        let client = reqwest::Client::new();
        let url = origin("http://127.0.0.1:9/").unwrap();
        let other = prepare(&client, &url, "task.list", None, b"{\"params\":{}}").unwrap();
        assert!(other.send.is_none());
    }
    /// A machine endpoint that reads one request, answers it with `reply`
    /// (or drops the connection without an answer) and returns what it read.
    async fn endpoint(
        reply: Option<&'static str>,
    ) -> (reqwest::Url, tokio::task::JoinHandle<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = origin(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut read = Vec::new();
            let mut chunk = [0u8; 4096];
            // Headers, then the Content-Length body.
            loop {
                let n = stream.read(&mut chunk).await.unwrap();
                read.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&read).to_string();
                if let Some(end) = text.find("\r\n\r\n") {
                    let length = text[..end]
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length: ")
                                .map(|v| v.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if read.len() >= end + 4 + length {
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            if let Some(reply) = reply {
                stream.write_all(reply.as_bytes()).await.unwrap();
            }
            // Dropping the stream without a reply loses the response.
            String::from_utf8_lossy(&read).to_string()
        });
        (url, task)
    }
    #[tokio::test]
    async fn a_lost_send_response_reports_an_unknown_outcome_with_the_request() {
        let request = serde_json::json!({"params":{"body":"Done."}});
        let bytes = serde_json::to_vec(&request).unwrap();
        // The server reads the post (it may have committed it) and never answers.
        let (url, server) = endpoint(None).await;
        let (unknown, succeeded) = execute_at(&url, b"t", "supervisor.post", None, &bytes)
            .await
            .unwrap();
        let read = server.await.unwrap();
        assert!(!succeeded);
        assert_eq!(unknown["code"], "outcome_unknown");
        let operation = unknown["operation_id"].as_str().unwrap();
        assert!(read.contains(operation), "the identity was sent: {read}");
        // Resubmitting the retained request sends the same identity again, and
        // a gateway failure is reported the same way.
        let retained = serde_json::to_vec(&unknown["request"]).unwrap();
        let (url, server) = endpoint(Some(
            "HTTP/1.1 503 Service Unavailable\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}",
        ))
        .await;
        let (again, _) = execute_at(&url, b"t", "supervisor.post", None, &retained)
            .await
            .unwrap();
        assert!(server.await.unwrap().contains(operation));
        assert_eq!(again["code"], "outcome_unknown");
        assert_eq!(again["request"], unknown["request"]);
        // A definite answer is returned as it is.
        let (url, server) = endpoint(Some(
            "HTTP/1.1 409 Conflict\r\ncontent-type: application/json\r\ncontent-length: 20\r\nconnection: close\r\n\r\n{\"error\":\"conflict\"}",
        ))
        .await;
        let (refused, succeeded) = execute_at(&url, b"t", "supervisor.post", None, &retained)
            .await
            .unwrap();
        server.await.unwrap();
        assert!(!succeeded);
        assert_eq!(refused, serde_json::json!({"error":"conflict"}));
    }
    #[test]
    fn an_unknown_send_outcome_names_the_exact_request_to_resubmit() {
        let mail = serde_json::json!({"operation_id":uuid::Uuid::new_v4(),"params":{"message_id":uuid::Uuid::new_v4(),"thread_id":uuid::Uuid::new_v4(),"body":"Checked."}});
        let unknown = unknown_outcome("message.send", &mail);
        assert_eq!(unknown["outcome"], "unknown");
        assert_eq!(unknown["operation_id"], mail["operation_id"]);
        assert_eq!(unknown["message_id"], mail["params"]["message_id"]);
        assert_eq!(unknown["request"], mail);
        assert!(
            unknown["reconcile"]
                .as_str()
                .unwrap()
                .contains("Resubmit this exact request")
        );
        assert_eq!(
            Refused::of("message.send", &unknown).to_string(),
            "AQ refused message.send: outcome_unknown"
        );
        // An identity given only in params is still named.
        let inner =
            serde_json::json!({"params":{"operation_id":mail["operation_id"],"body":"Done."}});
        assert_eq!(
            unknown_outcome("supervisor.post", &inner)["operation_id"],
            mail["operation_id"]
        );
        for name in SENDS {
            let help = describe(&serde_json::json!({"name":name,"kind":"mutation"})).unwrap();
            assert!(
                help["instructions"]
                    .as_str()
                    .unwrap()
                    .contains("outcome_unknown"),
                "{name}"
            );
        }
        // Server failures and timeouts are uncertain; refusals are not.
        for status in [502, 503, 504, 500, 408] {
            assert!(uncertain(reqwest::StatusCode::from_u16(status).unwrap()));
        }
        for status in [200, 400, 404, 409] {
            assert!(!uncertain(reqwest::StatusCode::from_u16(status).unwrap()));
        }
    }
    #[test]
    fn a_refused_history_read_names_its_code_not_a_generic_failure() {
        let reply = serde_json::json!({"code":"owner_only","message":"owner route"});
        let refused = Refused::of("task.route.history", &reply);
        assert_eq!(
            refused.to_string(),
            "AQ refused task.route.history: owner_only"
        );
        let bridge = serde_json::json!({"error":"manual_session_refused","message":"Project supervisor can act only on its own project"});
        assert_eq!(
            Refused::of("task.history", &bridge).to_string(),
            "AQ refused task.history: manual_session_refused"
        );
        // Free text is never printed: it could carry placement.
        let text = serde_json::json!({"error":"/srv/secret path"});
        assert_eq!(
            Refused::of("task.history", &text).code,
            "unrecognized_refusal"
        );
        let error: anyhow::Error = refused.into();
        assert!(error.downcast_ref::<Refused>().is_some());
        assert!(
            !error
                .to_string()
                .contains("retained state requires inspection")
        );
    }
    #[test]
    fn mutation_help_supplies_the_payload_and_a_valid_command_envelope() {
        let help = describe(&serde_json::json!({"name":"task.create","kind":"mutation"})).unwrap();
        assert_eq!(
            help["request_schema"]["properties"]["params"]["properties"]["operation_id"]["format"],
            "uuid"
        );
        let action: Value = serde_json::from_str(include_str!(
            "../../../protocol/dashboard-actions/v1/fixtures/request-task-create.json"
        ))
        .unwrap();
        let command:aq_command_registry::CommandRequest=serde_json::from_value(serde_json::json!({"operation_id":action["operation_id"],"subject":action["subject"],"expected_versions":action["expected_versions"],"params":action["payload"]})).unwrap();
        let registry = aq_server::commands::registry();
        let spec = registry.get("task.create").unwrap();
        let forward = spec
            .forward(
                spec.route(aq_command_registry::Principal::Supervisor)
                    .unwrap(),
                &command,
                None,
            )
            .unwrap();
        assert_eq!(forward.body, Some(action));
    }

    #[cfg(feature = "supervisor_full_access")]
    #[test]
    fn retry_help_describes_both_requests_accepted_by_the_scoped_owner_bridge() {
        use aq_command_registry::{CommandRequest, Principal};
        use serde_json::json;
        use uuid::Uuid;

        let help = describe(&json!({"name":"task.retry","kind":"mutation"})).unwrap();
        let request = &help["request_schema"];
        let params = &request["properties"]["params"];
        assert_eq!(
            params["required"],
            json!(["project_id", "expected_version"])
        );
        assert_eq!(params["properties"]["task_id"]["format"], "uuid");
        assert_eq!(request["required"], json!(["params"]));
        assert_eq!(request["anyOf"][0]["required"], json!(["operation_id"]));
        assert_eq!(request["oneOf"][0]["not"]["required"], json!(["subject"]));
        assert_eq!(
            request["oneOf"][0]["properties"]["params"]["required"],
            json!(["task_id"])
        );
        assert_eq!(
            request["oneOf"][1]["properties"]["params"]["not"]["required"],
            json!(["task_id"])
        );

        let project = Uuid::from_u128(1);
        let task = Uuid::from_u128(2);
        let operation = Uuid::from_u128(3);
        let reason = "The required check has recovered.";
        // The first request follows the recipe published in a hold notice.
        let derived = json!({"operation_id":operation,"reason":reason,
            "params":{"project_id":project,"task_id":task,"expected_version":"17"}});
        let explicit = json!({"operation_id":operation,"reason":reason,
            "subject":{"type":"task","id":task,"revision":"17"},
            "expected_versions":{"task":"17"},
            "params":{"operation_id":operation,"project_id":project,"expected_version":"17"}});
        let expected = json!({"kind":"task.retry","operation_id":operation,"reason":reason,
            "subject":explicit["subject"],"expected_versions":explicit["expected_versions"],
            "payload":explicit["params"]});
        let spec = aq_server::commands::registry().get("task.retry").unwrap();
        let route = spec.route(Principal::Supervisor).unwrap();
        for packet in [derived, explicit] {
            let request: CommandRequest = serde_json::from_value(packet).unwrap();
            let forward = spec.forward(route, &request, None).unwrap();
            assert_eq!(
                forward.uri,
                format!("{}/api/v1/actions", aq_command_registry::OWNER_PREFIX)
            );
            assert_eq!(forward.body.as_ref(), Some(&expected));
        }
    }

    #[cfg(all(feature = "project_environments", feature = "supervisor_full_access"))]
    #[test]
    fn task_needs_help_describes_the_postgres_service_payload() {
        use serde_json::json;
        use uuid::Uuid;

        let help = describe(&json!({"name":"task.needs.set","kind":"mutation"})).unwrap();
        let schema = &help["request_schema"];
        assert_eq!(
            schema["oneOf"][0]["properties"]["params"]["required"],
            json!(["task_id"])
        );
        let params_schema = &schema["properties"]["params"];
        let mut params = json!({
            "task_id":Uuid::new_v4(),"project_id":Uuid::new_v4(),"expected_version":"3",
            "needs":[{"service":"postgres"}]
        });
        assert!(
            aq_agent_api::check(params_schema, params_schema, &params),
            "{schema}"
        );
        params["needs"] = json!(["node", "postgres"]);
        assert!(
            aq_agent_api::check(params_schema, params_schema, &params),
            "{schema}"
        );
        params["needs"] = json!([{"service":"unknown"}]);
        assert!(
            !aq_agent_api::check(params_schema, params_schema, &params),
            "{schema}"
        );
    }

    #[cfg(feature = "supervisor_full_access")]
    #[test]
    fn legacy_describe_names_the_replacement_and_its_request() {
        use serde_json::json;
        for spec in aq_server::commands::registry().commands() {
            let Some(replacement) = spec.replaced_by else {
                continue;
            };
            let help = describe(&json!({"name":spec.name})).unwrap();
            let instruction = format!("{} {}", replacement.command, replacement.key);
            assert!(
                help["instructions"]
                    .as_str()
                    .unwrap()
                    .contains(&instruction),
                "{}",
                spec.name
            );
            assert_eq!(
                help["replaced_by"],
                json!({"command":replacement.command,"key":replacement.key})
            );
            let field = if replacement.command == "settings.list" {
                "prefix"
            } else {
                "key"
            };
            assert_eq!(
                help["replacement_request"]["params"][field],
                replacement.key
            );
            let current = describe(&json!({"name":replacement.command})).unwrap();
            let schema = &current["request_schema"];
            assert!(
                aq_agent_api::check(schema, schema, &help["replacement_request"]),
                "{}",
                spec.name
            );
            if replacement.command == "settings.set" {
                assert!(help["replacement_request"]["params"]["expected_revision"].is_string());
                assert!(help["replacement_request"]["params"].get("value").is_some());
                assert!(help["replacement_request"]["operation_id"].is_string());
            }
        }
        let help = describe(&json!({"name":"settings.node_limits.show"})).unwrap();
        assert!(
            help["instructions"]
                .as_str()
                .unwrap()
                .starts_with("Deprecated: use settings.get global.node_limits.")
        );
        assert_eq!(
            help["replacement_request"],
            json!({"params":{"key":"global.node_limits"}})
        );
    }

    #[cfg(feature = "supervisor_full_access")]
    #[test]
    fn every_settings_command_describes_its_request_with_an_example() {
        use serde_json::json;

        let names: Vec<&str> = aq_server::commands::registry()
            .commands()
            .iter()
            .map(|command| command.name)
            .filter(|name| name.starts_with("settings."))
            .collect();
        assert!(names.len() >= 27, "{names:?}");
        for name in names {
            let help = describe(&json!({"name":name})).unwrap();
            let params = &help["request_schema"]["properties"]["params"];
            assert_eq!(params["type"], "object", "{name}");
            assert!(help["example_request"]["params"].is_object(), "{name}");
            if matches!(name, "settings.list" | "settings.get" | "settings.set") {
                let schema = &help["request_schema"];
                assert!(
                    aq_agent_api::check(schema, schema, &help["example_request"]),
                    "{name}"
                );
                if name == "settings.set" {
                    for example in help["examples"].as_object().unwrap().values() {
                        assert!(aq_agent_api::check(schema, schema, example), "{example}");
                    }
                }
            } else if name.ends_with(".set") {
                let required = params["required"].as_array().unwrap();
                assert!(required.contains(&json!("expected_revision")), "{name}");
                assert!(!required.contains(&json!("operation_id")), "{name}");
                assert_eq!(
                    help["request_schema"]["required"],
                    json!(["operation_id", "params"]),
                    "{name}"
                );
                let example = &help["example_request"];
                assert!(example["operation_id"].is_string(), "{name}");
                assert!(example["reason"].is_string(), "{name}");
                for field in example["params"].as_object().unwrap().keys() {
                    assert!(params["properties"].get(field).is_some(), "{name}: {field}");
                }
                for field in required {
                    assert!(
                        example["params"].get(field.as_str().unwrap()).is_some(),
                        "{name}"
                    );
                }
            }
        }
    }
}
