//! Planning one batch: the tasks a [`BatchSpec`] creates, their ids and the
//! chunks of graph operations the server posts them in.
//!
//! The plan is a pure function of the batch id and its spec, so a server that
//! crashed between chunks plans the same ids and chunks again and resumes at
//! the first chunk it had not posted.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

/// Replaced by the item's JSON in a template's title and body.
pub const ITEM_PLACEHOLDER: &str = "{{item}}";
/// Replaced by the run task's id in a score template's title and body.
pub const RUN_TASK_PLACEHOLDER: &str = "{{run_task}}";
/// Bytes counted for each graph operation besides its task's own text: the
/// envelope of a task creation (ids, kind, project) or a whole `blocks` edge.
pub const OPERATION_ENVELOPE_BYTES: usize = 1024;

/// The text of the tasks one side of a batch creates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Template {
    pub title: String,
    pub body: String,
    pub acceptance_criteria: String,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub labels: Vec<String>,
}

/// What `research.batch.start` asks for: one run task per item and, with a
/// score template, one score task per run task.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchSpec {
    /// An opaque label the policy chooses; the server gives it no meaning.
    pub stage: String,
    pub run: Template,
    #[serde(default)]
    pub score: Option<Template>,
    #[serde(default)]
    pub items: Vec<Value>,
    /// The task whose pushed commit the run tasks start from.
    #[serde(default)]
    pub base_task: Option<Uuid>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    Run,
    Score,
}

impl TaskKind {
    /// The spelling stored in `research_tasks.kind`.
    pub fn as_str(self) -> &'static str {
        match self {
            TaskKind::Run => "run",
            TaskKind::Score => "score",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "run" => Some(TaskKind::Run),
            "score" => Some(TaskKind::Score),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedTask {
    pub id: Uuid,
    pub item_index: u32,
    pub kind: TaskKind,
    /// A score task's run task.
    pub pair_run: Option<Uuid>,
    /// The task whose pushed commit this task starts from.
    pub base_task: Option<Uuid>,
}

/// A planned task's text, with its template's placeholders replaced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RenderedTask {
    pub title: String,
    pub body: String,
    pub acceptance_criteria: String,
    pub role: Option<String>,
    pub labels: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PlanError {
    #[error("the batch has {0} items, more than a batch can number")]
    TooManyItems(usize),
    #[cfg(feature = "research_loops")]
    #[error("stage must be 1 to 256 bytes and contain no NUL")]
    InvalidStage,
    #[cfg(feature = "research_loops")]
    #[error("chunk {chunk_index} does not form a valid Graph mutation")]
    InvalidGraphChunk { chunk_index: usize },
    #[cfg(feature = "research_loops")]
    #[error("research storage or project binding is unavailable")]
    Unavailable,
    #[error(
        "item {item_index} needs {ops} operations and {bytes} bytes, over the chunk limit of \
         {max_ops} operations and {max_bytes} bytes"
    )]
    ItemOverLimit {
        item_index: u32,
        ops: usize,
        bytes: usize,
        max_ops: usize,
        max_bytes: usize,
    },
}

/// The id of the batch that playbook run `run` names `name` in loop
/// `loop_id`: the same name in the same run is the same batch, so a repeated
/// start answers for the batch the first one created.
pub fn batch_id(loop_id: Uuid, run: &str, name: &str) -> Uuid {
    Uuid::new_v5(
        &loop_id,
        format!("aq.research.batch/{run}/{name}").as_bytes(),
    )
}

/// Deterministic: the same (batch_id, spec) always yields the same ids and chunks.
///
/// Each item plans its run task and, when the spec has a score template, the
/// score task right after it. An empty `items` plans one item with no
/// substitution. A chunk's graph operations are one per task plus one `blocks`
/// edge per pair; each chunk stays within `max_ops` operations and `max_bytes`
/// bytes (see [`chunk_bytes`]) and never splits a pair.
pub fn plan(
    batch_id: Uuid,
    spec: &BatchSpec,
    max_ops: usize,
    max_bytes: usize,
) -> Result<Vec<Vec<PlannedTask>>, PlanError> {
    let count = spec.items.len().max(1);
    let count = u32::try_from(count).map_err(|_| PlanError::TooManyItems(count))?;
    let mut chunks = Vec::new();
    let mut chunk = Vec::new();
    let (mut ops, mut bytes) = (0usize, 0usize);
    for item_index in 0..count {
        let pair = pair(batch_id, spec, item_index);
        let (pair_ops, pair_bytes) = (operations(&pair), chunk_bytes(spec, &pair));
        if pair_ops > max_ops || pair_bytes > max_bytes {
            return Err(PlanError::ItemOverLimit {
                item_index,
                ops: pair_ops,
                bytes: pair_bytes,
                max_ops,
                max_bytes,
            });
        }
        if ops + pair_ops > max_ops || bytes + pair_bytes > max_bytes {
            chunks.push(std::mem::take(&mut chunk));
            (ops, bytes) = (0, 0);
        }
        chunk.extend(pair);
        ops += pair_ops;
        bytes += pair_bytes;
    }
    chunks.push(chunk);
    Ok(chunks)
}

