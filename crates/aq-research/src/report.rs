//! What a finished batch answers the playbook that started it: the output of
//! catalog 2.11.0's `research.batch.start` (`finished` or `timed_out`), and
//! the payload of `aq.research.round_started`.
//!
//! Playbook schemas have no floats, so every score is reported in millionths
//! ([`millionths`]); the server keeps the score itself as a float.
use crate::summary::{LoopFacts, Summary};
use serde_json::{Value, json};
use uuid::Uuid;

/// `score` × 1 000 000, rounded; `None` when that does not fit an `i64`.
pub fn millionths(score: f64) -> Option<i64> {
    let scaled = (score * 1_000_000.0).round();
    // `i64::MAX as f64` rounds up to 2^63, which does not fit.
    (scaled.is_finite() && scaled >= i64::MIN as f64 && scaled < i64::MAX as f64)
        .then_some(scaled as i64)
}

/// The join's outcome: `timed_out` when the deadline closed the batch.
pub fn outcome(timed_out: bool) -> &'static str {
    if timed_out { "timed_out" } else { "finished" }
}

/// The loop's best score and task in millionths, both null before any score
/// was accepted or when the score does not fit.
fn best(facts: &LoopFacts) -> (Value, Value) {
    match (facts.best_score.and_then(millionths), facts.best_task) {
        (Some(score), Some(task)) => (json!(score), json!(task)),
        _ => (Value::Null, Value::Null),
    }
}

/// The output of a finished batch: its counts, the best scored runs and the
/// loop's facts after it. A scored run whose score does not fit in
/// millionths is left out of `top`.
pub fn output(
    batch: Uuid,
    tasks: u32,
    dropped: u32,
    summary: &Summary,
    facts: &LoopFacts,
) -> Value {
    let top: Vec<Value> = summary
        .top
        .iter()
        .filter_map(|scored| {
            millionths(scored.score).map(|score| json!({"task": scored.task, "score": score}))
        })
        .collect();
    let (best_score, best_task) = best(facts);
    json!({
        "batch": batch,
        "tasks": tasks,
        "dropped": dropped,
        "finished": summary.finished,
        "failed": summary.failed,
        "cancelled": summary.cancelled,
        "unscored": summary.unscored,
        "top": top,
        "round": facts.round,
        "best_score": best_score,
        "best_task": best_task,
        "rounds_since_improvement": facts.rounds_since_improvement,
    })
}

/// The payload of `aq.research.round_started` for round `round` of a loop
/// whose facts were `facts` when the round was started.
pub fn round_started(project: Uuid, loop_id: Uuid, round: u32, facts: &LoopFacts) -> Value {
    let (best_score, best_task) = best(facts);
    json!({
        "project": project,
        "loop": loop_id,
        "round": round,
        "best_score": best_score,
        "best_task": best_task,
        "rounds_since_improvement": facts.rounds_since_improvement,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::summary::Scored;

    #[test]
    fn scores_are_rounded_millionths_and_refused_when_they_do_not_fit() {
        assert_eq!(millionths(1.25), Some(1_250_000));
        assert_eq!(millionths(-0.000_000_4), Some(0));
        assert_eq!(millionths(0.000_000_6), Some(1));
        assert_eq!(millionths(-3.0), Some(-3_000_000));
        assert_eq!(millionths(9.2e12), Some(9_200_000_000_000_000_000));
        assert_eq!(millionths(9.3e12), None);
        assert_eq!(millionths(-9.3e12), None);
        assert_eq!(millionths(f64::MAX), None);
    }

    #[test]
    fn the_output_reports_counts_top_and_facts_in_millionths() {
        let (batch, a, b) = (Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3));
        let summary = Summary {
            finished: 2,
            failed: 1,
            cancelled: 0,
            unscored: 1,
            top: vec![
                Scored {
                    task: a,
                    score: 0.9,
                },
                Scored {
                    task: b,
                    score: 1e300,
                },
            ],
        };
        let facts = LoopFacts {
            round: 2,
            best_score: Some(0.9),
            best_task: Some(a),
            rounds_since_improvement: 0,
        };
        assert_eq!(
            output(batch, 6, 1, &summary, &facts),
            json!({"batch": batch, "tasks": 6, "dropped": 1, "finished": 2, "failed": 1,
                "cancelled": 0, "unscored": 1, "top": [{"task": a, "score": 900_000}],
                "round": 2, "best_score": 900_000, "best_task": a,
                "rounds_since_improvement": 0})
        );
        let none = LoopFacts {
            best_score: None,
            best_task: None,
            ..facts
        };
        let started = round_started(batch, a, 3, &none);
        assert_eq!(started["best_score"], Value::Null);
        assert_eq!(started["best_task"], Value::Null);
        assert_eq!(started["round"], 3);
        assert_eq!((outcome(true), outcome(false)), ("timed_out", "finished"));
    }
}
