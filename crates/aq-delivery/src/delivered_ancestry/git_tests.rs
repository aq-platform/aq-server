//! Regressions over real Git: every patch here is `git diff --binary
//! --full-index` between commits of a scratch repository.
use super::*;
use std::{os::unix::fs::PermissionsExt, path::Path, process::Command};

fn git(dir: &Path, args: &[&str]) -> Vec<u8> {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.test")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.test")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

/// A scratch repository; `commit` records the work tree and answers its SHA.
struct Repo(tempfile::TempDir);
impl Repo {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q", "--initial-branch=main"]);
        git(dir.path(), &["config", "core.fileMode", "true"]);
        Self(dir)
    }
    fn path(&self) -> &Path {
        self.0.path()
    }
    fn write(&self, name: &str, content: &str) -> &Self {
        std::fs::write(self.path().join(name), content).unwrap();
        self
    }
    fn mode(&self, name: &str, mode: u32) -> &Self {
        let path = self.path().join(name);
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        self
    }
    fn remove(&self, name: &str) -> &Self {
        std::fs::remove_file(self.path().join(name)).unwrap();
        self
    }
    fn rename(&self, from: &str, to: &str) -> &Self {
        std::fs::rename(self.path().join(from), self.path().join(to)).unwrap();
        self
    }
    fn commit(&self) -> String {
        git(self.path(), &["add", "-A"]);
        git(
            self.path(),
            &["commit", "-q", "--allow-empty", "-m", "fixture"],
        );
        String::from_utf8(git(self.path(), &["rev-parse", "HEAD"]))
            .unwrap()
            .trim()
            .into()
    }
    /// The full-index binary patch, with Git's rename detection on or off.
    fn diff(&self, base: &str, target: &str, renames: bool) -> Vec<u8> {
        let detect = if renames { "-M" } else { "--no-renames" };
        git(
            self.path(),
            &["diff", "--binary", "--full-index", detect, base, target],
        )
    }
    /// (original `base..head`, later `head..main`) for both rename settings.
    fn patches(&self, base: &str, head: &str, main: &str) -> [(Vec<u8>, Vec<u8>); 2] {
        [true, false].map(|r| (self.diff(base, head, r), self.diff(head, main, r)))
    }
}

fn reverted(path: &str) -> Survival {
    Survival::Reverted { path: path.into() }
}
fn unverifiable(path: &str, why: &'static str) -> Survival {
    Survival::Unverifiable {
        path: Some(path.into()),
        why,
    }
}
/// The verdict on `base..head` over `head..main`, the same with Git's rename
/// detection on and off.
fn judged(repo: &Repo, base: &str, head: &str, main: &str) -> Survival {
    let [renames, plain] = repo
        .patches(base, head, main)
        .map(|(original, later)| survival(&original, &later));
    assert_eq!(renames, plain, "rename detection changed the verdict");
    plain
}

/// Case 1 of the review: an unrelated file moving between the original's blobs.
#[test]
fn an_unrelated_file_taking_the_original_pre_image_is_not_a_revert() {
    let repo = Repo::new();
    let base = repo.write("f", "old\n").write("g", "new\n").commit();
    let head = repo.write("f", "new\n").commit();
    let main = repo.write("g", "old\n").commit();
    assert_eq!(judged(&repo, &base, &head, &main), Survival::Intact);
}

/// Case 2 of the review: a mode-only change undone on main.
#[test]
fn a_restored_mode_is_a_revert() {
    let repo = Repo::new();
    let base = repo.write("f", "x\n").mode("f", 0o644).commit();
    let head = repo.mode("f", 0o755).commit();
    let main = repo.mode("f", 0o644).commit();
    assert_eq!(judged(&repo, &base, &head, &main), reverted("f"));
    // The mode kept while the content moves on is the original's change kept.
    repo.mode("f", 0o755).commit();
    let kept = repo.write("f", "y\n").commit();
    assert_eq!(judged(&repo, &base, &head, &kept), Survival::Intact);
}

