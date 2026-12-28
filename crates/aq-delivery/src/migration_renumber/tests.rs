//! Renumbering against a bare "forge" repository with the real git and the
//! repository's own scripts (copied from `scripts/` into the fixture's main).
use super::*;
use std::path::Path;

const MIGRATIONS: &str = "crates/aq-server/migrations";
const BRANCH_A: &str = "refs/heads/aq/00000000-0000-4000-8000-00000000000a";
const BRANCH_B: &str = "refs/heads/aq/00000000-0000-4000-8000-00000000000b";

fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_NAME", "fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn migration(number: u32) -> String {
    format!(
        "-- migration {number}\nUPDATE meta SET value='{number}' WHERE key='state_format_version';\n"
    )
}

/// A bare forge with `main` (migrations 1 and 2, the two scripts and a
/// source file), and a clone to make commits in.
struct Forge {
    _dir: tempfile::TempDir,
    bare: PathBuf,
    work: PathBuf,
    scratch: PathBuf,
}
impl Forge {
    fn new(with_tools: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (bare, work, scratch) = (
            dir.path().join("forge.git"),
            dir.path().join("work"),
            dir.path().join("scratch"),
        );
        std::fs::create_dir_all(&scratch).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        git(
            dir.path(),
            &["init", "--quiet", "--bare", "-b", "main", "forge.git"],
        );
        // Production forges serve partial clones: the scratch clone is blobless.
        git(&bare, &["config", "uploadpack.allowFilter", "true"]);
        git(&work, &["init", "--quiet", "-b", "main"]);
        let forge = Self {
            _dir: dir,
            bare,
            work,
            scratch,
        };
        if with_tools {
            let scripts = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts");
            for script in [RENUMBER_SCRIPT, CATALOG_SCRIPT] {
                let name = Path::new(script).file_name().unwrap();
                forge.write(
                    script,
                    &std::fs::read_to_string(scripts.join(name)).unwrap(),
                );
            }
        }
        forge.write(&format!("{MIGRATIONS}/0001_one.sql"), &migration(1));
        forge.write(&format!("{MIGRATIONS}/0002_two.sql"), &migration(2));
        forge.write("src/lib.rs", "// shared\nfn base() {}\n");
        forge.write("docs/notes.md", "# Notes\n");
        forge.commit("base");
        forge.push("main");
        forge
    }
    fn write(&self, path: &str, text: &str) {
        let path = self.work.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    fn commit(&self, message: &str) -> String {
        git(&self.work, &["add", "--all"]);
        git(&self.work, &["commit", "--quiet", "-m", message]);
        git(&self.work, &["rev-parse", "HEAD"])
    }
    fn push(&self, to: &str) {
        let bare = self.bare.to_str().unwrap();
        git(
            &self.work,
            &["push", "--quiet", "--force", bare, &format!("HEAD:{to}")],
        );
    }
    /// A task branch off main that adds migration `number` under `name` and
    /// writes the number where the renumbering script rewrites it.
    fn branch_adding(&self, branch: &str, number: u32, name: &str) -> String {
        git(&self.work, &["checkout", "--quiet", "--detach", "main"]);
        self.write(
            &format!("{MIGRATIONS}/{number:04}_{name}.sql"),
            &migration(number),
        );
        self.write(
            &format!("src/{name}.rs"),
            &format!("// {name} needs migration {number}\npub const FORMAT: u32 = {number};\n"),
        );
        let head = self.commit(name);
        self.push(branch);
        head
    }
    /// Main gains `branch` as a merge commit, the way a merged pull request lands.
    fn merge_into_main(&self, branch: &str) -> String {
        let bare = self.bare.to_str().unwrap();
        git(
            &self.work,
            &[
                "fetch",
                "--quiet",
                bare,
                &format!("+{branch}:refs/tmp/merged"),
            ],
        );
        git(&self.work, &["checkout", "--quiet", "main"]);
        git(
            &self.work,
            &[
                "merge",
                "--quiet",
                "--no-ff",
                "--no-edit",
                "refs/tmp/merged",
            ],
        );
        self.push("main");
        git(&self.work, &["rev-parse", "HEAD"])
    }
    /// Two results add migration 3 and the first is on main: the second's head.
    fn clash(&self) -> String {
        self.branch_adding(BRANCH_A, 3, "first");
        let b = self.branch_adding(BRANCH_B, 3, "second");
        self.merge_into_main(BRANCH_A);
        b
    }
    /// Renumbers `BRANCH_B` at `head`, which fails and pushes nothing.
    async fn failed(&self, head: &str) -> (&'static str, String) {
        let done = self.renumber(BRANCH_B, &[head], Uuid::new_v4()).await;
        assert_eq!(self.head(BRANCH_B), head, "nothing pushed");
        let Renumbered::Failed { reason, output } = done else {
            panic!("{done:?}");
        };
        (reason, output)
    }
    fn head(&self, branch: &str) -> String {
        git(&self.bare, &["rev-parse", branch])
    }
    fn remote(&self) -> ForgeRemote {
        ForgeRemote {
            url: format!("file://{}", self.bare.display()),
            header: None,
        }
    }
    async fn renumber(&self, branch: &str, accepted: &[&str], operation: Uuid) -> Renumbered {
        self.renumber_with_draft_check(branch, accepted, operation, false)
            .await
    }

    async fn renumber_with_draft_check(
        &self,
        branch: &str,
        accepted: &[&str],
        operation: Uuid,
        draft_at_push: bool,
    ) -> Renumbered {
        let remote = self.remote();
        renumber(
            &RenumberJob {
                version_tool_enabled: true,
                remote: &remote,
                branch,
                default_branch: "main",
                accepted,
                operation,
                at_s: 1_800_000_000,
                scratch: &self.scratch,
                timeout: Duration::from_secs(120),
                output_bytes: 4096,
            },
            async { Ok(draft_at_push) },
        )
        .await
        .unwrap()
    }
    /// The migrations and the catalog's answer at `commit`.
    fn catalog_at(&self, commit: &str) -> (Vec<String>, std::process::Output) {
        let tree = self._dir.path().join(format!("tree-{commit}"));
        let bare = self.bare.to_str().unwrap();
        git(&self.work, &["fetch", "--quiet", bare, commit]);
        git(
            &self.work,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                tree.to_str().unwrap(),
                commit,
            ],
        );
        let mut names: Vec<String> = std::fs::read_dir(tree.join(MIGRATIONS))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        let catalog = std::process::Command::new("python3")
            .arg(tree.join(CATALOG_SCRIPT))
            .arg("--root")
            .arg(&tree)
            .output()
            .unwrap();
        (names, catalog)
    }
}