/// One item's run task and, in a scored batch, its score task.
fn pair(batch_id: Uuid, spec: &BatchSpec, item_index: u32) -> Vec<PlannedTask> {
    let id = |kind: TaskKind| {
        Uuid::new_v5(
            &batch_id,
            format!("{}:{item_index}", kind.as_str()).as_bytes(),
        )
    };
    let run = PlannedTask {
        id: id(TaskKind::Run),
        item_index,
        kind: TaskKind::Run,
        pair_run: None,
        base_task: spec.base_task,
    };
    let score = spec.score.as_ref().map(|_| PlannedTask {
        id: id(TaskKind::Score),
        item_index,
        kind: TaskKind::Score,
        pair_run: Some(run.id),
        base_task: Some(run.id),
    });
    std::iter::once(run).chain(score).collect()
}

/// The text a planned task is created with: `{{run_task}}` (score template
/// only) and then `{{item}}` replaced in title and body. `None` for a score
/// task when the spec has no score template.
pub fn render(spec: &BatchSpec, task: &PlannedTask) -> Option<RenderedTask> {
    let template = match task.kind {
        TaskKind::Run => &spec.run,
        TaskKind::Score => spec.score.as_ref()?,
    };
    let item = spec
        .items
        .get(task.item_index as usize)
        .map(|item| serde_json::to_string(item).expect("a JSON value serializes"));
    let substitute = |text: &str| {
        let text = match task.pair_run {
            Some(run) => text.replace(RUN_TASK_PLACEHOLDER, &run.to_string()),
            None => text.to_owned(),
        };
        match &item {
            Some(item) => text.replace(ITEM_PLACEHOLDER, item),
            None => text,
        }
    };
    Some(RenderedTask {
        title: substitute(&template.title),
        body: substitute(&template.body),
        acceptance_criteria: template.acceptance_criteria.clone(),
        role: template.role.clone(),
        labels: template.labels.clone(),
    })
}

/// The graph operations a chunk posts: one per task plus one `blocks` edge per
/// pair.
pub fn operations(chunk: &[PlannedTask]) -> usize {
    chunk.len() + chunk.iter().filter(|task| task.pair_run.is_some()).count()
}