/// The documented hole: the edit is reverted, then the file is edited again.
#[test]
fn a_revert_followed_by_another_edit_is_not_delivered() {
    let repo = Repo::new();
    let base = repo.write("f", "a\n").write("g", "a\n").commit();
    let head = repo.write("f", "b\n").commit();
    repo.write("f", "a\n").commit();
    let main = repo.write("f", "c\n").commit();
    let ambiguous = unverifiable("f", "the same file changed again later");
    assert_eq!(judged(&repo, &base, &head, &main), ambiguous);
    // The exact revert itself, with an unrelated later edit beside it.
    let undone = repo.write("f", "a\n").write("g", "b\n").commit();
    assert_eq!(judged(&repo, &base, &head, &undone), reverted("f"));
}

#[test]
fn unrelated_later_changes_keep_the_change_and_its_mode() {
    let repo = Repo::new();
    let base = repo.write("f", "a\n").write("g", "a\n").commit();
    let head = repo.write("f", "b\n").commit();
    // Another file edited, created and deleted; f's mode changed alone.
    repo.write("g", "b\n").write("h", "new\n").commit();
    let main = repo.remove("h").mode("f", 0o755).commit();
    assert_eq!(judged(&repo, &base, &head, &main), Survival::Intact);
    // Nothing after the original head at all.
    assert_eq!(
        survival(&repo.diff(&base, &head, true), b""),
        Survival::Intact
    );
}

#[test]
fn creations_and_deletions_are_tracked_by_path() {
    let repo = Repo::new();
    let base = repo.write("old", "gone\n").write("keep", "k\n").commit();
    let head = repo.write("new", "made\n").remove("old").commit();
    let intact = repo.write("keep", "edited\n").commit();
    assert_eq!(judged(&repo, &base, &head, &intact), Survival::Intact);
    // The created file deleted again.
    let created = repo.remove("new").commit();
    assert_eq!(judged(&repo, &base, &head, &created), reverted("new"));
    // The deleted file restored exactly (the creation is back in place).
    repo.write("new", "made\n").commit();
    let restored = repo.write("old", "gone\n").commit();
    assert_eq!(judged(&repo, &base, &head, &restored), reverted("old"));
    // A different file at the deleted path: not provably the original's undo.
    let other = repo.write("old", "different\n").commit();
    let again = unverifiable("old", "a deleted path exists again");
    assert_eq!(judged(&repo, &base, &head, &other), again);
    // The created file edited later: its content is not the original's.
    repo.remove("old").commit();
    let edited = repo.write("new", "built on\n").commit();
    let built = unverifiable("new", "a created file changed later");
    assert_eq!(judged(&repo, &base, &head, &edited), built);
}

#[test]
fn renames_are_matched_on_both_paths() {
    let repo = Repo::new();
    let body = "line one\nline two\nline three\nline four\n";
    let base = repo.write("a", body).commit();
    let head = repo.rename("a", "b").commit();
    let intact = repo.write("c", "unrelated\n").commit();
    assert_eq!(judged(&repo, &base, &head, &intact), Survival::Intact);
    // Moved back exactly. Without rename detection both blobs are printed
    // and `a` is its exact pre-change file again; a 100% rename prints no
    // blob, so the restored content cannot be proven: unverifiable.
    let back = repo.rename("b", "a").commit();
    let [renames, plain] = repo
        .patches(&base, &head, &back)
        .map(|(original, later)| survival(&original, &later));
    assert_eq!(plain, reverted("a"));
    assert_eq!(renames, unverifiable("a", "a deleted path exists again"));

    // A rename with an edit (its blobs are printed), then moved back exactly.
    let repo = Repo::new();
    let base = repo.write("a", body).commit();
    let head = repo
        .rename("a", "b")
        .write("b", &format!("{body}five\n"))
        .commit();
    let built = repo.write("b", &format!("{body}five\nsix\n")).commit();
    let changed = unverifiable("b", "a created file changed later");
    assert_eq!(judged(&repo, &base, &head, &built), changed);
    let back = repo.rename("b", "a").write("a", body).commit();
    assert_eq!(judged(&repo, &base, &head, &back), reverted("a"));
}

