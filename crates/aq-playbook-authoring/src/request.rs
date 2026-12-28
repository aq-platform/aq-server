//! The workspace an authoring agent is given, and the internal work request
//! that carries it (spec 0013 §4.2). Everything here is the server's own
//! copy; nothing is read back from the agent's directory except its outcome.
use crate::{Config, Error, Result, SourceRecord};
use aq_internal_work::{
    Affected, AgentWork, AnswerShape, NO_DEADLINE_MS, NO_OUTPUT_LIMIT, Purpose, Request, limit_or,
};
use aq_playbooks_compiler::{docs, draft};
use aq_playbooks_model::{Artifact, Registry};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// What every authoring agent is told, whatever the source is about.
pub const INSTRUCTIONS: &str = "\
You turn a document its owner wrote in plain language into a playbook that does what the document says.

Your workspace holds everything you need:
- source.md is the owner's document; required/ holds the owner's mandatory tests.
- GUIDE.md says how to work, step by step. Read it first and follow it exactly.
- LANGUAGE.md describes every part of a draft; CATALOG.md describes every command and event you may use.
- record.json, catalog.json and facts.json are the host's; never change them.
- examples/ holds complete worked workspaces.
- previous.artifact.json and previous/ are there when a playbook from an earlier version of the document is in effect.

Write draft.json and the cases under cases/. When part of the document belongs in a child playbook, \
put its draft.json and cases/ in children/<name>/ and call it by name in wait mode from the parent. \
A child has its own purpose and no triggers. Use source.md for source-map lines in every draft. \
Check the drafts and cases with the aq-playbooks tool, run from this directory. \
Every case under previous/cases/ stays a case of the new playbook: the server runs the ones you do not write again \
against your draft, and when one no longer passes it asks the owner instead of saving. When the document's change \
deliberately alters a case, write it again under the same name with its new expectation. The same rule applies to \
cases of each child you keep, supplied under previous/children/<name>/cases/. \
There is nobody to ask while you work. When the document can be read in two ways that would act differently, or names \
something the host does not offer, do not guess: end with `aq-playbooks ask`. When the document cannot be turned into a \
playbook at all, end with `aq-playbooks unable`. Otherwise end with `aq-playbooks save`. End exactly once, and only \
through one of those three commands; never write out/outcome.json yourself.";

/// Scoped recompiles preserve wording that the owner did not change.
fn instructions() -> String {
    let mut text = INSTRUCTIONS.to_owned();
    if cfg!(feature = "scoped_playbooks") {
        text.push_str("\nCompare source.md with previous/source.md and previous.artifact.json. Keep the exact literal values of every step the description did not change, including call inputs. Do the same for child playbooks.\n");
    }
    text
}

/// JSON Schema of `out/outcome.json` as internal work checks it. The engine's
/// own strict reading of the outcome follows, on the server.
pub const OUTCOME_SCHEMA: &str = r#"{"type":"object","required":["kind"],"properties":{"kind":{"enum":["saved","question","unable"]}}}"#;

/// The playbook in effect when a run starts, in the terms an agent reads.
#[derive(Clone, Debug, PartialEq)]
pub struct PreviousPlaybook {
    pub artifact: Artifact,
    /// The document it was authored from, when the server still has it.
    pub markdown: Option<String>,
    /// The cases it was saved with.
    pub cases: Vec<Value>,
}

/// The record as the engine's tools read it.
pub fn engine_record(record: &SourceRecord, facts_version: &str) -> draft::SourceRecord {
    record_for_compiler(record, facts_version, Default::default())
}

pub(crate) fn record_for_compiler(
    record: &SourceRecord,
    facts_version: &str,
    callables: BTreeMap<String, aq_playbooks_model::CallableDependency>,
) -> draft::SourceRecord {
    draft::SourceRecord {
        id: record.id.clone(),
        binding: record.binding.clone(),
        scope: record.scope.clone(),
        purpose: record.purpose.clone(),
        commands: record.commands.clone(),
        events: record.events.clone(),
        capabilities: record.capabilities.clone(),
        facts_version: facts_version.to_owned(),
        callables,
    }
}

