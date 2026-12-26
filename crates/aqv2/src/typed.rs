//! Typed subcommands (spec 0006 §4.4). Each is a thin wrapper that builds one
//! [`Invocation`] for a registered command and sends it through the generic
//! surface. Params follow the route that serves the caller's principal
//! (commands.json `principals`): the agent's `/v1/agent/*` body in channel
//! mode, the owner's REST read or action-union payload in owner mode. Any
//! group also accepts a registered command's other CLI tokens
//! (`aq task graph show --param task_id=…`), which go through `run`.
use crate::{
    Ctx, Mode, Result, error, input,
    surface::{self, Invocation, invoke},
};
use clap::{Args, Subcommand, ValueEnum};
use serde_json::{Map, Value, json};
use std::time::{Duration, Instant};
use uuid::Uuid;

fn invalid(message: &str) -> Value {
    error("invalid_arguments", message)
}
fn obj(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}
fn put(m: &mut Map<String, Value>, key: &str, value: Option<impl serde::Serialize>) {
    if let Some(v) = value {
        m.insert(key.into(), json!(v));
    }
}
fn need<T: Copy>(value: Option<T>, flag: &str) -> Result<T> {
    value.ok_or_else(|| invalid(&format!("{flag} is required in owner mode")))
}
async fn other(ctx: &Ctx, group: &str, rest: &[String]) -> Result<Value> {
    let tokens: Vec<String> = std::iter::once(group.to_owned())
        .chain(rest.iter().cloned())
        .collect();
    surface::external(ctx, &tokens).await
}

// ---- task ----------------------------------------------------------------

#[derive(Subcommand)]
pub enum Task {
    /// Show a task. `self` (the default) is your own task in a sandbox.
    Show {
        #[arg(default_value = "self", value_name = "self|TASK_ID")]
        task: String,
        /// The task's project (owner mode).
        #[arg(long)]
        project: Option<Uuid>,
    },
    /// Create a task. `--parent self` makes a subtask of your own task.
    Create(TaskCreate),
    #[command(external_subcommand)]
    Other(Vec<String>),
}
#[derive(Args)]
pub struct TaskCreate {
    #[arg(long)]
    pub title: String,
    /// Markdown body; `-` reads it from stdin.
    #[arg(long)]
    pub body: Option<String>,
    #[arg(long)]
    pub acceptance_criteria: Option<String>,
    #[arg(long = "label")]
    pub labels: Vec<String>,
    /// The parent task: `self` (your own task) or a task ID.
    #[arg(long, value_name = "self|TASK_ID")]
    pub parent: Option<String>,
    /// Create it as a draft instead of schedulable (`active`).
    #[arg(long)]
    pub draft: bool,
    #[arg(long, value_parser = clap::value_parser!(u16).range(1..=300))]
    pub priority: Option<u16>,
    #[arg(long)]
    pub task_type: Option<String>,
    /// The role the task expects (an existing role; default: the project's).
    #[arg(long)]
    pub role: Option<String>,
    /// The project (owner mode; in a sandbox it is the attempt's project).
    #[arg(long)]
    pub project: Option<Uuid>,
    /// The project revision the create expects (required in owner mode).
    #[arg(long)]
    pub expected_project_revision: Option<String>,
}
fn task_id(task: &str) -> Result<Option<Uuid>> {
    if task == "self" {
        return Ok(None);
    }
    task.parse()
        .map(Some)
        .map_err(|_| invalid("A task is `self` or a task ID"))
}
pub fn task_invocation(mode: Mode, command: &Task) -> Result<Option<Invocation>> {
    match command {
        Task::Show { task, project } => show_task(mode, task, *project).map(Some),
        Task::Create(task) => task.invocation(mode).map(Some),
        Task::Other(_) => Ok(None),
    }
}
fn show_task(mode: Mode, task: &str, project: Option<Uuid>) -> Result<Invocation> {
    let id = task_id(task)?;
    let mut p = Map::new();
    match mode {
        // An omitted task is the attempt's own task.
        Mode::Channel => put(&mut p, "task_id", id),
        Mode::Owner => {
            let id = id.ok_or_else(|| invalid("Owner mode needs a task ID, not `self`"))?;
            p.insert("project_id".into(), json!(need(project, "--project")?));
            p.insert("task_id".into(), json!(id));
        }
    }
    if mode == Mode::Channel {
        put(&mut p, "project_id", project);
    }
    Ok(Invocation::read("task.show", p))
}
impl TaskCreate {
    fn invocation(&self, mode: Mode) -> Result<Invocation> {
        let body = self.body.as_deref().map(input::text).transpose()?;
        let parent = match self.parent.as_deref() {
            None => None,
            Some("self") if mode == Mode::Channel => Some(json!("self")),
            Some("self") => {
                return Err(invalid("`--parent self` is only meaningful in a sandbox"));
            }
            Some(id) => Some(json!(
                id.parse::<Uuid>()
                    .map_err(|_| invalid("--parent is `self` or a task ID"))?
            )),
        };
        let state = if self.draft { "draft" } else { "active" };
        match mode {
            Mode::Channel => self.channel(body, parent, state),
            Mode::Owner => self.owner(body, parent, state),
        }
    }
    fn channel(
        &self,
        body: Option<String>,
        parent: Option<Value>,
        state: &str,
    ) -> Result<Invocation> {
        if self.project.is_some() {
            return Err(invalid(
                "In a sandbox a task is created in the attempt's project; drop --project",
            ));
        }
        let mut p = Map::new();
        p.insert("title".into(), json!(self.title));
        put(&mut p, "body", body);
        put(
            &mut p,
            "acceptance_criteria",
            self.acceptance_criteria.as_ref(),
        );
        if !self.labels.is_empty() {
            p.insert("labels".into(), json!(self.labels));
        }
        put(&mut p, "parent_id", parent);
        if self.draft {
            p.insert("task_state".into(), json!(state));
        }
        put(&mut p, "priority", self.priority);
        put(&mut p, "task_type", self.task_type.as_ref());
        put(&mut p, "role", self.role.as_ref());
        put(
            &mut p,
            "expected_project_revision",
            self.expected_project_revision.as_ref(),
        );
        Ok(Invocation::mutation("task.create", p, true))
    }
    fn owner(
        &self,
        body: Option<String>,
        parent: Option<Value>,
        state: &str,
    ) -> Result<Invocation> {
        let project = need(self.project, "--project")?;
        let revision = self
            .expected_project_revision
            .as_deref()
            .ok_or_else(|| invalid("--expected-project-revision is required in owner mode"))?;
        let mut p = obj(
            json!({"expected_project_revision":revision,"title":self.title,
                        "body":body.unwrap_or_default(),"acceptance_criteria":self.acceptance_criteria.clone().unwrap_or_default(),
                        "labels":self.labels,"task_state":state}),
        );
        put(&mut p, "parent_id", parent);
        put(&mut p, "priority", self.priority);
        put(&mut p, "task_type", self.task_type.as_ref());
        put(&mut p, "role", self.role.as_ref());
        Ok(
            Invocation::mutation("task.create", p, true).subject(
                "project",
                project,
                Some(revision),
            ),
        )
    }
}
pub async fn task(ctx: &Ctx, c: &Task) -> Result<Value> {
    match task_invocation(ctx.mode, c)? {
        Some(inv) => invoke(ctx, &inv).await,
        None => match c {
            Task::Other(rest) => other(ctx, "task", rest).await,
            _ => unreachable!(),
        },
    }
}

