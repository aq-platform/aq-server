//! Task d864d725: the reviewed route for an updated task branch whose merge
//! the survival proof refused only for later edits overlapping the retained
//! hunks (aq-server PR 1039, task add07564: conflict resolutions in four
//! delivered files). The strict proof is unchanged; a review of exactly the
//! refused paths on the current synced main settles the merge, and anything
//! else is refused with a typed reason.
use super::*;

const REVIEWER: Uuid = Uuid::from_u128(0xd864_d725);

/// How the updated task branch treats the retained change after it merged
/// main: `None` keeps it, otherwise `(lib.rs, doc.md)` contents, `None` for
/// a deleted `doc.md`.
type Later<'a> = Option<(&'a str, Option<&'a str>)>;

struct Fixture {
    repo: Repo,
    base: String,
    retained: String,
    head: String,
    merge: String,
}

/// The retained result changed `lib.rs` and the middle line of `doc.md`;
/// main gained a file (over the 4 MiB patch limit when `large`); the task
/// branch merged main and then edited both files again over the retained
/// lines before its pull request merged into main.
fn fixture(later: Later<'_>, large: bool) -> Fixture {
    let repo = Repo::new();
    let base = repo
        .on("main")
        .write("lib.rs", "one\n")
        .write("doc.md", "a\nb\nc\n")
        .commit();
    let retained = repo
        .on("aq/task")
        .write("lib.rs", "two\n")
        .write("doc.md", "a\nB\nc\n")
        .commit();
    let main_file = if large {
        let text: String = (0..200_000)
            .map(|n| format!("line {n:08} of main\n"))
            .collect();
        assert!(text.len() as u64 > MAX_PATCH_BYTES);
        text
    } else {
        "small\n".into()
    };
    repo.switch("main").write("main.txt", &main_file).commit();
    repo.switch("aq/task");
    repo.merge("main");
    if let Some((lib, doc)) = later {
        repo.write("lib.rs", lib);
        match doc {
            Some(doc) => {
                repo.write("doc.md", doc);
            }
            None => {
                run(repo.path(), &["rm", "-q", "doc.md"]);
            }
        }
    }
    let head = repo.commit();
    repo.switch("main");
    let merge = repo.merge("aq/task");
    Fixture {
        repo,
        base,
        retained,
        head,
        merge,
    }
}

/// Both retained hunks overlapped by later edits (a conflict resolution).
const OVERLAPPED: Later<'static> = Some(("three\n", Some("a\nBB\nc\n")));

fn review(main: &str, paths: &[&str]) -> Review {
    Review {
        reviewer: REVIEWER,
        synced_main: main.into(),
        paths: paths
            .iter()
            .map(|path| {
                let evidence = format!("{path} on main {main} keeps the change of PR 1039");
                let verdict = PathVerdict::Survives;
                ((*path).to_owned(), PathReview { verdict, evidence })
            })
            .collect(),
    }
}

async fn reviewed_at(
    f: &Fixture,
    main: Option<&str>,
    review: &Review,
    lineage: &dyn Lineage,
) -> Verdict {
    let id = identity(&f.retained);
    let delivery = Delivery::new(
        Arc::new(NoGit),
        forge(Some(merged(1039, &f.head, &f.merge))),
    );
    let claim = Claim {
        identity: &id,
        source_base: Some(&f.base),
        synced_main: main,
        pull_request: Some(1039),
    };
    verify_reviewed(&delivery, &target(), &claim, review, lineage)
        .await
        .unwrap()
}

fn refusal(verdict: Verdict) -> (&'static str, Value) {
    match verdict {
        Verdict::Refused { reason, detail } => (reason, detail),
        Verdict::Merged(m) => panic!("unexpectedly merged: {m:?}"),
    }
}