#[test]
fn a_rename_moved_on_by_main_is_unverifiable_not_reverted() {
    let repo = Repo::new();
    let body = "line one\nline two\nline three\nline four\n";
    let base = repo.write("a", body).commit();
    let head = repo.rename("a", "b").commit();
    let main = repo.rename("b", "c").commit();
    let original = repo.diff(&base, &head, true);
    let moved = survival(&original, &repo.diff(&head, &main, true));
    assert_eq!(moved, unverifiable("b", "a created file moved later"));
    // Without rename detection the same history reads as `b` deleted.
    let deleted = survival(&original, &repo.diff(&head, &main, false));
    assert_eq!(deleted, reverted("b"));
}

#[test]
fn copies_binaries_and_quoted_paths_are_read_exactly() {
    let repo = Repo::new();
    let body = "line one\nline two\nline three\nline four\n";
    let base = repo.write("src", body).commit();
    std::fs::write(repo.path().join("bin"), [0u8, 159, 146, 150, 0]).unwrap();
    let head = repo
        .write("copy", body)
        .write("sp ace\t\"q\"", "quoted\n")
        .write("empty", "")
        .commit();
    let main = repo.write("src", "unrelated\n").commit();
    let copies = |base: &str, target: &str| {
        git(
            repo.path(),
            &["diff", "--binary", "--full-index", "-C", "-C", base, target],
        )
    };
    let original = copies(&base, &head);
    assert!(original.windows(10).any(|w| w == b"copy from "), "a copy");
    assert_eq!(survival(&original, &copies(&head, &main)), Survival::Intact);
    assert_eq!(judged(&repo, &base, &head, &main), Survival::Intact);
    std::fs::write(repo.path().join("bin"), [1u8, 2, 3]).unwrap();
    let binary = repo.write("empty", "filled\n").commit();
    let changed = survival(&original, &copies(&head, &binary));
    let paths = ["bin", "empty"].map(|p| unverifiable(p, "a created file changed later"));
    assert!(paths.contains(&changed), "{changed:?}");
    // An exact revert outranks an ambiguous change elsewhere.
    let undone = repo.remove("sp ace\t\"q\"").commit();
    let quoted = reverted("sp ace\t\"q\"");
    assert_eq!(judged(&repo, &base, &head, &undone), quoted);
}

/// Evidence this reader does not take as exact is never delivered.
#[test]
fn inexact_or_inconsistent_patches_are_unverifiable() {
    let oid = |c: char| c.to_string().repeat(40);
    let (a, b, c) = (oid('a'), oid('b'), oid('c'));
    let section =
        |extra: &str| format!("diff --git a/f b/f\n{extra}--- a/f\n+++ b/f\n@@ -1 +1 @@\n-x\n+y\n");
    let original = section(&format!("index {a}..{b} 100644\n"));
    let refused = |later: &str| match survival(original.as_bytes(), later.as_bytes()) {
        Survival::Unverifiable { why, .. } => why,
        other => panic!("{later}: {other:?}"),
    };
    // Abbreviated object names, an unknown header line, stray text.
    assert_eq!(
        refused(&section("index aaaaaaa..bbbbbbb 100644\n")),
        "index line without full object names"
    );
    assert_eq!(
        refused(&section("frobnicate 1\n")),
        "unknown extended header line"
    );
    assert_eq!(refused("not a patch\n"), "text outside a file section");
    // The later patch starts f from a blob the original did not end at.
    assert_eq!(
        refused(&section(&format!("index {c}..{a} 100644\n"))),
        "the patches disagree on the original head"
    );
    // A path twice in one patch.
    let twice = format!("{0}{0}", section(&format!("index {b}..{c} 100644\n")));
    assert_eq!(refused(&twice), "a path appears twice in one patch");
    // The same lines, well formed, decide normally.
    let back = section(&format!("index {b}..{a} 100644\n")).replace("-x\n+y\n", "-y\n+x\n");
    assert_eq!(
        survival(original.as_bytes(), back.as_bytes()),
        reverted("f")
    );
}