// ---- knowledge -----------------------------------------------------------

#[derive(Clone, Copy, ValueEnum, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchKind {
    Task,
    Knowledge,
}
#[derive(Clone, Copy, ValueEnum, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentType {
    Fact,
    Decision,
    Policy,
    Procedure,
    Incident,
    Reference,
    Note,
}
#[derive(Subcommand)]
pub enum Knowledge {
    /// Search the project's knowledge (and tasks, unless `--kind` narrows it).
    Search {
        text: String,
        #[arg(long, value_parser = clap::value_parser!(u8).range(1..=64))]
        limit: Option<u8>,
        #[arg(long, value_enum)]
        kind: Option<SearchKind>,
        #[arg(long)]
        cursor: Option<String>,
    },
    /// Read one knowledge record.
    Show {
        id: Uuid,
        /// The record's project (owner mode).
        #[arg(long)]
        project: Option<Uuid>,
    },
    /// Record a new finding (owner mode: author a knowledge record).
    Author(KnowledgeAuthor),
    #[command(external_subcommand)]
    Other(Vec<String>),
}
#[derive(Args)]
pub struct KnowledgeAuthor {
    #[arg(long)]
    pub title: String,
    /// Markdown body; `-` reads it from stdin.
    #[arg(long, default_value = "")]
    pub body: String,
    #[arg(long = "label")]
    pub labels: Vec<String>,
    #[arg(long, value_enum)]
    pub content_type: Option<ContentType>,
    /// Why this is being recorded (sandbox; defaults to a generic reason).
    #[arg(long)]
    pub reason: Option<String>,
    #[arg(long)]
    pub project: Option<Uuid>,
    #[arg(long)]
    pub expected_project_revision: Option<String>,
}
pub fn knowledge_invocation(mode: Mode, c: &Knowledge) -> Result<Option<Invocation>> {
    Ok(Some(match c {
        Knowledge::Search {
            text,
            limit,
            kind,
            cursor,
        } => {
            let mut p = Map::new();
            match mode {
                Mode::Channel => {
                    p.insert("text".into(), json!(text));
                    put(&mut p, "kind_filter", *kind);
                }
                Mode::Owner => {
                    p.insert("q".into(), json!(text));
                    put(&mut p, "types", *kind);
                }
            }
            put(&mut p, "limit", *limit);
            put(&mut p, "cursor", cursor.as_ref());
            Invocation::read("knowledge.search", p)
        }
        Knowledge::Show { id, project } => {
            let mut p = obj(json!({"node_id":id}));
            if mode == Mode::Owner {
                p.insert("project_id".into(), json!(need(*project, "--project")?));
            }
            Invocation::read("knowledge.show", p)
        }
        Knowledge::Author(a) => {
            let body = input::text(&a.body)?;
            match mode {
                // An agent records a finding through its graph command route.
                Mode::Channel => {
                    let finding = json!({"kind":"create_finding","id":Uuid::new_v4(),"title":a.title,"body":body,
                        "labels":a.labels,"content_type":a.content_type.unwrap_or(ContentType::Note)});
                    Invocation::mutation("graph.command", obj(json!({"commands":[finding]})), true)
                        .reason(
                            a.reason.as_deref().unwrap_or(
                                "Finding recorded by the agent with `aq knowledge author`",
                            ),
                        )
                }
                Mode::Owner => {
                    let project = need(a.project, "--project")?;
                    let revision = a.expected_project_revision.as_deref().ok_or_else(|| {
                        invalid("--expected-project-revision is required in owner mode")
                    })?;
                    let p = obj(
                        json!({"project_id":project,"expected_project_revision":revision,"title":a.title,
                        "body":body,"labels":a.labels,"content_type":a.content_type}),
                    );
                    Invocation::mutation("knowledge.author", p, true).subject(
                        "project",
                        project,
                        Some(revision),
                    )
                }
            }
        }
        Knowledge::Other(_) => return Ok(None),
    }))
}
pub async fn knowledge(ctx: &Ctx, c: &Knowledge) -> Result<Value> {
    match knowledge_invocation(ctx.mode, c)? {
        Some(inv) => invoke(ctx, &inv).await,
        None => match c {
            Knowledge::Other(rest) => other(ctx, "knowledge", rest).await,
            _ => unreachable!(),
        },
    }
}