/// The catalog a source is authored against, whole: catalog 2.14.0 for the
/// built-in `delivery` (spec 0016 §6) and `checks` sources, the pinned
/// catalog 2.2.0 for every other. With spec 0017, 2.5.0 for the routing source
/// and for a delivery record that asks the environment commands (keeping
/// 2.14.0's delivery contracts).
/// With the feature `research_loops`, catalog 2.11.0 for a source that names
/// any of its research commands or events ([`research_source`]).
pub fn pinned_catalog(record: &SourceRecord) -> Result<Registry> {
    let registry = legacy_pinned_catalog(record)?;
    #[cfg(feature = "scoped_playbooks")]
    let registry = aq_playbook_host::project_facts::extend(registry);
    Ok(registry)
}

fn legacy_pinned_catalog(record: &SourceRecord) -> Result<Registry> {
    #[cfg(feature = "research_loops")]
    if research_source(&record.commands, &record.events) {
        return catalog_2_11();
    }
    if self_healing_source(&record.commands, &record.events) {
        return catalog_2_15();
    }
    #[cfg(feature = "project_environments")]
    if environment_delivery(record) {
        return catalog_2_5_delivery();
    }
    #[cfg(feature = "project_environments")]
    if record.id == crate::builtin::ROUTING {
        return catalog_2_5();
    }
    if record.id == crate::builtin::DELIVERY || record.id == crate::builtin::CHECKS {
        return catalog_2_14();
    }
    let _ = record;
    Ok(docs::catalog_registry())
}

pub fn catalog_2_3() -> Result<Registry> {
    serde_json::from_str(docs::CATALOG_2_3_REGISTRY)
        .map_err(|_| Error::Invalid("catalog 2.3.0 does not parse".into()))
}

/// What a Host10 namespace's routing source is authored on: 2.3.0 with the
/// `work.route` its host runs ([`aq_playbook_host::qualified_route`]).
pub fn host10_routing_catalog() -> Result<Registry> {
    let mut registry = catalog_2_3()?;
    let route = aq_playbook_host::qualified_route::contract();
    (registry.commands).insert(route.name.clone(), route.clone());
    #[cfg(feature = "scoped_playbooks")]
    let registry = aq_playbook_host::project_facts::extend(registry);
    Ok(registry)
}

/// Catalog 2.9.0: 2.3.0 with the `work.read` whose facts add the task's
/// acceptance criteria and its latest result's conclusion (2.6.0), the
/// conclusion up to the result report's 4096 bytes (2.7.0), the head the
/// pull request's checks were evaluated on (2.8.0), and the head whose checks
/// failed as a plain fact a playbook can test, `failed_checks_head` (2.9.0).
pub const CATALOG_2_9_REGISTRY: &str =
    include_str!("../../../vendor/aq-host-catalog-2.9.0/registry.json");

pub fn catalog_2_9() -> Result<Registry> {
    serde_json::from_str(CATALOG_2_9_REGISTRY)
        .map_err(|_| Error::Invalid("catalog 2.9.0 does not parse".into()))
}

/// Catalog 2.14.0, the delivery and `checks` sources' (agent-run checks):
/// 2.9.0 with `branch.renumber_migrations`, the milestone fact, the facts a
/// delivery playbook needs to tell a blocked result with new input from one
/// without, the return reason `new_input` and holds under any reason code
/// (2.13.0), and `pull_request.rerun_checks` and the `work.read` whose facts add
/// `check_runs` and `checks_log`.
pub const CATALOG_2_14_REGISTRY: &str =
    include_str!("../../../vendor/aq-host-catalog-2.14.0/registry.json");
const CATALOG_2_14_NOTES: &str = include_str!("../../../vendor/aq-host-catalog-2.14.0/notes.json");

pub fn catalog_2_14() -> Result<Registry> {
    serde_json::from_str(CATALOG_2_14_REGISTRY)
        .map_err(|_| Error::Invalid("catalog 2.14.0 does not parse".into()))
}