#[tokio::test]
async fn d864d725_a_reviewed_overlap_over_the_patch_limit_settles_as_merged() {
    let f = fixture(OVERLAPPED, true);
    let scoped = Limited {
        repo: &f.repo,
        scoped: true,
    };
    let id = identity(&f.retained);
    let forge_at = || forge(Some(merged(1039, &f.head, &f.merge)));

    // The automatic proof stays strict, and names every reviewable path.
    let verdict = judge(forge_at(), &id, (&f.base, Some(&f.merge), None), &scoped).await;
    let (why, detail) = refusal(verdict.unwrap());
    assert_eq!(why, UNVERIFIABLE);
    let named: Vec<&str> = detail["overlapping_paths"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["path"].as_str().unwrap())
        .collect();
    assert_eq!(named, ["doc.md", "lib.rs"]);

    let review = review(&f.merge, &["doc.md", "lib.rs"]);
    let Verdict::Merged(m) = reviewed_at(&f, Some(&f.merge), &review, &scoped).await else {
        panic!("a complete review on synced main settles the merge")
    };
    assert_eq!(
        (
            m.fit,
            m.pull_request,
            m.merge_sha.as_str(),
            m.pull_request_head.as_str()
        ),
        (Fit::Updated, 1039, f.merge.as_str(), f.head.as_str())
    );
    let patches = m.patches.unwrap();
    // The strict proof's patch identities are recorded as for any update.
    assert_eq!(patches["source_base"], json!(f.base));
    assert_eq!(patches["original_sha256"].as_str().unwrap().len(), 64);
    assert_eq!(patches["later_sha256"].as_str().unwrap().len(), 64);
    assert_eq!(
        patches["original_paths_selection_sha256"]
            .as_str()
            .unwrap()
            .len(),
        64
    );
    let audit = &patches["review"];
    assert_eq!(audit["reviewer"], json!(REVIEWER));
    assert_eq!(audit["synced_main"], json!(f.merge));
    assert_eq!(audit["pull_request_url"], m.url);
    for path in ["doc.md", "lib.rs"] {
        let entry = &audit["paths"][path];
        assert_eq!(entry["verdict"], "survives", "{path}");
        assert_eq!(entry["evidence"], json!(review.paths[path].evidence));
        assert_eq!(entry["refused"], "the same file changed again later");
        assert_eq!(entry["pull_request"], 1039);
    }
    assert_eq!(audit["paths"].as_object().unwrap().len(), 2);
}

#[tokio::test]
async fn d864d725_a_review_without_a_verdict_for_every_refused_path_is_refused() {
    let f = fixture(OVERLAPPED, false);
    let main = Some(f.merge.as_str());
    let partial = review(&f.merge, &["lib.rs"]);
    let (why, detail) = refusal(reviewed_at(&f, main, &partial, &f.repo).await);
    assert_eq!(
        (why, &detail["paths"]),
        (REVIEW_VERDICT_MISSING, &json!(["doc.md"]))
    );

    // A verdict for a path the proof did not refuse is refused too.
    let extra = review(&f.merge, &["doc.md", "lib.rs", "main.txt"]);
    let (why, detail) = refusal(reviewed_at(&f, main, &extra, &f.repo).await);
    assert_eq!(
        (why, &detail["paths"]),
        (REVIEW_PATH_NOT_REFUSED, &json!(["main.txt"]))
    );
}

#[tokio::test]
async fn d864d725_a_review_of_another_main_head_is_refused() {
    let f = fixture(OVERLAPPED, false);
    let stale = review(&f.base, &["doc.md", "lib.rs"]);
    let (why, detail) = refusal(reviewed_at(&f, Some(&f.merge), &stale, &f.repo).await);
    assert_eq!(why, REVIEW_MAIN_STALE);
    assert_eq!(
        (&detail["reviewed_main"], &detail["synced_main"]),
        (&json!(f.base), &json!(f.merge))
    );
    // No synced main at all is stale too.
    let (why, _) = refusal(reviewed_at(&f, None, &stale, &f.repo).await);
    assert_eq!(why, REVIEW_MAIN_STALE);
}

#[tokio::test]
async fn d864d725_an_exact_revert_cannot_be_reviewed_into_a_delivery() {
    // lib.rs is back at its pre-change content; doc.md overlaps.
    let f = fixture(Some(("one\n", Some("a\nBB\nc\n"))), false);
    let both = review(&f.merge, &["doc.md", "lib.rs"]);
    let (why, detail) = refusal(reviewed_at(&f, Some(&f.merge), &both, &f.repo).await);
    assert_eq!((why, &detail["path"]), (REVERTED, &json!("lib.rs")));
}

#[tokio::test]
async fn d864d725_a_review_cannot_clear_any_other_refusal() {
    // A deleted file is not an overlapping text edit.
    let f = fixture(Some(("three\n", None)), false);
    let both = review(&f.merge, &["doc.md", "lib.rs"]);
    let (why, detail) = refusal(reviewed_at(&f, Some(&f.merge), &both, &f.repo).await);
    assert_eq!((why, &detail["path"]), (UNVERIFIABLE, &json!("doc.md")));

    // The merge must be on synced main, whatever the review says.
    let f = fixture(OVERLAPPED, false);
    let at_base = review(&f.base, &["doc.md", "lib.rs"]);
    let (why, _) = refusal(reviewed_at(&f, Some(&f.base), &at_base, &f.repo).await);
    assert_eq!(why, NOT_IN_SYNCED_MAIN);

    // A merge the strict proof already delivers needs no review.
    let f = fixture(None, false);
    let needless = review(&f.merge, &["lib.rs"]);
    let (why, _) = refusal(reviewed_at(&f, Some(&f.merge), &needless, &f.repo).await);
    assert_eq!(why, REVIEW_NOT_REQUIRED);
    let id = identity(&f.retained);
    let forge = forge(Some(merged(1039, &f.head, &f.merge)));
    let verdict = judge(forge, &id, (&f.base, Some(&f.merge), None), &f.repo).await;
    assert!(matches!(verdict.unwrap(), Verdict::Merged(m) if m.fit == Fit::Updated));
}