// ---- comment -------------------------------------------------------------

#[derive(Subcommand)]
pub enum Comment {
    /// Comment on a task (in a sandbox, your own task). `-` reads the body from stdin.
    Add {
        body: String,
        #[arg(long)]
        task: Option<Uuid>,
        #[arg(long)]
        project: Option<Uuid>,
        /// Whether the comment is input the task's next attempt can act on (it ends holds that
        /// wait for input) or a status note. Omitted: input from a person, a note from a
        /// supervisor.
        #[arg(long)]
        input: Option<bool>,
    },
    /// A task's comment thread, newest first (in a sandbox, your own task's
    /// unless `--task` names another you may read).
    List {
        #[arg(long)]
        task: Option<Uuid>,
        #[arg(long)]
        project: Option<Uuid>,
        #[arg(long, value_parser = clap::value_parser!(u8).range(1..=100))]
        limit: Option<u8>,
        #[arg(long)]
        cursor: Option<String>,
    },
    /// Edit a comment at its current revision (in a sandbox, only your own).
    Edit {
        comment: Uuid,
        #[arg(long)]
        body: String,
        #[arg(long)]
        revision: String,
        #[arg(long)]
        project: Option<Uuid>,
    },
    /// Delete a comment at its current revision (in a sandbox, only your own).
    Delete {
        comment: Uuid,
        #[arg(long)]
        revision: String,
        #[arg(long)]
        project: Option<Uuid>,
    },
    #[command(external_subcommand)]
    Other(Vec<String>),
}
/// A revisioned comment edit or delete. In a sandbox the agent route takes
/// the comment in `params` (an agent changes only its own comments); the
/// owner's action takes it as the subject.
struct CommentTarget<'a> {
    id: &'a Uuid,
    revision: &'a str,
    project: Option<Uuid>,
}
impl CommentTarget<'_> {
    fn change(&self, name: &str, mode: Mode, mut p: Map<String, Value>) -> Result<Invocation> {
        if mode == Mode::Channel {
            if self.project.is_some() {
                return Err(invalid(
                    "In a sandbox the comment is in the attempt's project; drop --project",
                ));
            }
            p.insert("comment_id".into(), json!(self.id));
            return Ok(Invocation::mutation(name, p, true));
        }
        p.insert("project_id".into(), json!(need(self.project, "--project")?));
        Ok(Invocation::mutation(name, p, true).subject(
            "task_comment",
            self.id,
            Some(self.revision),
        ))
    }
}
pub fn comment_invocation(mode: Mode, c: &Comment) -> Result<Option<Invocation>> {
    Ok(Some(match c {
        Comment::Add {
            body,
            task,
            project,
            input,
        } => add_comment(mode, body, *task, *project, *input)?,
        Comment::List {
            task,
            project,
            limit,
            cursor,
        } => {
            let mut p = Map::new();
            match mode {
                // An omitted task is the attempt's own task.
                Mode::Channel => {
                    put(&mut p, "task_id", *task);
                    put(&mut p, "project_id", *project);
                }
                Mode::Owner => {
                    p.insert("project_id".into(), json!(need(*project, "--project")?));
                    p.insert("task_id".into(), json!(need(*task, "--task")?));
                }
            }
            put(&mut p, "limit", *limit);
            put(&mut p, "cursor", cursor.as_ref());
            Invocation::read("comment.list", p)
        }
        Comment::Edit {
            comment,
            body,
            revision,
            project,
        } => {
            let p = obj(json!({"expected_revision":revision,"body":input::text(body)?}));
            CommentTarget {
                id: comment,
                revision,
                project: *project,
            }
            .change("task.comment.edit", mode, p)?
        }
        Comment::Delete {
            comment,
            revision,
            project,
        } => {
            let p = obj(json!({"expected_revision":revision}));
            CommentTarget {
                id: comment,
                revision,
                project: *project,
            }
            .change("task.comment.delete", mode, p)?
        }
        Comment::Other(_) => return Ok(None),
    }))
}
fn add_comment(
    mode: Mode,
    body: &str,
    task: Option<Uuid>,
    project: Option<Uuid>,
    is_input: Option<bool>,
) -> Result<Invocation> {
    let body = input::text(body)?;
    Ok(match mode {
        Mode::Channel => {
            if task.is_some() || project.is_some() || is_input.is_some() {
                return Err(invalid(
                    "In a sandbox a comment goes on your own task and is never input to it; drop --task, --project and --input",
                ));
            }
            Invocation::mutation("task.comment.add", obj(json!({"body":body})), true)
        }
        Mode::Owner => {
            let task = need(task, "--task")?;
            let mut p = obj(json!({"project_id":need(project, "--project")?,"body":body}));
            put(&mut p, "input", is_input);
            Invocation::mutation("task.comment.add", p, true).subject("task", task, None)
        }
    })
}
pub async fn comment(ctx: &Ctx, c: &Comment) -> Result<Value> {
    match comment_invocation(ctx.mode, c)? {
        Some(inv) => invoke(ctx, &inv).await,
        None => match c {
            Comment::Other(rest) => other(ctx, "comment", rest).await,
            _ => unreachable!(),
        },
    }
}

