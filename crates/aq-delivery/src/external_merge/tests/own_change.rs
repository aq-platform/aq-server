//! Task 2c5918f3: a task branch that merged main before its result was
//! retained (task 7b6d5aa9: five merges of main, a 214 MB patch from its first
//! lineage base beside a 116 KB change of its own), so the original patch
//! itself is over the 4 MiB limit. The merge is still verified: from the
//! newest main the retained head merged, read whole, or path by path.
use super::*;
use crate::external_merge::bounded::{LISTING_INCOMPLETE, PATH_OVER_LIMIT};

/// [`Limited`] that also lists changed paths and, when `inspect`, reads
/// commit parents.
struct Central<'a> {
    limited: Limited<'a>,
    inspect: bool,
    listed: usize,
}
fn central(repo: &Repo, inspect: bool) -> Central<'_> {
    Central {
        limited: Limited { repo, scoped: true },
        inspect,
        listed: 1024,
    }
}
#[async_trait::async_trait]
impl Lineage for Central<'_> {
    async fn contains(&self, ancestor: &str, descendant: &str) -> Result<bool> {
        self.limited.contains(ancestor, descendant).await
    }
    async fn patch(&self, base: &str, target: &str) -> std::result::Result<Patch, PatchError> {
        self.limited.patch(base, target).await
    }
    /// As aq-git, a path-scoped patch over the limit is refused.
    async fn paths_patch(
        &self,
        base: &str,
        target: &str,
        paths: Vec<Vec<u8>>,
    ) -> std::result::Result<(Patch, String), PatchError> {
        let names: Vec<String> = paths
            .iter()
            .map(|p| String::from_utf8(p.clone()).unwrap())
            .collect();
        let mut args = vec!["diff", "--binary", "--full-index", "-M", base, target, "--"];
        args.extend(names.iter().map(String::as_str));
        let size = git(self.limited.repo.path(), &args).unwrap().len() as u64;
        if size > MAX_PATCH_BYTES {
            return Err(PatchError::LimitExceeded {
                limit: MAX_PATCH_BYTES,
            });
        }
        self.limited.paths_patch(base, target, paths).await
    }
    async fn migrations(&self, commit: &str) -> std::result::Result<Vec<String>, PatchError> {
        self.limited.migrations(commit).await
    }
    async fn parents(&self, commit: &str) -> std::result::Result<Vec<String>, PatchError> {
        if !self.inspect {
            return Err(PatchError::Unsupported);
        }
        let line = run(
            self.limited.repo.path(),
            &["rev-list", "--parents", "-n1", commit],
        );
        Ok(line.split(' ').skip(1).map(str::to_owned).collect())
    }
    async fn changed(
        &self,
        base: &str,
        target: &str,
    ) -> std::result::Result<Option<Vec<Vec<u8>>>, PatchError> {
        let args = ["diff", "--no-renames", "--name-only", base, target];
        let listed = run(self.limited.repo.path(), &args);
        let paths: Vec<Vec<u8>> = listed.lines().map(|l| l.as_bytes().to_vec()).collect();
        Ok((paths.len() <= self.listed).then_some(paths))
    }
}

struct Fixture {
    repo: Repo,
    base: String,
    retained: String,
    /// The newest main the retained head merged.
    merged_main: String,
    head: String,
    merge: String,
}

fn large(tag: &str) -> String {
    let large: String = (0..200_000)
        .map(|n| format!("line {n:08} of {tag}\n"))
        .collect();
    assert!(large.len() as u64 > MAX_PATCH_BYTES);
    large
}

/// base -> the result edits `lib.rs` -> main gains `large.txt` (over the
/// patch limit) and the task branch merges main: the retained head. Then main
/// gains `other.txt`, the branch merges main again, `edit` changes it, and
/// its pull request merges into main.
fn fixture(own: &str, edit: impl FnOnce(&Repo)) -> Fixture {
    let repo = Repo::new();
    let base = repo.on("main").write("lib.rs", "one\n").commit();
    repo.on("aq/task").write("lib.rs", own).commit();
    let merged_main = repo
        .switch("main")
        .write("large.txt", &large("main"))
        .commit();
    repo.switch("aq/task");
    let retained = repo.merge("main");
    repo.switch("main").write("other.txt", "later\n").commit();
    repo.switch("aq/task");
    repo.merge("main");
    edit(&repo);
    let head = repo.commit();
    repo.switch("main");
    let merge = repo.merge("aq/task");
    Fixture {
        repo,
        base,
        retained,
        merged_main,
        head,
        merge,
    }
}