/// Two results add migration 3. Once the first is on main, the second is
/// renumbered to 4 on its own branch: main merged in, the number rewritten
/// where the branch wrote it, the catalog passing, nothing returned.
#[tokio::test]
async fn the_second_result_adding_the_same_number_is_renumbered_after_main() {
    let forge = Forge::new(true);
    let a = forge.branch_adding(BRANCH_A, 3, "first");
    forge.branch_adding(BRANCH_B, 3, "second");
    // Live 2026-11-29: the branch also edits files main has, so the script's
    // diff against main needs blobs the blobless clone had not fetched (more
    // than one: git 2.56's `diff --quiet` fetches the first it compares).
    forge.write(
        "src/lib.rs",
        "// shared\nfn base() {}\n// second needs migration 3\n",
    );
    forge.write("docs/notes.md", "# Notes\n\nSecond adds migration 3.\n");
    let b = forge.commit("second edits lib.rs");
    forge.push(BRANCH_B);
    // Before the first merges there is nothing to renumber.
    let operation = Uuid::new_v4();
    let main = forge.head("main");
    assert_eq!(
        forge.renumber(BRANCH_A, &[&a], operation).await,
        Renumbered::Current { main: main.clone() }
    );
    let main = forge.merge_into_main(BRANCH_A);
    let (names, catalog) = forge.catalog_at(&main);
    assert!(catalog.status.success(), "main passes: {names:?}");

    assert_eq!(
        forge
            .renumber_with_draft_check(BRANCH_B, &[&b], operation, true)
            .await,
        Renumbered::OwnerDraft
    );
    assert_eq!(
        forge.head(BRANCH_B),
        b,
        "draft conversion keeps the branch head"
    );
    let pushed = forge.renumber(BRANCH_B, &[&b], operation).await;
    let Renumbered::Pushed {
        from,
        main: base,
        head,
    } = pushed.clone()
    else {
        panic!("{pushed:?}");
    };
    assert_eq!((from.as_str(), base.as_str()), (b.as_str(), main.as_str()));
    assert_eq!(forge.head(BRANCH_B), head, "pushed to the task branch");
    assert_eq!(forge.head("main"), main, "main is untouched");
    let (names, catalog) = forge.catalog_at(&head);
    assert_eq!(
        names,
        [
            "0001_one.sql",
            "0002_two.sql",
            "0003_first.sql",
            "0004_second.sql"
        ]
    );
    assert!(
        catalog.status.success(),
        "{}",
        String::from_utf8_lossy(&catalog.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&catalog.stdout).trim(), "4");
    let show = |path: &str| git(&forge.bare, &["show", &format!("{head}:{path}")]);
    assert!(show(&format!("{MIGRATIONS}/0004_second.sql")).contains("value='4'"));
    assert!(show("src/second.rs").contains("pub const FORMAT: u32 = 4;"));
    assert!(show("src/first.rs").contains("pub const FORMAT: u32 = 3;"));
    assert!(show("src/lib.rs").contains("second needs migration 4"));
    assert!(show("docs/notes.md").contains("adds migration 4"));
    // The head merges main into the result and carries the operation.
    let parents = git(
        &forge.bare,
        &["rev-list", "--parents", "-n", "1", &format!("{head}^")],
    );
    assert_eq!(
        parents,
        format!(
            "{} {b} {main}",
            git(&forge.bare, &["rev-parse", &format!("{head}^")])
        )
    );
    let message = git(&forge.bare, &["log", "-1", "--format=%B", &head]);
    assert!(
        message.contains(&format!("{OPERATION_TRAILER}: {operation}")),
        "{message}"
    );

    // A replay of the same operation finds its own push; another one does not.
    assert_eq!(forge.renumber(BRANCH_B, &[&b], operation).await, pushed);
    assert_eq!(
        forge.renumber(BRANCH_B, &[&b], Uuid::new_v4()).await,
        Renumbered::Moved
    );
    // The renumbered head itself, accepted, needs nothing more.
    assert_eq!(
        forge.renumber(BRANCH_B, &[&head], Uuid::new_v4()).await,
        Renumbered::Current { main }
    );
}