// ---- question ------------------------------------------------------------

#[derive(Subcommand)]
pub enum Question {
    /// Ask the owner a question (`-` reads it from stdin). It returns at once;
    /// use `question wait` for the answer.
    Ask {
        text: String,
        /// One choice the owner picks from, as `ID=LABEL` (ID matches
        /// `^[a-z0-9][a-z0-9_-]{0,63}$`, LABEL is at most 200 bytes). Give it
        /// 2 to 10 times, in display order. Without it, checkpoints offer
        /// Approve and Request changes, and ordinary questions take free text.
        /// The answer's `selected_option_id` names the chosen ID.
        #[arg(long = "option", value_name = "ID=LABEL")]
        options: Vec<String>,
        /// Link the question to this result (with `--result-revision`).
        #[arg(long, requires = "result_revision")]
        result_id: Option<Uuid>,
        /// The exact 64-hex result revision the question is about.
        #[arg(long, requires = "result_id")]
        result_revision: Option<String>,
        /// Make it a checkpoint: bind it to this result (or report) ID, the
        /// result the owner is asked to review. Needs `--checkpoint-revision`.
        #[arg(long, requires = "checkpoint_revision")]
        checkpoint_result: Option<Uuid>,
        /// The reviewed result revision (64 hex characters).
        #[arg(long, requires = "checkpoint_result")]
        checkpoint_revision: Option<String>,
        /// ID of the approval choice when supplying custom checkpoint options.
        #[arg(long, requires_all = ["checkpoint_result", "options"])]
        approve_option: Option<String>,
        /// ID of the request-changes choice among custom checkpoint options.
        #[arg(long, requires = "approve_option")]
        request_changes_option: Option<String>,
        /// Only the owner's own answer approves the checkpoint, never a
        /// supervisor reading the owner's Results comment.
        #[arg(long, requires = "checkpoint_result")]
        explicit_signoff: bool,
    },
    /// Show one of your questions, with its answer once given.
    Show { id: Uuid },
    /// Wait, bounded, until the question is answered (exit 16 if it is not).
    Wait {
        id: Uuid,
        /// Seconds to wait in total.
        #[arg(long, default_value_t = 300, value_parser = clap::value_parser!(u64).range(1..=3600))]
        timeout: u64,
        /// Seconds between checks.
        #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u64).range(1..=60))]
        interval: u64,
    },
    #[command(external_subcommand)]
    Other(Vec<String>),
}
fn show(id: Uuid) -> Invocation {
    Invocation::read("question.show", obj(json!({"decision_id":id})))
}
/// The question's state, from the agent view or the owner's detail.
fn state(value: &Value) -> Option<&str> {
    value["state"].as_str().or_else(|| {
        ["data", "question", "item", "decision"]
            .iter()
            .find_map(|k| value[*k]["state"].as_str())
    })
}
/// `ID=LABEL` choices, in the order given.
fn choices(
    options: &[String],
    approve: Option<&str>,
    request_changes: Option<&str>,
) -> Result<Option<Value>> {
    if options.is_empty() {
        return Ok(None);
    }
    let mut parsed = options
        .iter()
        .map(|o| {
            o.split_once('=')
                .map(|(id, label)| json!({"option_id":id,"label":label}))
                .ok_or_else(|| invalid(&format!("--option {o:?}: expected ID=LABEL")))
        })
        .collect::<Result<Vec<_>>>()?;
    for (id, action) in [(approve, "approve"), (request_changes, "request_changes")] {
        if let Some(id) = id {
            let option = parsed
                .iter_mut()
                .find(|o| o["option_id"] == id)
                .ok_or_else(|| invalid(&format!("No --option has ID {id:?}")))?;
            if option.get("checkpoint_action").is_some() {
                return Err(invalid("Checkpoint actions require different option IDs"));
            }
            option["checkpoint_action"] = json!(action);
        }
    }
    Ok(Some(Value::Array(parsed)))
}
pub fn question_invocation(c: &Question) -> Result<Option<Invocation>> {
    Ok(match c {
        Question::Ask {
            text,
            options,
            result_id,
            result_revision,
            checkpoint_result,
            checkpoint_revision,
            approve_option,
            request_changes_option,
            explicit_signoff,
        } => {
            let mut p = obj(json!({"question":input::text(text)?}));
            put(
                &mut p,
                "options",
                choices(
                    options,
                    approve_option.as_deref(),
                    request_changes_option.as_deref(),
                )?,
            );
            if let (Some(id), Some(revision)) = (result_id, result_revision) {
                p.insert("result".into(), json!({"result_id":id,"revision":revision}));
            }
            if let (Some(result), Some(revision)) = (checkpoint_result, checkpoint_revision) {
                let signoff = if *explicit_signoff {
                    "explicit"
                } else {
                    "comment"
                };
                let checkpoint = json!({"result_id":result,"revision":revision,"signoff":signoff});
                p.insert("checkpoint".into(), checkpoint);
            }
            Some(Invocation::mutation("question.ask", p, true))
        }
        Question::Show { id } => Some(show(*id)),
        _ => None,
    })
}
pub async fn question(ctx: &Ctx, c: &Question) -> Result<Value> {
    match c {
        Question::Wait {
            id,
            timeout,
            interval,
        } => {
            let deadline = Instant::now() + Duration::from_secs(*timeout);
            loop {
                let value = invoke(ctx, &show(*id)).await?;
                match state(&value) {
                    Some("answered") => return Ok(value),
                    Some("pending" | "open") => {}
                    _ => {
                        let mut e =
                            error("question_closed", "The question closed without an answer");
                        e["question"] = value;
                        return Err(e);
                    }
                }
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    let mut e = error(
                        "wait_timeout",
                        &format!(
                            "Not answered within {timeout}s; the question stays open. `{} question wait {id}` waits again",
                            crate::program()
                        ),
                    );
                    e["question"] = value;
                    return Err(e);
                }
                tokio::time::sleep(left.min(Duration::from_secs(*interval))).await;
            }
        }
        Question::Other(rest) => other(ctx, "question", rest).await,
        _ => invoke(ctx, &question_invocation(c)?.expect("typed question")).await,
    }
}

