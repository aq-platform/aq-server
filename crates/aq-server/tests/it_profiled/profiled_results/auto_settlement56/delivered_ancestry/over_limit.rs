//! Task 2c5918f3: an ancestry receipt for a retained result whose original
//! patch (source base to retained head) is over the 4194304-byte `diff.patch`
//! limit. It was refused with "the patch exceeds 4194304 bytes"; both patches
//! are now read path by path. A revert is refused with its path named, and a
//! surviving change is delivered once.
use super::*;

/// base -> the result edits `f` and adds `large.txt` (over the limit) ->
/// main edits `g` (intact), or also puts `f` back (reverted).
fn scoped(held: &Held, reverted: bool) {
    let repo = Repo::new();
    let base = repo.write("f", "old\n").write("g", "one\n").commit();
    let large: String = (0..200_000)
        .map(|n| format!("line {n:08} of the result's large file\n"))
        .collect();
    let head = repo.write("f", "new\n").write("large.txt", &large).commit();
    repo.write("g", "two\n");
    if reverted {
        repo.write("f", "old\n");
    }
    let main = repo.commit();
    let (original, later) = repo.history(&base, &head, &main);
    assert!(original.len() > 4_194_304, "the original is over the limit");
    held.history((original, later));
    let commits = HashMap::from([
        (held.base.clone(), base),
        (held.head.clone(), head),
        (MAIN.to_owned(), main),
    ]);
    *held.git.scoped.lock().unwrap() = Some(Scoped { repo, commits });
}

#[tokio::test]
async fn an_original_over_the_patch_limit_is_judged_path_by_path() {
    let held = Box::pin(held(false)).await;
    let env = &held.env;

    scoped(&held, true);
    let (status, body) = held.observe(held.receipt(Uuid::new_v4(), 0)).await;
    assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    assert_eq!(
        (&body["verdict"], &body["reason"]),
        (&json!("held"), &json!(observed::REVERTED)),
        "{body}"
    );
    let (_, evidence) = held.delivery_row().await;
    assert_eq!(
        evidence["ancestry_observation"]["detail"],
        json!({"path":"f"})
    );
    assert!(env.holds_task().await);

    scoped(&held, false);
    let (status, body) = held.observe(held.receipt(Uuid::new_v4(), 0)).await;
    assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    assert_eq!(body["verdict"], "delivered", "{body}");
    assert_eq!(body["settlement"]["disposition"], "confirmed", "{body}");
    assert!(
        body.to_string().contains("original_path_scoped"),
        "the landing records the path-scoped reads: {body}"
    );
    assert!(!env.holds_task().await, "the hold is released");
    let operations = held.git.operations();
    assert!(
        operations.iter().any(|op| op == "diff.patch.paths"),
        "{operations:?}"
    );
}