/// One path as two sections (a type change, a new file at a moved path).
#[test]
fn a_path_replaced_in_place_is_one_transition() {
    let repo = Repo::new();
    let body = "line one\nline two\nline three\nline four\n";
    let base = repo.write("f", "x\n").write("u", body).commit();
    std::fs::remove_file(repo.path().join("f")).unwrap();
    std::os::unix::fs::symlink("target", repo.path().join("f")).unwrap();
    let head = repo.commit();
    // Main moves an unrelated file away and creates a new one at its path.
    let unrelated = repo.rename("u", "v").write("u", "fresh\n").commit();
    assert_eq!(judged(&repo, &base, &head, &unrelated), Survival::Intact);
    // The symlink turned back into the original regular file.
    std::fs::remove_file(repo.path().join("f")).unwrap();
    let undone = repo.write("f", "x\n").commit();
    assert_eq!(judged(&repo, &base, &head, &undone), reverted("f"));
}

#[test]
fn separated_edits_in_one_file_use_the_intermediate_blobs_line_numbers() {
    let repo = Repo::new();
    let base = repo.write("doc", "one\ntwo\nthree\nfour\nfive\n").commit();
    let head = repo
        .write("doc", "one\nTWO\nnew line\nthree\nfour\nfive\n")
        .commit();
    let main = repo
        .write("doc", "one\nTWO\nnew line\nthree\nfour\nFIVE\n")
        .commit();
    assert_eq!(judged(&repo, &base, &head, &main), Survival::Intact);
    let rewrite = repo
        .write("doc", "one\noops\nnew line\nthree\nfour\nFIVE\n")
        .commit();
    assert!(matches!(
        judged(&repo, &base, &head, &rewrite),
        Survival::Unverifiable { .. }
    ));
    let first = repo.diff(&base, &head, false);
    let mut truncated = repo.diff(&head, &main, false);
    truncated.truncate(truncated.len() - 4);
    assert!(matches!(
        survival(&first, &truncated),
        Survival::Unverifiable { .. }
    ));
}

#[test]
fn mismatched_intermediate_text_and_incomplete_sections_cannot_prove_survival() {
    let repo = Repo::new();
    let path = "doc notes";
    let base = repo.write(path, "one\ntwo\nthree\nfour\nfive\n").commit();
    let head = repo.write(path, "one\nTWO\nthree\nfour\nfive\n").commit();
    let main = repo.write(path, "one\nTWO\nthree\nfour\nFIVE\n").commit();
    let original = repo.diff(&base, &head, false);
    let later = repo.diff(&head, &main, false);
    assert_eq!(survival(&original, &later), Survival::Intact);

    // Keep the index and line counts, but change a shared context line.
    let later = String::from_utf8(later).unwrap();
    let contradicted = later.replace("\n three\n", "\n other\n");
    assert_ne!(contradicted, later);
    assert_eq!(
        survival(&original, contradicted.as_bytes()),
        unverifiable(path, "the hunks disagree on lines in the original head")
    );

    // A complete index line without its hunks can be a truncated patch.
    let (header, _) = later.split_once("--- ").unwrap();
    assert_eq!(
        survival(&original, header.as_bytes()),
        unverifiable(path, "malformed regular file patch")
    );
    assert_eq!(
        survival(header.as_bytes(), b""),
        unverifiable(path, "malformed regular file patch")
    );
}

#[test]
fn insertion_boundaries_preserve_added_lines_but_do_not_prove_deleted_text_stayed_deleted() {
    let repo = Repo::new();
    let base = repo.write("doc", "one\nend\n").commit();
    let head = repo.write("doc", "one\na\nb\nend\n").commit();
    let beside = repo.write("doc", "one\na\nb\nc\nend\n").commit();
    assert_eq!(judged(&repo, &base, &head, &beside), Survival::Intact);
    let inside = repo.write("doc", "one\na\nc\nb\nend\n").commit();
    assert!(matches!(
        judged(&repo, &base, &head, &inside),
        Survival::Unverifiable { .. }
    ));

    let deletion = repo.write("doc", "one\nend\n").commit();
    let restored = repo.write("doc", "one\na\nc\nb\nd\nend\n").commit();
    assert!(matches!(
        judged(&repo, &inside, &deletion, &restored),
        Survival::Unverifiable { .. }
    ));
}