// ---- wait ------------------------------------------------------------------

#[derive(Subcommand)]
pub enum Wait {
    /// Register an H4 wait for your attempt (`--request` is the lifecycle request JSON).
    Register {
        #[arg(long, value_name = "FILE|-")]
        request: String,
    },
    /// Inspect your attempt's wait.
    Inspect {
        #[arg(long, value_name = "FILE|-")]
        request: String,
    },
    /// Acknowledge a continuation of your attempt's wait.
    Ack {
        #[arg(long, value_name = "FILE|-")]
        request: String,
    },
    /// List waits (in a sandbox, your attempt's own).
    List,
    /// Show one wait (in a sandbox, one of your attempt's).
    Show { id: Uuid },
    #[command(external_subcommand)]
    Other(Vec<String>),
}
pub fn wait_invocation(c: &Wait) -> Result<Option<Invocation>> {
    Ok(Some(match c {
        Wait::Register { request } => {
            Invocation::mutation("wait.register", input::object_source(request)?, false)
        }
        Wait::Ack { request } => {
            Invocation::mutation("wait.ack", input::object_source(request)?, false)
        }
        Wait::Inspect { request } => {
            Invocation::read("wait.inspect", input::object_source(request)?)
        }
        Wait::List => Invocation::read("wait.list", Map::new()),
        Wait::Show { id } => Invocation::read("wait.show", obj(json!({"wait_id":id}))),
        Wait::Other(_) => return Ok(None),
    }))
}
pub async fn wait(ctx: &Ctx, c: &Wait) -> Result<Value> {
    match wait_invocation(c)? {
        Some(inv) => invoke(ctx, &inv).await,
        None => match c {
            Wait::Other(rest) => other(ctx, "wait", rest).await,
            _ => unreachable!(),
        },
    }
}