/// A real content conflict with main is not renumbered: nothing is pushed.
#[tokio::test]
async fn a_content_conflict_with_main_is_reported_and_nothing_is_pushed() {
    let forge = Forge::new(true);
    git(&forge.work, &["checkout", "--quiet", "--detach", "main"]);
    forge.write(&format!("{MIGRATIONS}/0003_conflicting.sql"), &migration(3));
    forge.write("src/lib.rs", "// the branch's line\nfn base() {}\n");
    let head = forge.commit("branch edits the shared line");
    forge.push(BRANCH_B);
    git(&forge.work, &["checkout", "--quiet", "main"]);
    forge.write(&format!("{MIGRATIONS}/0003_main.sql"), &migration(3));
    forge.write("src/lib.rs", "// main's line\nfn base() {}\n");
    let main = forge.commit("main edits the shared line");
    forge.push("main");

    assert_eq!(
        forge.renumber(BRANCH_B, &[&head], Uuid::new_v4()).await,
        Renumbered::Conflict { main }
    );
    assert_eq!(forge.head(BRANCH_B), head);
}

/// A forge branch at none of the accepted heads is not touched, nor one the
/// forge does not have; and a repository without the tools on main is not
/// renumbered.
#[tokio::test]
async fn a_moved_or_missing_branch_or_no_tool_on_main_pushes_nothing() {
    let forge = Forge::new(true);
    let head = forge.branch_adding(BRANCH_B, 3, "second");
    let other = "0".repeat(40);
    assert_eq!(
        forge.renumber(BRANCH_B, &[&other], Uuid::new_v4()).await,
        Renumbered::Moved
    );
    assert_eq!(
        forge.renumber(BRANCH_A, &[&head], Uuid::new_v4()).await,
        Renumbered::NoBranch
    );
    assert_eq!(forge.head(BRANCH_B), head);
}

/// Live 2026-11-29: a failure answered `not_mergeable {}` and said nothing.
/// Each way one fails names its reason and carries the end of what failed,
/// and nothing is pushed.
#[tokio::test]
async fn each_failure_names_its_reason_and_what_failed() {
    // Main has no tool.
    let forge = Forge::new(false);
    let b = forge.clash();
    let (reason, output) = forge.failed(&b).await;
    assert_eq!(reason, "no_tool");
    assert!(output.contains(RENUMBER_SCRIPT), "{output}");
    // Main's tool, or its catalog after it, fails.
    for (script, text, reason, said) in [
        (
            RENUMBER_SCRIPT,
            "import sys\nprint('renumber broke', file=sys.stderr)\nsys.exit(2)\n",
            "renumber_failed",
            "renumber broke",
        ),
        (
            CATALOG_SCRIPT,
            "def state_format(root):\n    return 4\nif __name__ == '__main__':\n    raise SystemExit('catalog broke')\n",
            "catalog_failed",
            "catalog broke",
        ),
    ] {
        let forge = Forge::new(true);
        let b = forge.clash();
        forge.write(script, text);
        forge.commit("break a tool");
        forge.push("main");
        assert_eq!(forge.failed(&b).await, (reason, said.to_owned()));
    }
    // Main does not merge, without a conflict: an unrelated history.
    let forge = Forge::new(true);
    git(
        &forge.work,
        &["checkout", "--quiet", "--orphan", "unrelated"],
    );
    forge.write(&format!("{MIGRATIONS}/0003_unrelated.sql"), &migration(3));
    let head = forge.commit("unrelated");
    forge.push(BRANCH_B);
    let (reason, output) = forge.failed(&head).await;
    assert_eq!(reason, "merge_failed");
    assert!(output.contains("unrelated histories"), "{output}");
}

