//! A finished batch in numbers, and the loop's facts after a round.
//!
//! The counts and the ranking are all the server derives from a batch: what a
//! score means, which stage is scored and when the loop stops are the
//! policy's, which reads these facts.
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use uuid::Uuid;

use crate::plan::TaskKind;

/// Which way a loop's scores improve.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    HigherIsBetter,
    LowerIsBetter,
}

impl Direction {
    /// The spelling stored in `research_loops.direction`.
    pub fn as_str(self) -> &'static str {
        match self {
            Direction::HigherIsBetter => "higher_is_better",
            Direction::LowerIsBetter => "lower_is_better",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "higher_is_better" => Some(Direction::HigherIsBetter),
            "lower_is_better" => Some(Direction::LowerIsBetter),
            _ => None,
        }
    }

    /// `Less` when `a` ranks before (is better than) `b`.
    fn rank(self, a: f64, b: f64) -> Ordering {
        let ordering = a.total_cmp(&b);
        match self {
            Direction::HigherIsBetter => ordering.reverse(),
            Direction::LowerIsBetter => ordering,
        }
    }
}

/// A research task's state as `research_tasks.state` records it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    /// Not terminal yet.
    Pending,
    Finished,
    Failed,
    Cancelled,
}

impl TaskState {
    pub fn as_str(self) -> &'static str {
        match self {
            TaskState::Pending => "pending",
            TaskState::Finished => "finished",
            TaskState::Failed => "failed",
            TaskState::Cancelled => "cancelled",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "pending" => Some(TaskState::Pending),
            "finished" => Some(TaskState::Finished),
            "failed" => Some(TaskState::Failed),
            "cancelled" => Some(TaskState::Cancelled),
            _ => None,
        }
    }

    pub fn is_terminal(self) -> bool {
        self != TaskState::Pending
    }
}

/// One `research_tasks` row of a batch.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TaskRow {
    pub task: Uuid,
    pub item_index: u32,
    pub kind: TaskKind,
    pub pair_run: Option<Uuid>,
    pub state: TaskState,
    /// A score task's accepted score.
    pub score: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Scored {
    /// The run task the score is for.
    pub task: Uuid,
    pub score: f64,
}

/// A batch's run tasks counted by outcome, and the best scored ones.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Summary {
    pub finished: u32,
    pub failed: u32,
    pub cancelled: u32,
    pub unscored: u32,
    /// Best first by the loop's direction; ties go to the lower item index.
    pub top: Vec<Scored>,
}

/// Counts a batch's run tasks: `finished`, `failed` and `cancelled` by state
/// (a run still pending when the batch finished counts as failed), and
/// `unscored` for every run without an accepted score. A run is scored only
/// when it finished and its score task's row holds a finite score. In a
/// scored batch (one with any score row), a run whose score row is absent is
/// unscored and counts as failed, not finished. `top` holds at most `top`
/// scored runs, best first.
pub fn summarize(rows: &[TaskRow], direction: Direction, top: usize) -> Summary {
    let scored_batch = rows.iter().any(|row| row.kind == TaskKind::Score);
    let mut summary = Summary {
        finished: 0,
        failed: 0,
        cancelled: 0,
        unscored: 0,
        top: Vec::new(),
    };
    let mut ranked = Vec::new();
    for run in rows.iter().filter(|row| row.kind == TaskKind::Run) {
        let score_row = rows
            .iter()
            .find(|row| row.kind == TaskKind::Score && row.pair_run == Some(run.task));
        let state = match (scored_batch, score_row) {
            (true, None) => TaskState::Failed,
            _ => run.state,
        };
        match state {
            TaskState::Finished => summary.finished += 1,
            TaskState::Failed | TaskState::Pending => summary.failed += 1,
            TaskState::Cancelled => summary.cancelled += 1,
        }
        let score = score_row
            .and_then(|row| row.score)
            .filter(|score| state == TaskState::Finished && score.is_finite());
        match score {
            Some(score) => ranked.push((
                run.item_index,
                Scored {
                    task: run.task,
                    score,
                },
            )),
            None => summary.unscored += 1,
        }
    }
    ranked.sort_by(|(a_index, a), (b_index, b)| {
        direction
            .rank(a.score, b.score)
            .then(a_index.cmp(b_index))
            .then(a.task.cmp(&b.task))
    });
    summary.top = ranked
        .into_iter()
        .take(top)
        .map(|(_, scored)| scored)
        .collect();
    summary
}

/// What the server keeps about a loop across rounds.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LoopFacts {
    pub round: u32,
    pub best_score: Option<f64>,
    pub best_task: Option<Uuid>,
    pub rounds_since_improvement: u32,
}