// ---- message ---------------------------------------------------------------

/// A mailbox: `task` (your own task's), `task:ID` (a task in your project),
/// `session` (your own session's), `supervisor` (the current supervisor
/// conversation, from `whoami`) or `supervisor:CONVERSATION_ID`, or any
/// MailboxRecipient as `--to-json`.
#[derive(Args, Clone)]
pub struct To {
    #[arg(
        long,
        default_value = "task",
        value_name = "task|task:ID|session|supervisor|supervisor:CONVERSATION_ID"
    )]
    pub to: String,
    /// An agent-access MailboxRecipient object.
    #[arg(long, value_name = "JSON")]
    pub to_json: Option<String>,
}
#[derive(Subcommand)]
pub enum Message {
    /// Send a message (`-` reads the body from stdin).
    Send {
        body: String,
        #[command(flatten)]
        to: To,
        /// Continue a thread (a supervisor message always uses the conversation).
        #[arg(long)]
        thread: Option<Uuid>,
    },
    /// Read a mailbox page.
    Inbox {
        #[command(flatten)]
        to: To,
        #[arg(long, default_value = "0")]
        after: String,
        #[arg(long, default_value_t = 32, value_parser = clap::value_parser!(u8).range(1..=32))]
        limit: u8,
        #[arg(long)]
        thread: Option<Uuid>,
    },
    /// Read one message body, in a bounded chunk.
    Body {
        message: Uuid,
        #[command(flatten)]
        to: To,
        #[arg(long, default_value = "0")]
        offset: String,
        #[arg(long, default_value_t = 16384, value_parser = clap::value_parser!(u16).range(1..=16384))]
        max_bytes: u16,
    },
    /// Acknowledge a message as received (or `--read`).
    Ack {
        message: Uuid,
        #[command(flatten)]
        to: To,
        #[arg(long)]
        read: bool,
    },
    #[command(external_subcommand)]
    Other(Vec<String>),
}
/// The recipient; `identity` is the `whoami` of an agent (needed for task mailboxes).
pub fn recipient(to: &To, identity: Option<&Value>) -> Result<Value> {
    if let Some(raw) = &to.to_json {
        let v: Value = serde_json::from_str::<crate::json::UniqueJson>(raw)
            .map(|v| v.0)
            .map_err(|_| invalid("--to-json is a MailboxRecipient JSON object"))?;
        return v
            .is_object()
            .then_some(v)
            .ok_or_else(|| invalid("--to-json is a MailboxRecipient JSON object"));
    }
    let (kind, id) = to
        .to
        .split_once(':')
        .map_or((to.to.as_str(), None), |(k, i)| (k, Some(i)));
    let parse = |i: &str| {
        i.parse::<Uuid>()
            .map_err(|_| invalid("A mailbox ID is a UUID"))
    };
    let me =
        || {
            identity.filter(|v| v["principal"] == "agent").ok_or_else(|| {
            invalid("Owner mode addresses a mailbox with --to-json or supervisor:CONVERSATION_ID")
        })
        };
    match (kind, id) {
        ("supervisor", Some(c)) => {
            Ok(json!({"kind":"global_supervisor","conversation_id":parse(c)?}))
        }
        ("supervisor", None) => match me()?["supervisor_conversation_id"].as_str() {
            Some(c) => Ok(json!({"kind":"global_supervisor","conversation_id":parse(c)?})),
            None => Err(invalid(
                "No supervisor conversation is open; use `supervisor:CONVERSATION_ID` (the conversation of a supervisor message you received)",
            )),
        },
        ("session", None) => {
            let me = me()?;
            if !me["session_generation"].is_u64() {
                return Err(invalid(
                    "This server's whoami has no session_generation; address the session with --to-json",
                ));
            }
            Ok(
                json!({"kind":"session","workspace_id":me["workspace_id"],"project_id":me["project_id"],
                "task_id":me["task_id"],"session_id":me["session_id"],"attempt_id":me["attempt_id"],
                "generation":me["session_generation"]}),
            )
        }
        ("task", id) => {
            let me = me()?;
            let task = match id {
                Some(i) => json!(parse(i)?),
                None => me["task_id"].clone(),
            };
            Ok(
                json!({"kind":"task","workspace_id":me["workspace_id"],"project_id":me["project_id"],"task_id":task}),
            )
        }
        _ => Err(invalid(
            "--to is task, task:ID, session, supervisor or supervisor:CONVERSATION_ID",
        )),
    }
}
fn needs_identity(to: &To) -> bool {
    to.to_json.is_none()
        && (["task", "session", "supervisor"].contains(&to.to.as_str())
            || to.to.starts_with("task:"))
}
pub fn message_invocation(c: &Message, identity: Option<&Value>) -> Result<Option<Invocation>> {
    Ok(Some(match c {
        Message::Send { body, to, thread } => {
            let recipient = recipient(to, identity)?;
            let thread = match recipient["conversation_id"].as_str() {
                Some(c) => json!(c),
                None => json!(thread.unwrap_or_else(Uuid::new_v4)),
            };
            let p = obj(
                json!({"message_id":Uuid::new_v4(),"thread_id":thread,"recipient":recipient,"body":input::text(body)?}),
            );
            Invocation::mutation("message.send", p, true)
        }
        Message::Inbox {
            to,
            after,
            limit,
            thread,
        } => {
            let mut p =
                obj(json!({"recipient":recipient(to, identity)?,"after":after,"limit":limit}));
            put(&mut p, "thread_id", *thread);
            Invocation::read("message.inbox", p)
        }
        Message::Body {
            message,
            to,
            offset,
            max_bytes,
        } => Invocation::read(
            "message.body",
            obj(
                json!({"recipient":recipient(to, identity)?,"message_id":message,"offset":offset,"max_bytes":max_bytes}),
            ),
        ),
        Message::Ack { message, to, read } => Invocation::mutation(
            "message.ack",
            obj(
                json!({"recipient":recipient(to, identity)?,"message_id":message,
                "disposition":if *read {"read"} else {"received"}}),
            ),
            true,
        ),
        Message::Other(_) => return Ok(None),
    }))
}
pub async fn message(ctx: &Ctx, c: &Message) -> Result<Value> {
    let to = match c {
        Message::Send { to, .. }
        | Message::Inbox { to, .. }
        | Message::Body { to, .. }
        | Message::Ack { to, .. } => to,
        Message::Other(rest) => return other(ctx, "message", rest).await,
    };
    let identity = if ctx.mode == Mode::Channel && needs_identity(to) {
        Some(surface::whoami(ctx).await?)
    } else {
        None
    };
    let inv = message_invocation(c, identity.as_ref())?.expect("typed message");
    invoke(ctx, &inv).await
}