/// The catalog a registration names its commands and events in, and its
/// capabilities: the one its source will be authored against
/// ([`pinned_catalog`]), catalog 2.11.0 when it names a research command or
/// event, catalog 2.15.0 when it names a self-healing command or recovery
/// event ([`self_healing_source`]) and the pinned catalog 2.2.0 otherwise.
pub fn registration_catalog(
    commands: &BTreeSet<String>,
    events: &BTreeSet<String>,
) -> Result<(Registry, BTreeSet<String>)> {
    #[cfg(feature = "research_loops")]
    let catalog = match research_source(commands, events) {
        true => catalog_2_11()?,
        false if self_healing_source(commands, events) => catalog_2_15()?,
        false => docs::catalog_registry(),
    };
    #[cfg(not(feature = "research_loops"))]
    let catalog = match self_healing_source(commands, events) {
        true => catalog_2_15()?,
        false => docs::catalog_registry(),
    };
    draft::retain_registry(&catalog, commands, events)
        .map_err(|e| Error::Invalid(format!("{e}; name commands and events of the catalog")))
}

/// Catalog 2.15.0 (task 3924b7cf): 2.14.0 with the self-healing commands
/// `server.deploy`, `worker.rollout.start`, `worker.slot.release`,
/// `worker.slot.recover` and `owner.escalate`, and the events
/// `aq.recovery.failure_signature` and `aq.recovery.no_progress`.
pub const CATALOG_2_15_REGISTRY: &str =
    include_str!("../../../vendor/aq-host-catalog-2.15.0/registry.json");
const CATALOG_2_15_NOTES: &str = include_str!("../../../vendor/aq-host-catalog-2.15.0/notes.json");

pub fn catalog_2_15() -> Result<Registry> {
    serde_json::from_str(CATALOG_2_15_REGISTRY)
        .map_err(|_| Error::Invalid("catalog 2.15.0 does not parse".into()))
}

/// The commands and events catalog 2.15.0 adds to 2.14.0.
pub const SELF_HEALING_COMMANDS: [&str; 5] = [
    "server.deploy",
    "worker.rollout.start",
    "worker.slot.release",
    "worker.slot.recover",
    "owner.escalate",
];
pub const SELF_HEALING_EVENTS: [&str; 2] =
    ["aq.recovery.failure_signature", "aq.recovery.no_progress"];

/// Whether a source names any of catalog 2.15.0's self-healing commands or
/// recovery events: such a source is authored against catalog 2.15.0.
pub fn self_healing_source(commands: &BTreeSet<String>, events: &BTreeSet<String>) -> bool {
    commands
        .iter()
        .any(|c| SELF_HEALING_COMMANDS.contains(&c.as_str()))
        || events
            .iter()
            .any(|e| SELF_HEALING_EVENTS.contains(&e.as_str()))
}

/// Catalog 2.11.0 (epic research-loops): 2.10.0 with the research loop
/// commands `research.batch.start`, `research.round.start`,
/// `research.loop.stop` and `research.policy.revise`, the trigger
/// `aq.research.round_started` and the batch completion event.
#[cfg(feature = "research_loops")]
pub const CATALOG_2_11_REGISTRY: &str =
    include_str!("../../../vendor/aq-host-catalog-2.11.0/registry.json");
#[cfg(feature = "research_loops")]
const CATALOG_2_11_NOTES: &str = include_str!("../../../vendor/aq-host-catalog-2.11.0/notes.json");

#[cfg(feature = "research_loops")]
pub fn catalog_2_11() -> Result<Registry> {
    serde_json::from_str(CATALOG_2_11_REGISTRY)
        .map_err(|_| Error::Invalid("catalog 2.11.0 does not parse".into()))
}

/// Whether a source names any of catalog 2.11.0's research commands or events:
/// such a source is authored against catalog 2.11.0, every other one as before.
#[cfg(feature = "research_loops")]
pub fn research_source(commands: &BTreeSet<String>, events: &BTreeSet<String>) -> bool {
    const COMMANDS: [&str; 4] = [
        "research.batch.start",
        "research.round.start",
        "research.loop.stop",
        "research.policy.revise",
    ];
    const EVENTS: [&str; 2] = ["aq.research.round_started", "aq.research.batch_completed"];
    commands.iter().any(|c| COMMANDS.contains(&c.as_str()))
        || events.iter().any(|e| EVENTS.contains(&e.as_str()))
}