#[test]
fn overlap_review_lists_all_and_only_precise_paths_and_refuses_a_revert() {
    let repo = Repo::new();
    std::fs::create_dir(repo.path().join("reviewer")).unwrap();
    let files = ["reviewer/actions.ts", "standby-premium.test.ts"];
    let keep = "keep.ts";
    let document: String = (1..=16).map(|line| format!("line {line}\n")).collect();
    for path in files.into_iter().chain([keep]) {
        repo.write(path, &document);
    }
    let base = repo.commit();
    let retained = document.replace("line 2\n", "retain behavior\n");
    for path in files.into_iter().chain([keep]) {
        repo.write(path, &retained);
    }
    let head = repo.commit();
    let later = retained.replace("retain behavior\n", "keep behavior with a later edit\n");
    for path in files {
        repo.write(path, &later);
    }
    let other_tail = |doc: &str| doc.replace("line 16\n", "adjust the tail\n");
    let main = repo.write(keep, &other_tail(&retained)).commit();
    for (first, second) in repo.patches(&base, &head, &main) {
        assert_eq!(
            reviewable_overlaps(&first, &second)
                .unwrap()
                .into_iter()
                .map(|p| p.path)
                .collect::<Vec<_>>(),
            files
        );
        assert!(matches!(
            survival(&first, &second),
            Survival::Unverifiable { .. }
        ));
        assert!(reviewable_overlaps(&first, &second[..second.len() - 1]).is_err());
    }
    // A same-file edit can restore the original hunk while retaining an
    // unrelated edit elsewhere in that file. The full blob then differs.
    let reverted = repo.write(files[0], &other_tail(&document)).commit();
    let undone = repo.diff(&head, &reverted, false);
    assert_eq!(
        reviewable_overlaps(&repo.diff(&base, &head, false), &undone),
        Err("an original change was reverted")
    );
}

/// Task 27bbf312: every ambiguous later edit is named for review; an exact
/// revert anywhere still decides, and untouched or disjoint paths stay intact.
#[test]
fn later_edits_name_each_ambiguous_path_and_a_revert_decides() {
    let repo = Repo::new();
    let lines: String = (1..=30).map(|n| format!("{n}\n")).collect();
    let lines = lines.as_str();
    let base = repo
        .write("a.rs", lines)
        .write("b.rs", lines)
        .write("c.rs", lines)
        .commit();
    let head = repo
        .write("a.rs", &lines.replace("2\n", "two\n"))
        .write("b.rs", &lines.replace("2\n", "two\n"))
        .write("c.rs", &lines.replace("2\n", "two\n"))
        .commit();
    let edited = repo
        .write("a.rs", &lines.replace("2\n", "TWO\n"))
        .write("b.rs", &lines.replace("2\n", "Two\n"))
        .write(
            "c.rs",
            &lines
                .replace("2\n", "two\n")
                .replace("28\n", "twenty-eight\n"),
        )
        .commit();
    let original = repo.diff(&base, &head, true);
    assert_eq!(
        later_edits(&original, &repo.diff(&head, &edited, true)),
        LaterEdits::Ambiguous {
            paths: vec![
                ("a.rs".into(), "the same file changed again later"),
                ("b.rs".into(), "the same file changed again later"),
            ]
        }
    );
    assert_eq!(later_edits(&original, b""), LaterEdits::Intact);
    let reverted = repo.write("c.rs", lines).commit();
    assert_eq!(
        later_edits(&original, &repo.diff(&head, &reverted, true)),
        LaterEdits::Reverted {
            path: "c.rs".into()
        }
    );
    assert!(matches!(
        later_edits(b"not a patch", b""),
        LaterEdits::Unreadable { .. }
    ));
}

#[test]
fn alternate_review_refuses_overlapping_paths_that_cannot_be_named_exactly() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    let repo = Repo::new();
    let write = |content: &str| {
        for name in [b"raw-\xff", b"raw-\xfe"] {
            std::fs::write(repo.path().join(OsStr::from_bytes(name)), content).unwrap();
        }
        repo.commit()
    };
    let base = write("one\n");
    let head = write("two\n");
    let main = write("three\n");
    let [(original, later), _] = repo.patches(&base, &head, &main);
    assert_eq!(
        later_edits(&original, &later),
        LaterEdits::Unreadable {
            path: None,
            why: "an overlapping path is not valid UTF-8",
        }
    );
}