// ---- conversation ----------------------------------------------------------

/// A message position as `before` accepts it: `N` or `N.M`, from 1.
fn before_cursor(value: &str) -> std::result::Result<String, String> {
    position(value, false)
}
/// A message position as `after` accepts it: `0`, `N` or `N.M`.
fn after_cursor(value: &str) -> std::result::Result<String, String> {
    position(value, true)
}
fn position(value: &str, zero: bool) -> std::result::Result<String, String> {
    let number = |part: &str| {
        !part.is_empty()
            && part.len() <= 19
            && !part.starts_with('0')
            && part.bytes().all(|b| b.is_ascii_digit())
    };
    let ok = match value.split_once('.') {
        Some((a, b)) => number(a) && number(b),
        None => number(value) || (zero && value == "0"),
    };
    ok.then(|| value.to_string())
        .ok_or_else(|| "a message cursor, as a message prints it".into())
}

#[derive(Subcommand)]
pub enum Conversation {
    /// Read a supervisor conversation's messages (its id is the `id` of a row of
    /// `aq supervisor list`). A conversation's `revision` is not a message count.
    Messages(ConversationMessages),
    #[command(external_subcommand)]
    Other(Vec<String>),
}
#[derive(Args)]
pub struct ConversationMessages {
    /// The conversation: the `id` of a supervisor in `aq supervisor list`.
    #[arg(long)]
    pub conversation_id: Uuid,
    /// How many messages (at most 16, the server's page).
    #[arg(long, value_parser = clap::value_parser!(u8).range(1..=16))]
    pub limit: Option<u8>,
    /// The page of messages before this cursor (a message's cursor).
    #[arg(long, value_parser = before_cursor, conflicts_with = "after")]
    pub before: Option<String>,
    /// The page of messages after this cursor (`0` is the start).
    #[arg(long, value_parser = after_cursor, conflicts_with = "before")]
    pub after: Option<String>,
}
pub fn conversation_invocation(c: &Conversation) -> Result<Option<Invocation>> {
    Ok(Some(match c {
        Conversation::Messages(a) => {
            let mut p = obj(json!({"conversation_id":a.conversation_id}));
            put(&mut p, "limit", a.limit);
            put(&mut p, "before", a.before.as_ref());
            put(&mut p, "after", a.after.as_ref());
            Invocation::read("conversation.messages", p)
        }
        Conversation::Other(_) => return Ok(None),
    }))
}
pub async fn conversation(ctx: &Ctx, c: &Conversation) -> Result<Value> {
    match conversation_invocation(c)? {
        Some(inv) => invoke(ctx, &inv).await,
        None => match c {
            Conversation::Other(rest) => other(ctx, "conversation", rest).await,
            _ => unreachable!(),
        },
    }
}