/// Catalog 2.5.0 (spec 0017).
#[cfg(feature = "project_environments")]
pub const CATALOG_2_5_REGISTRY: &str =
    include_str!("../../../vendor/aq-host-catalog-2.5.0/registry.json");
#[cfg(feature = "project_environments")]
const CATALOG_2_5_NOTES: &str = include_str!("../../../vendor/aq-host-catalog-2.5.0/notes.json");

/// Catalog 2.5.0 whole: the routing source's (spec 0017 §5.4), whose
/// `work.read` and `work.route` carry the environment.
#[cfg(feature = "project_environments")]
pub fn catalog_2_5() -> Result<Registry> {
    serde_json::from_str(CATALOG_2_5_REGISTRY)
        .map_err(|_| Error::Invalid("catalog 2.5.0 does not parse".into()))
}

/// The built-in delivery record of a namespace that serves environments
/// ([`crate::builtin::delivery`]).
#[cfg(feature = "project_environments")]
fn environment_delivery(record: &SourceRecord) -> bool {
    record.id == crate::builtin::DELIVERY && record.commands.contains("environment.build")
}

/// The delivery source's catalog 2.5.0: the environment commands and events
/// added, every 2.3.0 contract it uses unchanged and 2.13.0's delivery
/// contracts (the 2.5.0 `work.read` adds the routing facts of spec 0017 §5.4).
#[cfg(feature = "project_environments")]
pub fn catalog_2_5_delivery() -> Result<Registry> {
    let mut catalog = catalog_2_5()?;
    let mut v2_14 = catalog_2_14()?;
    for name in DELIVERY_2_14 {
        let contract = v2_14.commands.remove(name);
        catalog
            .commands
            .extend(contract.map(|c| (name.to_owned(), c)));
    }
    Ok(catalog)
}

/// The contracts catalogs 2.13.0 and 2.14.0 add to or change for delivery.
#[cfg(feature = "project_environments")]
const DELIVERY_2_14: [&str; 5] = [
    "work.read",
    "work.return",
    "work.hold",
    "branch.renumber_migrations",
    "pull_request.rerun_checks",
];

/// `CATALOG.md` of the catalog the workspace actually uses.
fn catalog_notes(record: &SourceRecord, _catalog: &Registry) -> Result<String> {
    #[cfg(feature = "research_loops")]
    if research_source(&record.commands, &record.events) {
        return render_notes(record, _catalog, CATALOG_2_11_NOTES);
    }
    if self_healing_source(&record.commands, &record.events) {
        return render_notes(record, _catalog, CATALOG_2_15_NOTES);
    }
    #[cfg(feature = "project_environments")]
    if environment_delivery(record) {
        // 2.5.0's notes, with 2.14.0's on the delivery contracts.
        let parse = |text: &str| serde_json::from_str::<Value>(text).map_err(|_| Error::Corrupt);
        let mut notes = parse(CATALOG_2_5_NOTES)?;
        let mut v2_14 = parse(CATALOG_2_14_NOTES)?;
        for name in DELIVERY_2_14 {
            notes["commands"][name] = v2_14["commands"][name].take();
        }
        let mut text = render_notes(record, _catalog, &notes.to_string())?;
        text.push_str(include_str!("delivery_review_contract.md"));
        return Ok(text);
    }
    // A Host10 routing namespace has its own catalog (below), whose
    // work.route has no environment for 2.5.0's notes to describe.
    #[cfg(feature = "project_environments")]
    if record.id == crate::builtin::ROUTING
        && _catalog
            .commands
            .get("work.route")
            .is_some_and(|c| c.version == "2.5.0")
    {
        return render_notes(record, _catalog, CATALOG_2_5_NOTES);
    }
    if record.id == crate::builtin::DELIVERY {
        let mut text = render_notes(record, _catalog, CATALOG_2_14_NOTES)?;
        text.push_str(include_str!("delivery_review_contract.md"));
        return Ok(text);
    }
    if record.id == crate::builtin::CHECKS {
        return render_notes(record, _catalog, CATALOG_2_14_NOTES);
    }
    // Routing on a Host10 server: `host10_routing_catalog`.
    if _catalog
        .commands
        .get("work.read")
        .is_some_and(|c| c.version == "2.3.0")
    {
        let mut notes: Value =
            serde_json::from_str(docs::CATALOG_2_3_NOTES).map_err(|_| Error::Corrupt)?;
        notes["commands"]["work.route"]["input"]["balancing"] = json!(
            "What an agent must have to take the task, and how those that may are scored; leave out any field the document does not decide, and the installation's Settings apply. `qualification` is `{risk, locality, capabilities}`, all three together: the assessed `risk`; `locality`, `prefer_local` or `local_only` for local inference, else `balanced`; and `capabilities`, the tools the task requires, at most 12 distinct names of lowercase letters, digits and `_` starting with a letter. Only a model approved for that risk and every capability may take the task. `required_harnesses` and `required_providers` are strict limits, unlike `harnesses`, `providers` and `prefer`. `availability_weight`, `usage_weight`, `hard_ceiling_percent` and `stale_after_ms` replace the scoring Settings."
        );
        return render_notes(record, _catalog, &notes.to_string());
    }
    #[cfg(feature = "scoped_playbooks")]
    {
        render_notes(record, _catalog, docs::CATALOG_NOTES)
    }
    #[cfg(not(feature = "scoped_playbooks"))]
    {
        docs::catalog(&record.commands, &record.events).map_err(Error::Invalid)
    }
}