/// The bytes a chunk counts against `max_bytes`: each task's rendered text as
/// JSON plus [`OPERATION_ENVELOPE_BYTES`] for every operation.
pub fn chunk_bytes(spec: &BatchSpec, chunk: &[PlannedTask]) -> usize {
    let text: usize = chunk
        .iter()
        .filter_map(|task| render(spec, task))
        .map(|rendered| serde_json::to_vec(&rendered).map_or(0, |json| json.len()))
        .sum();
    text + operations(chunk) * OPERATION_ENVELOPE_BYTES
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn template(title: &str, body: &str) -> Template {
        Template {
            title: title.into(),
            body: body.into(),
            acceptance_criteria: "write .aq/research/output.json".into(),
            role: None,
            labels: vec!["research".into()],
        }
    }

    fn spec(items: usize, scored: bool) -> BatchSpec {
        BatchSpec {
            stage: "run".into(),
            run: template("Try {{item}}", "Run the experiment {{item}}."),
            score: scored
                .then(|| template("Score {{run_task}}", "Score {{run_task}} for {{item}}")),
            items: (0..items).map(|i| json!({ "idea": i })).collect(),
            base_task: Some(Uuid::from_u128(7)),
        }
    }

    fn batch() -> Uuid {
        Uuid::from_u128(0xba7c4)
    }

    #[test]
    fn plan_is_deterministic() {
        let spec = spec(10, true);
        let first = plan(batch(), &spec, 9, 1 << 20).unwrap();
        let second = plan(batch(), &spec, 9, 1 << 20).unwrap();
        assert_eq!(first, second);
        assert_eq!(first.len(), 4);
        let other = plan(Uuid::from_u128(1), &spec, 9, 1 << 20).unwrap();
        assert_ne!(first[0][0].id, other[0][0].id, "ids depend on the batch");
        let ids: std::collections::HashSet<_> = first.iter().flatten().map(|t| t.id).collect();
        assert_eq!(ids.len(), 20, "every task has its own id");
    }

    #[test]
    fn plan_keeps_pairs_together_within_the_operation_limit() {
        let spec = spec(100, true);
        let chunks = plan(batch(), &spec, 100, usize::MAX).unwrap();
        assert_eq!(chunks.len(), 4);
        let mut next_item = 0;
        for chunk in &chunks {
            assert!(operations(chunk) <= 100, "{}", operations(chunk));
            let pairs = chunk.len() / 2;
            assert!(pairs <= 33, "{pairs} pairs");
            for pair in chunk.chunks(2) {
                let [run, score] = pair else {
                    panic!("split pair")
                };
                assert_eq!(run.kind, TaskKind::Run);
                assert_eq!(run.item_index, next_item);
                assert_eq!(run.pair_run, None);
                assert_eq!(run.base_task, spec.base_task);
                assert_eq!(score.kind, TaskKind::Score);
                assert_eq!(score.item_index, next_item);
                assert_eq!(score.pair_run, Some(run.id));
                assert_eq!(score.base_task, Some(run.id));
                next_item += 1;
            }
        }
        assert_eq!(next_item, 100);
        assert_eq!(
            chunks.iter().map(Vec::len).collect::<Vec<_>>(),
            [66, 66, 66, 2]
        );
    }

    #[test]
    fn plan_shrinks_chunks_for_large_bodies() {
        let mut spec = spec(100, true);
        let large = "x".repeat(40 * 1024);
        spec.run.body = format!("{large} {{{{item}}}}");
        spec.score.as_mut().unwrap().body = format!("{large} {{{{run_task}}}}");
        let max_bytes = 1 << 20;
        let chunks = plan(batch(), &spec, 100, max_bytes).unwrap();
        assert!(chunks.len() > 4, "{} chunks", chunks.len());
        for chunk in &chunks {
            assert!(chunk_bytes(&spec, chunk) <= max_bytes);
            assert!(operations(chunk) <= 100);
            assert_eq!(chunk.len() % 2, 0, "a pair was split");
        }
        // Greedy: a chunk ends only when the next pair would not fit.
        for pair in chunks.windows(2) {
            let mut grown = pair[0].clone();
            grown.extend_from_slice(&pair[1][..2]);
            assert!(chunk_bytes(&spec, &grown) > max_bytes);
        }
        assert_eq!(chunks.iter().map(Vec::len).sum::<usize>(), 200);

        let too_small = plan(batch(), &spec, 100, 64 * 1024).unwrap_err();
        assert!(matches!(
            too_small,
            PlanError::ItemOverLimit { item_index: 0, .. }
        ));
        let too_few_ops = plan(batch(), &spec, 2, max_bytes).unwrap_err();
        assert!(matches!(
            too_few_ops,
            PlanError::ItemOverLimit { ops: 3, .. }
        ));
    }

    #[test]
    fn plan_with_no_items_is_one_run_task() {
        let spec = spec(0, false);
        let chunks = plan(batch(), &spec, 100, 1 << 20).unwrap();
        assert_eq!(chunks.len(), 1);
        let [task] = chunks[0].as_slice() else {
            panic!("{chunks:?}")
        };
        assert_eq!(task.kind, TaskKind::Run);
        assert_eq!(task.item_index, 0);
        assert_eq!(task.pair_run, None);
        assert_eq!(task.base_task, spec.base_task);
        let rendered = render(&spec, task).unwrap();
        assert_eq!(rendered.title, "Try {{item}}", "no substitution");
        assert_eq!(rendered.body, "Run the experiment {{item}}.");
        assert_eq!(operations(&chunks[0]), 1);
    }

    #[test]
    fn render_substitutes_the_item_and_the_run_task() {
        let spec = spec(2, true);
        let chunks = plan(batch(), &spec, 100, 1 << 20).unwrap();
        let [run, score, ..] = chunks[0].as_slice() else {
            panic!()
        };
        let rendered = render(&spec, run).unwrap();
        assert_eq!(rendered.title, r#"Try {"idea":0}"#);
        assert_eq!(rendered.body, r#"Run the experiment {"idea":0}."#);
        assert_eq!(rendered.labels, ["research"]);
        let rendered = render(&spec, score).unwrap();
        assert_eq!(rendered.title, format!("Score {}", run.id));
        assert_eq!(
            rendered.body,
            format!(r#"Score {} for {{"idea":0}}"#, run.id)
        );
        let unscored = BatchSpec {
            score: None,
            ..spec.clone()
        };
        assert_eq!(render(&unscored, score), None);
    }

    #[test]
    fn spec_round_trips_through_json() {
        let spec = spec(3, true);
        let value = serde_json::to_value(&spec).unwrap();
        assert_eq!(serde_json::from_value::<BatchSpec>(value).unwrap(), spec);
        let minimal: BatchSpec = serde_json::from_value(json!({
            "stage": "plan",
            "run": { "title": "t", "body": "b", "acceptance_criteria": "a" }
        }))
        .unwrap();
        assert_eq!(minimal.items, Vec::<Value>::new());
        assert_eq!(minimal.score, None);
        assert_eq!(
            TaskKind::parse(TaskKind::Score.as_str()),
            Some(TaskKind::Score)
        );
    }
}