/// Folds one round's summary into the loop's facts: the summary's best run
/// (`top[0]`) becomes the loop's best when it is strictly better than the
/// loop's best so far, which resets `rounds_since_improvement`; otherwise,
/// including a round with no scored run, it grows by one. `round` is the
/// counter `research.round.start` advances and is returned unchanged.
pub fn advance(facts: &LoopFacts, summary: &Summary, direction: Direction) -> LoopFacts {
    match summary.top.first() {
        Some(best)
            if facts
                .best_score
                .is_none_or(|so_far| direction.rank(best.score, so_far) == Ordering::Less) =>
        {
            LoopFacts {
                round: facts.round,
                best_score: Some(best.score),
                best_task: Some(best.task),
                rounds_since_improvement: 0,
            }
        }
        _ => LoopFacts {
            rounds_since_improvement: facts.rounds_since_improvement.saturating_add(1),
            ..*facts
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(n: u128, state: TaskState) -> TaskRow {
        TaskRow {
            task: Uuid::from_u128(n),
            item_index: n as u32,
            kind: TaskKind::Run,
            pair_run: None,
            state,
            score: None,
        }
    }

    fn score(n: u128, state: TaskState, score: Option<f64>) -> TaskRow {
        TaskRow {
            task: Uuid::from_u128(1000 + n),
            item_index: n as u32,
            kind: TaskKind::Score,
            pair_run: Some(Uuid::from_u128(n)),
            state,
            score,
        }
    }

    fn scored(n: u128, score: f64) -> Scored {
        Scored {
            task: Uuid::from_u128(n),
            score,
        }
    }

    fn rows() -> Vec<TaskRow> {
        use TaskState::*;
        vec![
            run(1, Finished),
            score(1, Finished, Some(0.5)),
            run(2, Finished),
            score(2, Finished, Some(0.9)),
            run(3, Finished),
            score(3, Finished, Some(0.1)),
            // Ties with run 1: the lower item index ranks first.
            run(4, Finished),
            score(4, Finished, Some(0.5)),
            // Finished, but its score task failed.
            run(5, Finished),
            score(5, Failed, None),
            // Its score row is absent.
            run(6, Finished),
            run(7, Failed),
            score(7, Cancelled, None),
            run(8, Cancelled),
            score(8, Cancelled, None),
            // Still running when the batch finished.
            run(9, Pending),
            score(9, Pending, None),
        ]
    }

    #[test]
    fn summarize_ranks_by_direction_and_counts_unscored() {
        let higher = summarize(&rows(), Direction::HigherIsBetter, 3);
        assert_eq!(
            higher,
            Summary {
                finished: 5,
                failed: 3,
                cancelled: 1,
                unscored: 5,
                top: vec![scored(2, 0.9), scored(1, 0.5), scored(4, 0.5)],
            }
        );
        let lower = summarize(&rows(), Direction::LowerIsBetter, 10);
        assert_eq!(
            lower.top,
            [
                scored(3, 0.1),
                scored(1, 0.5),
                scored(4, 0.5),
                scored(2, 0.9)
            ]
        );
        assert_eq!(summarize(&rows(), Direction::LowerIsBetter, 0).top, []);

        // An unscored batch: no score rows, every run unscored, none failed for it.
        let unscored = summarize(
            &[run(1, TaskState::Finished), run(2, TaskState::Failed)],
            Direction::HigherIsBetter,
            3,
        );
        assert_eq!(
            unscored,
            Summary {
                finished: 1,
                failed: 1,
                cancelled: 0,
                unscored: 2,
                top: vec![]
            }
        );
    }

    #[test]
    fn advance_resets_or_increments_rounds_since_improvement() {
        let start = LoopFacts {
            round: 4,
            best_score: Some(0.5),
            best_task: Some(Uuid::from_u128(77)),
            rounds_since_improvement: 2,
        };
        let summary = |top: Vec<Scored>| Summary {
            finished: top.len() as u32,
            failed: 0,
            cancelled: 0,
            unscored: 0,
            top,
        };
        let better_high = summary(vec![scored(1, 0.7), scored(2, 0.6)]);
        assert_eq!(
            advance(&start, &better_high, Direction::HigherIsBetter),
            LoopFacts {
                round: 4,
                best_score: Some(0.7),
                best_task: Some(Uuid::from_u128(1)),
                rounds_since_improvement: 0,
            }
        );
        let kept = LoopFacts {
            rounds_since_improvement: 3,
            ..start
        };
        assert_eq!(
            advance(&start, &better_high, Direction::LowerIsBetter),
            kept
        );
        // Equal is not an improvement.
        assert_eq!(
            advance(
                &start,
                &summary(vec![scored(1, 0.5)]),
                Direction::HigherIsBetter
            ),
            kept
        );
        let better_low = summary(vec![scored(3, 0.2)]);
        assert_eq!(
            advance(&start, &better_low, Direction::LowerIsBetter),
            LoopFacts {
                round: 4,
                best_score: Some(0.2),
                best_task: Some(Uuid::from_u128(3)),
                rounds_since_improvement: 0,
            }
        );
        assert_eq!(
            advance(&start, &better_low, Direction::HigherIsBetter),
            kept
        );

        // A round with nothing scored.
        let all_unscored = Summary {
            finished: 0,
            failed: 2,
            cancelled: 1,
            unscored: 3,
            top: vec![],
        };
        for direction in [Direction::HigherIsBetter, Direction::LowerIsBetter] {
            assert_eq!(advance(&start, &all_unscored, direction), kept);
        }
        // The first scored round sets the best whatever the direction.
        let fresh = LoopFacts {
            round: 1,
            best_score: None,
            best_task: None,
            rounds_since_improvement: 0,
        };
        let none_yet = advance(&fresh, &all_unscored, Direction::LowerIsBetter);
        assert_eq!(
            none_yet,
            LoopFacts {
                rounds_since_improvement: 1,
                ..fresh
            }
        );
        assert_eq!(
            advance(
                &none_yet,
                &summary(vec![scored(9, 42.0)]),
                Direction::LowerIsBetter
            ),
            LoopFacts {
                round: 1,
                best_score: Some(42.0),
                best_task: Some(Uuid::from_u128(9)),
                rounds_since_improvement: 0,
            }
        );
        assert_eq!(
            Direction::parse(Direction::LowerIsBetter.as_str()),
            Some(Direction::LowerIsBetter)
        );
        assert_eq!(TaskState::parse("cancelled"), Some(TaskState::Cancelled));
    }
}