/// The compiler validates field notes against the exact catalog. Keep the
/// published base documents immutable, including for older workspaces.
fn render_notes(record: &SourceRecord, catalog: &Registry, notes: &str) -> Result<String> {
    #[cfg(feature = "scoped_playbooks")]
    let notes = &{
        let mut text: Value = serde_json::from_str(notes).map_err(|_| Error::Corrupt)?;
        if let Some(hold) = catalog.commands.get("work.hold")
            && let aq_playbooks_model::Schema::Object { properties, .. } = &hold.input
            && properties.contains_key("detail")
        {
            text["commands"]["work.hold"]["input"]["detail"] = json!(
                "Optional explanation of this hold, up to 1024 bytes. Keep the reason code in `reason`."
            );
        }
        if catalog
            .commands
            .get("work.read")
            .is_some_and(aq_playbook_host::project_facts::requested)
        {
            let observed = &mut text["commands"]["work.read"]["outcomes"]["observed"];
            let prior = observed.as_str().ok_or(Error::Corrupt)?;
            *observed = json!(format!(
                "{prior} `project_facts` reports the task's project ID, repository, `renumber_migrations`, `required_checks`, and the limits `max_returns` (times delivery may send a result back to its task) and `max_check_runs` (check runs a task may start); a limit of 0 is no limit. `longest_check_wait_ms` is the Setting that bounds every check wait, in the range of `deadline_ms` of `pull_request.await_checks`: the host ends that wait at this limit whatever longer `deadline_ms` it is given. The check list is absent when unconfigured or outside the host limits. An empty list explicitly requires no checks. A configured list has up to 64 names of at most 256 bytes each."
            ));
        }
        if let Some(prepare) = text["commands"].get_mut("branch.renumber_migrations") {
            prepare["purpose"] = json!(
                "Prepare the task branch's versions against the latest default branch. Completion arrives on `aq.delivery.completed`."
            );
            prepare["notes"] = json!([
                "Use `project_facts.renumber_migrations` to choose projects. When enabled, run before checking the PR and again on a merge conflict.",
                "The host merges the default branch and runs its trusted `.aq/prepare-versions.py` or the migration tools `scripts/renumber-migrations.py` and `scripts/migration_catalog.py`.",
                "After `published`, rerun required checks and merge using the original result's `head` as `expected_head_sha`. The host tracks the updated head. This uses no task returns."
            ]);
            prepare["outcomes"]["passed"] = json!("The versions are current. Nothing was pushed.");
            prepare["outcomes"]["published"] = json!(
                "Versions were updated and validated. The forge branch now points at the new `head`. Recheck before merging."
            );
        }
        text.to_string()
    };
    docs::catalog_with_extensions(catalog, notes, &record.commands, &record.events, &[])
        .map_err(Error::Invalid)
}

