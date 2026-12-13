//! Safe task-reference spans for owner chat. Callers must supply a complete,
//! authorized catalog; a partial catalog cannot establish prefix uniqueness.
use serde::Serialize;
use uuid::Uuid;

#[derive(Clone, Debug)]
pub struct Task {
    pub project_id: Uuid,
    pub task_id: Uuid,
    pub title: String,
}

/// Half-open UTF-16 offsets into the original message (JavaScript string indices).
/// Titles are text, never HTML. The UI builds its own route from the typed IDs.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Reference {
    pub start: usize,
    pub end: usize,
    pub project_id: Uuid,
    pub task_id: Uuid,
    pub title: String,
}

fn target(token: &str) -> Option<(Option<Uuid>, String)> {
    let token = token.strip_prefix('#').unwrap_or(token);
    let token = token
        .strip_prefix("task:")
        .or_else(|| token.strip_prefix("aq:"))
        .unwrap_or(token);
    let (project, id) = match token.split_once('/') {
        Some((project, id)) => (Some(project.parse::<Uuid>().ok()?), id),
        None => (None, token),
    };
    let id = id.to_ascii_lowercase();
    let canonical = Uuid::parse_str(&id)
        .ok()
        .is_some_and(|u| u.to_string() == id && !u.is_nil());
    let prefix = (8..32).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_hexdigit())
        || (8..36).contains(&id.len())
            && id.bytes().enumerate().all(|(i, b)| {
                if [8, 13, 18, 23].contains(&i) {
                    b == b'-'
                } else {
                    b.is_ascii_hexdigit()
                }
            });
    (canonical || prefix).then_some((project, id))
}

fn token_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-' | ':' | '/' | '#')
}

/// Bare UUIDs, 8–31 hexadecimal prefix characters, `#id`, `task:id`,
/// `aq:id`, and `task:project-uuid/id`. Unknown/ambiguous tokens stay text.
pub fn resolve(body: &str, tasks: &[Task]) -> Vec<Reference> {
    let ids: Vec<_> = tasks
        .iter()
        .map(|task| {
            (
                task,
                task.task_id.to_string(),
                task.task_id.simple().to_string(),
            )
        })
        .collect();
    let mut references = Vec::new();
    let mut offset = 0;
    for token in body.split_inclusive(|c: char| !token_char(c)) {
        let text = token
            .trim_end_matches(|c: char| !token_char(c))
            .trim_end_matches(':');
        if let Some((project, id)) = target(text) {
            let mut matches = ids.iter().filter(|(task, canonical, compact)| {
                project.is_none_or(|p| p == task.project_id)
                    && (canonical.starts_with(&id) || !id.contains('-') && compact.starts_with(&id))
            });
            if let Some((task, _, _)) = matches.next()
                && matches.next().is_none()
            {
                let start = body[..offset].encode_utf16().count();
                references.push(Reference {
                    start,
                    end: start + text.encode_utf16().count(),
                    project_id: task.project_id,
                    task_id: task.task_id,
                    title: task.title.chars().take(256).collect(),
                });
                if references.len() == 64 {
                    break;
                }
            }
        }
        offset += token.len();
    }
    references
}

#[cfg(test)]
mod tests;
