//! A research task's structured output: the JSON file [`OUTPUT_PATH`] in the
//! task's pushed commit, which the server reads through aq-git.
//!
//! The file is one JSON object. A task that produces items writes
//! `{"items": [...]}`, a score task `{"score": <finite number>}` and a policy
//! revision `{"policy": "<Markdown>"}`. Other fields are ignored.
use serde_json::{Map, Value};

/// The output file's path in a task's pushed commit.
pub const OUTPUT_PATH: &str = ".aq/research/output.json";
/// The most bytes of the output file the server reads.
pub const OUTPUT_MAX_BYTES: usize = 1024 * 1024;

/// One parsed output file, by what the task was asked to produce.
#[derive(Debug, Clone, PartialEq)]
pub enum Output {
    Items(Vec<Value>),
    Score(f64),
    Policy(String),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OutputError {
    #[error("the output file is {0} bytes, over the limit of {OUTPUT_MAX_BYTES}")]
    TooLarge(usize),
    #[error("the output file is not JSON: {0}")]
    Json(String),
    #[error("the output file is not a JSON object")]
    NotAnObject,
    #[error("the output file has no `{0}` field")]
    Missing(&'static str),
    #[error("the output file's `{field}` is not {expected}")]
    WrongType {
        field: &'static str,
        expected: &'static str,
    },
    /// Reading the file, before any parse.
    #[error("the task has no pushed commit")]
    NotPushed,
    #[error("the task's pushed commit has no output file")]
    NotFound,
    #[error("the output file is over the read limit of {limit} bytes")]
    OverLimit { limit: u64 },
    #[error("the output file could not be read")]
    Unavailable,
}

pub fn parse_items(bytes: &[u8]) -> Result<Vec<Value>, OutputError> {
    match field(&mut object(bytes)?, "items")? {
        Value::Array(items) => Ok(items),
        _ => Err(OutputError::WrongType {
            field: "items",
            expected: "an array",
        }),
    }
}

/// A finite number only: strings, `NaN`, infinities and out-of-range numbers
/// are refused.
pub fn parse_score(bytes: &[u8]) -> Result<f64, OutputError> {
    match field(&mut object(bytes)?, "score")? {
        Value::Number(number) => number.as_f64().filter(|score| score.is_finite()),
        _ => None,
    }
    .ok_or(OutputError::WrongType {
        field: "score",
        expected: "a finite number",
    })
}

pub fn parse_policy(bytes: &[u8]) -> Result<String, OutputError> {
    match field(&mut object(bytes)?, "policy")? {
        Value::String(policy) => Ok(policy),
        _ => Err(OutputError::WrongType {
            field: "policy",
            expected: "a string",
        }),
    }
}

fn object(bytes: &[u8]) -> Result<Map<String, Value>, OutputError> {
    if bytes.len() > OUTPUT_MAX_BYTES {
        return Err(OutputError::TooLarge(bytes.len()));
    }
    match serde_json::from_slice(bytes).map_err(|e| OutputError::Json(e.to_string()))? {
        Value::Object(object) => Ok(object),
        _ => Err(OutputError::NotAnObject),
    }
}

/// A present, non-null field.
fn field(object: &mut Map<String, Value>, name: &'static str) -> Result<Value, OutputError> {
    match object.remove(name) {
        None | Some(Value::Null) => Err(OutputError::Missing(name)),
        Some(value) => Ok(value),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_score_refuses_nan_infinity_strings_and_missing_field() {
        assert_eq!(parse_score(br#"{"score": 0.75}"#), Ok(0.75));
        assert_eq!(parse_score(br#"{"score": -3, "notes": "x"}"#), Ok(-3.0));
        for refused in [
            &br#"{"score": NaN}"#[..],
            br#"{"score": Infinity}"#,
            br#"{"score": -Infinity}"#,
            br#"{"score": 1e999}"#,
        ] {
            assert!(
                matches!(parse_score(refused), Err(OutputError::Json(_))),
                "{}",
                String::from_utf8_lossy(refused)
            );
        }
        for string in ["NaN", "Infinity", "0.5"] {
            let bytes = serde_json::to_vec(&json!({ "score": string })).unwrap();
            assert_eq!(
                parse_score(&bytes),
                Err(OutputError::WrongType {
                    field: "score",
                    expected: "a finite number"
                })
            );
        }
        assert_eq!(
            parse_score(br#"{"scores": 1}"#),
            Err(OutputError::Missing("score"))
        );
        assert_eq!(
            parse_score(br#"{"score": null}"#),
            Err(OutputError::Missing("score"))
        );
        assert_eq!(parse_score(b"[1]"), Err(OutputError::NotAnObject));
        assert!(matches!(parse_score(b"{"), Err(OutputError::Json(_))));
    }

    #[test]
    fn parse_items_and_policy_read_their_field() {
        assert_eq!(
            parse_items(br#"{"items": [{"a": 1}, "b"]}"#),
            Ok(vec![json!({"a": 1}), json!("b")])
        );
        assert_eq!(parse_items(br#"{"items": []}"#), Ok(vec![]));
        assert_eq!(
            parse_items(br#"{"items": {"a": 1}}"#),
            Err(OutputError::WrongType {
                field: "items",
                expected: "an array"
            })
        );
        assert_eq!(
            parse_policy(br##"{"policy": "# Loop"}"##),
            Ok("# Loop".into())
        );
        assert_eq!(
            parse_policy(br#"{"policy": 3}"#),
            Err(OutputError::WrongType {
                field: "policy",
                expected: "a string"
            })
        );
        assert_eq!(parse_policy(br#"{}"#), Err(OutputError::Missing("policy")));
    }

    #[test]
    fn output_over_the_read_limit_is_refused() {
        let mut bytes = br#"{"policy": ""#.to_vec();
        bytes.resize(OUTPUT_MAX_BYTES, b'x');
        bytes.extend_from_slice(br#""}"#);
        assert_eq!(
            parse_policy(&bytes),
            Err(OutputError::TooLarge(bytes.len()))
        );
    }
}