impl Fixture {
    async fn verify(&self, lineage: &dyn Lineage) -> Verdict {
        let forge = forge(Some(merged(484, &self.head, &self.merge)));
        let id = identity(&self.retained);
        judge(forge, &id, (&self.base, Some(&self.merge), None), lineage)
            .await
            .unwrap()
    }
}

fn refusal(verdict: Verdict) -> (&'static str, Value) {
    match verdict {
        Verdict::Refused { reason, detail } => (reason, detail),
        Verdict::Merged(m) => panic!("unexpectedly merged: {m:?}"),
    }
}

#[tokio::test]
async fn an_original_over_the_limit_is_measured_from_the_newest_merged_main() {
    let f = fixture("two\n", |_| {});
    let whole = f.repo.patch(&f.base, &f.retained).await.unwrap();
    assert!(
        whole.size > MAX_PATCH_BYTES,
        "the fixture is over the limit"
    );
    let Verdict::Merged(m) = f.verify(&central(&f.repo, true)).await else {
        panic!("the result's own change survived")
    };
    assert_eq!((m.fit, m.pull_request), (Fit::Updated, 484));
    let patches = m.patches.unwrap();
    let own = f.repo.patch(&f.merged_main, &f.retained).await.unwrap();
    assert_eq!(
        (&patches["source_base"], &patches["original_sha256"]),
        (&json!(f.base), &json!(own.sha256))
    );
    let main_before = run(f.repo.path(), &["rev-parse", &format!("{}^1", f.merge)]);
    assert_eq!(
        patches["own_base"],
        json!({"commit":f.merged_main,"merged_by":f.retained,"main_before_merge":main_before})
    );
}

#[tokio::test]
async fn a_lost_own_change_over_the_limit_is_refused_by_path() {
    for (edit, expected) in [("one\n", REVERTED), ("three\n", UNVERIFIABLE)] {
        let f = fixture("two\n", |repo| {
            repo.write("lib.rs", edit);
        });
        for inspect in [true, false] {
            let (reason, detail) = refusal(f.verify(&central(&f.repo, inspect)).await);
            assert_eq!((reason, &detail["path"]), (expected, &json!("lib.rs")));
            assert!(!detail.to_string().contains("exceeds 4194304"), "{detail}");
        }
    }
}

#[tokio::test]
async fn without_a_narrowed_base_the_original_is_judged_path_by_path() {
    let f = fixture("two\n", |_| {});
    let Verdict::Merged(m) = f.verify(&central(&f.repo, false)).await else {
        panic!("every path of the original survived")
    };
    let patches = m.patches.unwrap();
    assert_eq!(patches["source_base"], json!(f.base));
    assert_eq!(patches["original_path_scoped"]["paths"], 2);
    assert!(patches.get("own_base").is_none());

    // A path over the limit on its own and edited later is named.
    let f = fixture("two\n", |repo| {
        repo.write("large.txt", &large("the branch"));
    });
    let (reason, detail) = refusal(f.verify(&central(&f.repo, false)).await);
    assert_eq!(
        (reason, &detail["path"], &detail["why"]),
        (UNVERIFIABLE, &json!("large.txt"), &json!(PATH_OVER_LIMIT))
    );
    // An incomplete listing proves nothing.
    let lineage = Central {
        listed: 1,
        ..central(&f.repo, false)
    };
    let (reason, detail) = refusal(f.verify(&lineage).await);
    assert_eq!(
        (reason, &detail["why"]),
        (UNVERIFIABLE, &json!(LISTING_INCOMPLETE))
    );
}

#[tokio::test]
async fn a_review_needs_a_whole_original() {
    let f = fixture("two\n", |_| {});
    let review = Review {
        reviewer: Uuid::from_u128(7),
        synced_main: f.merge.clone(),
        paths: BTreeMap::from([(
            "lib.rs".to_owned(),
            PathReview {
                verdict: PathVerdict::Survives,
                evidence: "read".into(),
            },
        )]),
    };
    let delivery = Delivery::new(Arc::new(NoGit), forge(Some(merged(484, &f.head, &f.merge))));
    let id = identity(&f.retained);
    let claim = Claim {
        identity: &id,
        source_base: Some(&f.base),
        synced_main: Some(&f.merge),
        pull_request: None,
    };
    let target = target();
    let lineage = central(&f.repo, false);
    let verdict = verify_reviewed(&delivery, &target, &claim, &review, &lineage).await;
    let (reason, detail) = refusal(verdict.unwrap());
    assert_eq!(reason, UNVERIFIABLE);
    assert!(detail["why"].as_str().unwrap().contains("whole original"));
}