/// `catalog` kept to what the record allows (and what those commands need).
pub fn catalog_for(record: &SourceRecord, catalog: &Registry) -> Result<Registry> {
    draft::retain_registry(catalog, &record.commands, &record.events)
        .map(|(kept, _)| kept)
        .map_err(Error::Invalid)
}

fn pretty<T: serde::Serialize>(value: &T) -> Result<String> {
    let mut text = serde_json::to_string_pretty(value).map_err(|_| Error::Corrupt)?;
    text.push('\n');
    Ok(text)
}

/// A file name for a case: its place in the list and its name in letters,
/// digits and dashes.
fn case_file(index: usize, case: &Value) -> String {
    let name = case.get("name").and_then(Value::as_str).unwrap_or("case");
    let slug: String = name
        .chars()
        .map(|c| match c.is_ascii_alphanumeric() {
            true => c.to_ascii_lowercase(),
            false => '-',
        })
        .take(64)
        .collect();
    format!("{:02}-{slug}.json", index + 1)
}

/// The document and versioned facts the authoring agent reads.
pub struct WorkspaceSource<'a> {
    pub markdown: &'a str,
    pub facts: &'a BTreeMap<String, Value>,
    pub facts_version: &'a str,
}

/// Every file of the workspace, by relative path: the document, the host's
/// record, catalog and facts, the guide, the language reference, the catalog
/// in words, the worked examples and, when one is in effect, the previous
/// playbook. `facts_version` is recorded with every fact the draft reads.
pub fn workspace_files(
    record: &SourceRecord,
    source: WorkspaceSource<'_>,
    catalog: &Registry,
    previous: Option<&PreviousPlaybook>,
) -> Result<BTreeMap<String, String>> {
    workspace_files_with_callables(record, source, catalog, previous, Default::default())
}

pub(crate) fn workspace_files_with_callables(
    record: &SourceRecord,
    source: WorkspaceSource<'_>,
    catalog: &Registry,
    previous: Option<&PreviousPlaybook>,
    callables: BTreeMap<String, aq_playbooks_model::CallableDependency>,
) -> Result<BTreeMap<String, String>> {
    let WorkspaceSource {
        markdown,
        facts,
        facts_version,
    } = source;
    let mut files = BTreeMap::new();
    let mut put = |path: &str, text: String| files.insert(path.to_owned(), text);
    put(draft::SOURCE_FILE, markdown.to_owned());
    let compiler_record = record_for_compiler(record, facts_version, callables);
    put(draft::RECORD_FILE, pretty(&compiler_record)?);
    put(draft::CATALOG_FILE, pretty(&catalog_for(record, catalog)?)?);
    put(draft::FACTS_FILE, pretty(facts)?);
    put(
        "GUIDE.md",
        format!("{}\n{}", docs::GUIDE, include_str!("carry-cases.md")),
    );
    put("carry-cases.py", include_str!("carry-cases.py").to_owned());
    put("LANGUAGE.md", docs::LANGUAGE.to_owned());
    let mut notes = catalog_notes(record, catalog)?;
    if record.id == crate::builtin::ROUTING {
        notes.push_str(concat!(
            "\n## Queued task placement\n\n",
            "Use `work.route` to choose the task's level and give ordered provider and harness preferences.\n",
            "Other eligible candidates can still serve the task within its selected level and placement policy.\n",
            "Omit `hold` when authoring a new route. AQ accepts the field in older drafts as a preference.\n",
        ));
    }
    notes.push_str(&docs::callables(&compiler_record.callables));
    put("CATALOG.md", notes);
    for (path, text) in docs::example_files() {
        put(&format!("examples/{path}"), text.to_owned());
    }
    if let Some(previous) = previous {
        write_previous(&mut files, "previous", "previous.artifact.json", previous)?;
    }
    Ok(files)
}