// ---- operation -------------------------------------------------------------

#[derive(Subcommand)]
pub enum Operation {
    /// Inspect an operation by its ID (read-only; never resends it).
    Show { id: Uuid },
    #[command(external_subcommand)]
    Other(Vec<String>),
}
pub async fn operation(ctx: &Ctx, c: &Operation) -> Result<Value> {
    match c {
        Operation::Show { id } => {
            invoke(
                ctx,
                &Invocation::read("operation.show", obj(json!({"operation_id":id}))),
            )
            .await
        }
        Operation::Other(rest) => other(ctx, "operation", rest).await,
    }
}

#[derive(Subcommand)]
pub enum Settings {
    /// List settings keys and revisions.
    List {
        #[arg(long)]
        prefix: Option<String>,
        #[arg(long)]
        project_id: Option<Uuid>,
        #[arg(long, value_parser = ["units", "fields"])]
        depth: Option<String>,
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..=200))]
        limit: Option<u16>,
        #[arg(long)]
        after: Option<String>,
    },
    /// Read a setting and its revision.
    Get {
        key: String,
        #[arg(long)]
        after: Option<String>,
    },
    /// Set a setting using the revision returned by get.
    Set {
        key: String,
        #[arg(long)]
        expected_revision: String,
        /// Read Markdown from a file or stdin (-).
        #[arg(long, required_unless_present = "value", conflicts_with = "value")]
        value_file: Option<String>,
        /// Pass a JSON value, for example null to delete a document.
        #[arg(long)]
        value: Option<String>,
        #[arg(long)]
        operation_id: Option<Uuid>,
        #[arg(long)]
        reason: Option<String>,
    },
    #[command(external_subcommand)]
    Other(Vec<String>),
}

pub async fn settings(ctx: &Ctx, command: &Settings) -> Result<Value> {
    let invocation = match command {
        Settings::List {
            prefix,
            project_id,
            depth,
            limit,
            after,
        } => {
            let mut params = Map::new();
            put(&mut params, "prefix", prefix.as_ref());
            put(&mut params, "project_id", *project_id);
            put(&mut params, "depth", depth.as_ref());
            put(&mut params, "limit", *limit);
            put(&mut params, "after", after.as_ref());
            Invocation::read("settings.list", params)
        }
        Settings::Get { key, after } => {
            let mut params = obj(json!({"key": key}));
            put(&mut params, "after", after.as_ref());
            Invocation::read("settings.get", params)
        }
        Settings::Set {
            key,
            expected_revision,
            value_file,
            value,
            operation_id,
            reason,
        } => {
            let value = match (value_file, value) {
                (Some(path), None) => json!(input::markdown_source(path)?),
                (None, Some(value)) => {
                    serde_json::from_str::<crate::json::UniqueJson>(value)
                        .map_err(|_| invalid("--value requires a JSON value"))?
                        .0
                }
                _ => return Err(invalid("Supply either --value or --value-file")),
            };
            let mut request = Invocation::mutation(
                "settings.set",
                obj(json!({"key": key, "expected_revision": expected_revision, "value": value})),
                false,
            );
            if let Some(id) = operation_id {
                request.operation_id = Some(*id);
                request.request.insert("operation_id".into(), json!(id));
            }
            if let Some(reason) = reason {
                request = request.reason(reason);
            }
            request
        }
        Settings::Other(rest) => return other(ctx, "settings", rest).await,
    };
    invoke(ctx, &invocation).await
}