/// The kept output is the end of it, bounded, at a character boundary.
#[test]
fn the_kept_output_is_its_bounded_end() {
    assert_eq!(tail("  aé the end \n", 9), "the end");
    assert_eq!(tail("aé", 1), "");
    assert_eq!(tail("whole", 0), "");
}

/// The credential is only ever handed to git, never printed.
#[test]
fn the_remote_header_is_redacted() {
    let remote = ForgeRemote {
        url: "https://example.test/acme/widgets.git".into(),
        header: Some(format!("Authorization: Basic {}", "c2VjcmV0")),
    };
    let shown = format!("{remote:?}");
    assert!(
        !shown.contains("c2VjcmV0") && shown.contains("<redacted>"),
        "{shown}"
    );
}

#[tokio::test]
async fn prepares_independent_and_linked_versions_using_only_the_live_targets_tool() {
    let forge = Forge::new(false);
    // The tool belongs to the target. Never execute the PR's replacement.
    forge.write(
        VERSION_SCRIPT,
        r#"import argparse, os, pathlib, subprocess
p = argparse.ArgumentParser()
p.add_argument('--root', type=pathlib.Path)
p.add_argument('--base')
p.add_argument('--check', action='store_true')
a = p.parse_args()
assert os.getcwd() == str(a.root)
assert 'GIT_CONFIG_VALUE_4' not in os.environ
def number(key):
    return int(subprocess.check_output(['git','show',a.base+':'+key]))
db, api = number('db')+1, number('api')+1
expected = {'db':db,'schema':db,'api':api}
if a.check:
    raise SystemExit(int(any((a.root/key).read_text() != str(n) for key,n in expected.items())))
for key,n in expected.items():
    (a.root/key).write_text(str(n))
"#,
    );
    forge.write("db", "7");
    forge.write("schema", "7");
    forge.write("api", "41");
    forge.commit("install the trusted version recipe");
    forge.push("main");
    git(&forge.work, &["checkout", "--quiet", "--detach", "main"]);
    forge.write(VERSION_SCRIPT, "raise SystemExit('candidate tool ran')");
    forge.write("feature", "ready");
    let original = forge.commit("work on a feature");
    forge.push(BRANCH_B);
    git(&forge.work, &["checkout", "--quiet", "main"]);
    forge.write("api", "42");
    let base = forge.commit("another API change landed");
    forge.push("main");
    let operation = Uuid::new_v4();
    let pushed = forge.renumber(BRANCH_B, &[&original], operation).await;
    let Renumbered::Pushed { main, head, .. } = &pushed else {
        panic!("{pushed:?}")
    };
    assert_eq!(main, &base);
    for (name, expected) in [
        ("db", "8"),
        ("schema", "8"),
        ("api", "43"),
        ("feature", "ready"),
    ] {
        assert_eq!(
            git(&forge.bare, &["show", &format!("{head}:{name}")]),
            expected
        );
    }
    assert_eq!(
        forge.renumber(BRANCH_B, &[&original], operation).await,
        pushed
    );
    assert_eq!(
        forge.renumber(BRANCH_B, &[head], Uuid::new_v4()).await,
        Renumbered::Current { main: base }
    );
    assert_eq!(&forge.head(BRANCH_B), head);
}

#[tokio::test]
async fn incomplete_version_updates_are_never_published() {
    let forge = Forge::new(false);
    forge.write(
        VERSION_SCRIPT,
        "import sys\nif '--check' in sys.argv: sys.exit(1)\nopen('partial','w').close()\n",
    );
    forge.commit("broken version preparation");
    forge.push("main");
    let head = forge.branch_adding(BRANCH_B, 3, "feature");
    assert_eq!(forge.failed(&head).await.0, "catalog_failed");
}