pub(crate) fn write_previous(
    files: &mut BTreeMap<String, String>,
    directory: &str,
    artifact_path: &str,
    previous: &PreviousPlaybook,
) -> Result<()> {
    files.insert(artifact_path.into(), pretty(&previous.artifact)?);
    files.insert(
        format!("{directory}/draft.json"),
        pretty(&draft::unfill(&previous.artifact))?,
    );
    if let Some(markdown) = &previous.markdown {
        files.insert(format!("{directory}/source.md"), markdown.clone());
    }
    for (index, case) in previous.cases.iter().enumerate() {
        files.insert(
            format!("{directory}/cases/{}", case_file(index, case)),
            pretty(case)?,
        );
    }
    Ok(())
}

/// The internal work request of one authoring run of `record`.
pub fn request(record: &SourceRecord, files: BTreeMap<String, String>, config: &Config) -> Request {
    Request {
        purpose: Purpose::PlaybookCompilation,
        instructions: instructions(),
        input: String::new(),
        answer: AnswerShape::Json {
            schema: serde_json::from_str(OUTCOME_SCHEMA).unwrap_or_else(|_| json!({})),
        },
        blocking: false,
        affected: Affected {
            kind: "playbook_source".into(),
            id: record.id.clone(),
            project_id: None,
        },
        // 0 in `global.authoring_limits` is no limit.
        deadline_ms: limit_or(config.deadline_ms, NO_DEADLINE_MS),
        max_output_bytes: limit_or(config.outcome_bytes, NO_OUTPUT_LIMIT),
        escalate: true,
        profile_override: None,
        agent: Some(AgentWork {
            files,
            max_turns: config.max_turns,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SourceKind;
    use std::collections::BTreeSet;

    fn names(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    pub(crate) fn notify() -> SourceRecord {
        SourceRecord {
            id: "notify-when-ready".into(),
            kind: SourceKind::Registered,
            binding: "aq.notify-when-ready".into(),
            scope: "project".into(),
            purpose: "Ask for a description when a task has none".into(),
            judgment_purpose: Purpose::PlaybookCall,
            commands: names(&["message.send", "work.read"]),
            events: names(&["aq.work.changed"]),
            capabilities: names(&["message.send", "work.read"]),
            facts: vec![],
            callees: vec![],
            revision: 1,
        }
    }

    fn files(previous: Option<&PreviousPlaybook>) -> BTreeMap<String, String> {
        let facts = BTreeMap::from([("owner".to_string(), json!("user:owner-1"))]);
        let catalog = docs::catalog_registry();
        workspace_files(
            &notify(),
            WorkspaceSource {
                markdown: "Ask for it.\n",
                facts: &facts,
                facts_version: "v1",
            },
            &catalog,
            previous,
        )
        .unwrap()
    }

    #[test]
    fn the_workspace_offers_only_the_commands_the_record_allows() {
        let files = files(None);
        let catalog: Registry = serde_json::from_str(&files["catalog.json"]).unwrap();
        let commands: Vec<&str> = catalog.commands.keys().map(String::as_str).collect();
        assert_eq!(commands, ["message.send", "work.read"]);
        let events: Vec<&str> = catalog.events.keys().map(String::as_str).collect();
        assert_eq!(events, ["aq.work.changed"]);
        let record: draft::SourceRecord = serde_json::from_str(&files["record.json"]).unwrap();
        assert_eq!(record.facts_version, "v1");
        assert_eq!(files["source.md"], "Ask for it.\n");
        for path in ["GUIDE.md", "LANGUAGE.md", "CATALOG.md", "facts.json"] {
            assert!(files.contains_key(path), "{path}");
        }
        assert!(files["GUIDE.md"].contains("Carry cases across a command contract change"));
        assert_eq!(files["carry-cases.py"], include_str!("carry-cases.py"));
        assert!(files["CATALOG.md"].contains("work.read"));
        assert!(!files["CATALOG.md"].contains("work.route"));
        assert!(!files.contains_key("FORMAT.md"));
        assert!(files.contains_key("examples/notify-when-ready/draft.json"));
        assert!(!files.keys().any(|path| path.starts_with("previous")));
        // A name the pinned catalog lacks is refused, not left out.
        let mut wrong = notify();
        wrong.commands.insert("work.delete".into());
        let made = workspace_files(
            &wrong,
            WorkspaceSource {
                markdown: "",
                facts: &BTreeMap::new(),
                facts_version: "v1",
            },
            &docs::catalog_registry(),
            None,
        );
        assert!(matches!(made, Err(Error::Invalid(_))));
    }

    #[test]
    fn the_instructions_never_mention_routing() {
        assert!(!INSTRUCTIONS.to_lowercase().contains("rout"));
        let schema: Value = serde_json::from_str(OUTCOME_SCHEMA).unwrap();
        assert_eq!(
            schema["properties"]["kind"]["enum"],
            json!(["saved", "question", "unable"])
        );
    }

    #[test]
    fn a_second_run_gets_the_previous_playbook_and_cases() {
        let example = |name: &str| {
            let path = format!("notify-when-ready/{name}");
            let found = docs::example_files().into_iter().find(|(p, _)| *p == path);
            found.unwrap().1
        };
        let artifact: Artifact = serde_json::from_str(example("previous.artifact.json")).unwrap();
        let previous = PreviousPlaybook {
            artifact: artifact.clone(),
            markdown: Some("Before.\n".into()),
            cases: vec![json!({"name": "Task gone!"}), json!({"name": "ok"})],
        };
        let files = files(Some(&previous));
        let captured = request(&notify(), files.clone(), &Config::default());
        #[cfg(feature = "scoped_playbooks")]
        assert!(captured.instructions.contains(
            "Keep the exact literal values of every step the description did not change"
        ));
        #[cfg(not(feature = "scoped_playbooks"))]
        assert_eq!(captured.instructions, INSTRUCTIONS);
        assert!(captured.agent.unwrap().files["previous.artifact.json"].contains(&artifact.digest));
        let kept: Artifact = serde_json::from_str(&files["previous.artifact.json"]).unwrap();
        assert_eq!(kept, artifact);
        assert_eq!(files["previous/source.md"], "Before.\n");
        let draft: Value = serde_json::from_str(&files["previous/draft.json"]).unwrap();
        assert!(draft.get("entries").is_some() && draft.get("id").is_none());
        assert!(files.contains_key("previous/cases/01-task-gone-.json"));
        assert!(files.contains_key("previous/cases/02-ok.json"));
    }

    #[test]
    fn the_request_is_agent_work_internal_work_accepts() {
        let request = request(&notify(), files(None), &Config::default());
        request.validate().unwrap();
        assert_eq!(request.purpose, Purpose::PlaybookCompilation);
        assert_eq!(request.deadline_ms, 1_800_000);
        assert_eq!(request.max_output_bytes, 4_194_304);
        assert!(request.escalate && !request.blocking);
        assert_eq!(request.affected.kind, "playbook_source");
        assert_eq!(request.affected.id, "notify-when-ready");
        assert_eq!(request.agent.unwrap().max_turns, 200);
        assert_eq!(Config::default().validate(), Ok(()));
        // Limits switched off in Settings are still a request internal work
        // accepts, with no deadline, turn limit or outcome size.
        let unlimited = Config {
            deadline_ms: 0,
            max_turns: 0,
            outcome_bytes: 0,
            ..Config::default()
        };
        assert_eq!(unlimited.validate(), Ok(()));
        let request = super::request(&notify(), files(None), &unlimited);
        request.validate().unwrap();
        assert_eq!(request.deadline_ms, NO_DEADLINE_MS);
        assert_eq!(request.max_output_bytes, NO_OUTPUT_LIMIT);
        assert_eq!(request.agent.unwrap().max_turns, 0);
    }
}

#[cfg(all(test, not(feature = "scoped_playbooks")))]
mod scoped_playbooks_disabled_tests {
    #[test]
    fn historical_work_read_has_no_project_facts() {
        for record in [crate::builtin::delivery(false), crate::builtin::routing()] {
            let catalog = super::pinned_catalog(&record).unwrap();
            let schema =
                serde_json::to_value(&catalog.commands["work.read"].outcomes["observed"]).unwrap();
            assert!(schema["properties"].get("project_facts").is_none());
        }
    }
}
