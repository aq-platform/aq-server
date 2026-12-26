//! Whether a retained change that is already in the published main's ancestry
//! is still present there. Ancestry alone is not delivery: a later commit can
//! revert the change while its commit stays an ancestor. This module only reads
//! aq-git's full-index patches (`diff.patch`); it publishes, settles and
//! approves nothing.
//!
//! The original change is the patch `source_base..original_head`; the later
//! history is the patch `original_head..published_head`. Each patch is read as
//! per-path transitions: whether the path exists, its blob and its mode, before
//! and after (creations, deletions, renames and copies included). Only the
//! paths the original changed are judged, and each only on what the original
//! changed there:
//! - a path the later patch does not touch still holds the original's result;
//! - a later change to a path or attribute the original did not change is
//!   unrelated and kept (another file, or a mode change after a content edit);
//! - a later change that puts a changed attribute back to its exact pre-change
//!   value is a revert;
//! - disjoint text edits in the same regular file retain the original change;
//!   the extents and shared lines are compared on the intermediate blob;
//! - any other later change of a changed attribute (a different edit of the
//!   same file, a deletion or move, a value Git did not print) is ambiguous,
//!   and so is a patch this reader cannot parse exactly: unverifiable, never
//!   delivered.

mod collisions;
mod renumbered;
mod text_edits;
pub use collisions::{MigrationCollision, catalog_collisions, migration_collisions};
pub use renumbered::Renumbering;
pub(crate) use renumbered::{MIGRATIONS, migration};
use std::collections::BTreeMap;
use text_edits::{Intermediate, TextEdits};

/// The evidence kind recorded when delivery is proven by observed ancestry.
pub const KIND: &str = "aq.delivered-by-ancestry.v1";

/// Whether the original change survives on the published main.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Survival {
    /// Every path the original changed still holds what the original made.
    Intact,
    /// A changed path (or its mode) is back at its exact pre-change state.
    Reverted { path: String },
    /// The patches cannot prove either: a later different change of the same
    /// path, or evidence this reader does not take as exact.
    Unverifiable {
        path: Option<String>,
        why: &'static str,
    },
}

/// One side of a path's transition. `None` blob or mode: Git did not print it
/// because this transition does not change it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Side {
    present: bool,
    blob: Option<String>,
    mode: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
struct Transition<'a> {
    pre: Side,
    post: Side,
    /// The path is a rename source or a rename/copy destination.
    moved: bool,
    edits: Option<TextEdits<'a>>,
}

impl Transition<'_> {
    fn text_undone_by(&self, later: &Self) -> bool {
        self.edits
            .as_ref()
            .zip(later.edits.as_ref())
            .is_some_and(|(first, next)| first.undone_by(next))
    }
}

/// One path as two sections, `away` (a deletion or rename away) then `into`
/// (a creation there): a type change, or a new file at a moved path.
fn compose<'a>(away: Transition<'a>, into: Transition<'a>) -> Option<Transition<'a>> {
    let fits = away.pre.present && !away.post.present && !into.pre.present && into.post.present;
    fits.then_some(Transition {
        pre: away.pre,
        post: into.post,
        moved: away.moved || into.moved,
        edits: None,
    })
}
type Paths<'a> = BTreeMap<Vec<u8>, Transition<'a>>;
/// One rename or copy section of a patch, with its text hunks (if any).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Move<'a> {
    rename: bool,
    from: Vec<u8>,
    to: Vec<u8>,
    body: Vec<&'a [u8]>,
}
/// A parsed patch: its per-path transitions and its rename and copy sections.
#[derive(Default)]
struct Parsed<'a> {
    paths: Paths<'a>,
    moves: Vec<Move<'a>>,
}

/// Why a patch was not taken as exact evidence.
type Refusal = (&'static str, Option<Vec<u8>>);

fn oid(hex: &str) -> bool {
    matches!(hex.len(), 40 | 64) && hex.bytes().all(|b| b.is_ascii_hexdigit())
}
fn mode(text: &str) -> Option<String> {
    (text.len() == 6 && text.bytes().all(|b| (b'0'..=b'7').contains(&b))).then(|| text.into())
}

/// A Git C-quoted path (`"..."` with backslash escapes) or a bare one.
fn unquote(text: &[u8]) -> Option<(Vec<u8>, &[u8])> {
    let mut rest = text.strip_prefix(b"\"")?;
    let mut out = Vec::new();
    loop {
        let (&b, tail) = rest.split_first()?;
        rest = tail;
        match b {
            b'"' => return Some((out, rest)),
            b'\\' => {
                let (&e, tail) = rest.split_first()?;
                rest = tail;
                out.push(match e {
                    b'a' => 7,
                    b'b' => 8,
                    b't' => b'\t',
                    b'n' => b'\n',
                    b'v' => 11,
                    b'f' => 12,
                    b'r' => b'\r',
                    b'"' | b'\\' => e,
                    b'0'..=b'3' => {
                        let digits = rest.get(..2)?;
                        if !digits.iter().all(|d| (b'0'..=b'7').contains(d)) {
                            return None;
                        }
                        rest = &rest[2..];
                        (e - b'0') * 64 + (digits[0] - b'0') * 8 + (digits[1] - b'0')
                    }
                    _ => return None,
                });
            }
            _ => out.push(b),
        }
    }
}
/// The path of a `rename from`-style line: quoted or the whole rest.
fn path_value(text: &[u8]) -> Option<Vec<u8>> {
    if text.starts_with(b"\"") {
        let (path, rest) = unquote(text)?;
        rest.is_empty().then_some(path)
    } else {
        (!text.is_empty()).then(|| text.to_vec())
    }
}
/// A text patch's path marker. Git appends a tab to bare paths with spaces.
fn text_path(line: &[u8], marker: &[u8], prefix: &[u8]) -> Option<Vec<u8>> {
    let text = line.strip_prefix(marker)?;
    let path = path_value(text.strip_suffix(b"\t").unwrap_or(text))?;
    Some(path.strip_prefix(prefix)?.to_vec())
}

fn regular_text_edits<'a>(
    path: &[u8],
    body: &[&'a [u8]],
    content_changed: bool,
    intermediate: Intermediate,
) -> Result<Option<TextEdits<'a>>, Refusal> {
    let malformed = || ("malformed regular file patch", Some(path.to_vec()));
    match body {
        [first, ..] if *first == b"GIT binary patch" || first.starts_with(b"Binary files ") => {
            Ok(None)
        }
        [] if !content_changed => Ok(None),
        [old, new, hunks @ ..]
            if content_changed
                && text_path(old, b"--- ", b"a/").as_deref() == Some(path)
                && text_path(new, b"+++ ", b"b/").as_deref() == Some(path) =>
        {
            TextEdits::parse(hunks, intermediate)
                .map(Some)
                .ok_or_else(malformed)
        }
        _ => Err(malformed()),
    }
}
/// `a/<old> b/<new>` of a `diff --git` line, for a section without a rename or
/// copy (its two paths are then the same).
fn header_paths(text: &[u8]) -> Option<Vec<u8>> {
    if text.starts_with(b"\"") {
        let (old, rest) = unquote(text)?;
        let (new, rest) = unquote(rest.strip_prefix(b" ")?)?;
        let old = old.strip_prefix(b"a/")?;
        return (rest.is_empty() && new.strip_prefix(b"b/") == Some(old)).then(|| old.to_vec());
    }
    // Unquoted: `a/P b/P`, so P is (len - 5) / 2 bytes long.
    let len = text.len().checked_sub(5)?;
    if len % 2 != 0 || len == 0 {
        return None;
    }
    let path = text.strip_prefix(b"a/")?.get(..len / 2)?;
    let rest = &text[2 + len / 2..];
    (rest.strip_prefix(b" b/") == Some(path)).then(|| path.to_vec())
}

fn utf8(bytes: &[u8]) -> Result<&str, &'static str> {
    std::str::from_utf8(bytes).map_err(|_| "header not UTF-8")
}

/// One `diff --git` section's extended header.
#[derive(Default)]
struct Section<'a> {
    body: Vec<&'a [u8]>,
    path: Option<Vec<u8>>,
    from: Option<(bool, Vec<u8>)>,
    to: Option<(bool, Vec<u8>)>,
    old_mode: Option<String>,
    new_mode: Option<String>,
    created: bool,
    deleted: bool,
    index: Option<(String, String, Option<String>)>,
}
impl<'a> Section<'a> {
    fn start(rest: &[u8]) -> Self {
        Self {
            path: header_paths(rest),
            ..Self::default()
        }
    }
    /// Reads one extended header line; `Ok(false)` when the line ends it.
    fn line(&mut self, line: &[u8]) -> Result<bool, &'static str> {
        const ENDS: [&[u8]; 5] = [
            b"--- ",
            b"+++ ",
            b"@@",
            b"GIT binary patch",
            b"Binary files ",
        ];
        if ENDS.iter().any(|e| line.starts_with(e)) {
            return Ok(false);
        }
        let text = |prefix: &[u8]| line.strip_prefix(prefix);
        let bad = "malformed extended header";
        if let Some(v) = text(b"old mode ") {
            self.old_mode = Some(mode(utf8(v)?).ok_or(bad)?);
        } else if let Some(v) = text(b"new mode ") {
            self.new_mode = Some(mode(utf8(v)?).ok_or(bad)?);
        } else if let Some(v) = text(b"new file mode ") {
            self.created = true;
            self.new_mode = Some(mode(utf8(v)?).ok_or(bad)?);
        } else if let Some(v) = text(b"deleted file mode ") {
            self.deleted = true;
            self.old_mode = Some(mode(utf8(v)?).ok_or(bad)?);
        } else if let Some(v) = text(b"rename from ") {
            self.from = Some((true, path_value(v).ok_or(bad)?));
        } else if let Some(v) = text(b"rename to ") {
            self.to = Some((true, path_value(v).ok_or(bad)?));
        } else if let Some(v) = text(b"copy from ") {
            self.from = Some((false, path_value(v).ok_or(bad)?));
        } else if let Some(v) = text(b"copy to ") {
            self.to = Some((false, path_value(v).ok_or(bad)?));
        } else if text(b"similarity index ").is_some() || text(b"dissimilarity index ").is_some() {
        } else if let Some(v) = text(b"index ") {
            let mut parts = utf8(v)?.split(' ');
            let (pre, post) = parts.next().and_then(|r| r.split_once("..")).ok_or(bad)?;
            let suffix = match parts.next() {
                Some(m) => Some(mode(m).ok_or(bad)?),
                None => None,
            };
            if !oid(pre) || !oid(post) || pre.len() != post.len() || parts.next().is_some() {
                return Err("index line without full object names");
            }
            if self.index.is_some() {
                return Err("multiple index lines in one file section");
            }
            let (pre, post) = (pre.to_ascii_lowercase(), post.to_ascii_lowercase());
            self.index = Some((pre, post, suffix));
        } else {
            return Err("unknown extended header line");
        }
        Ok(true)
    }
    /// The section as per-path transitions.
    fn finish(self, parsed: &mut Parsed<'a>, intermediate: Intermediate) -> Result<(), Refusal> {
        let (paths, moves) = (&mut parsed.paths, &mut parsed.moves);
        let (pre_blob, post_blob, same_mode) = match self.index {
            Some((pre, post, mode)) => (Some(pre), Some(post), mode),
            None => (None, None, None),
        };
        let old_mode = self.old_mode.or_else(|| same_mode.clone());
        let new_mode = self.new_mode.or(same_mode);
        let side = |blob: Option<String>, mode: Option<String>| Side {
            present: true,
            blob,
            mode,
        };
        let mut put = |path: Vec<u8>, t: Transition<'a>| {
            let t = match paths.remove(&path) {
                None => Some(t),
                Some(first) if first.post.present => compose(t, first),
                Some(first) => compose(first, t),
            };
            let t = t.ok_or(("a path appears twice in one patch", Some(path.clone())))?;
            paths.insert(path, t);
            Ok(())
        };
        match (self.from, self.to) {
            (Some((rename, from)), Some((same, to)))
                if rename == same && !self.created && !self.deleted =>
            {
                moves.push(Move {
                    rename,
                    from: from.clone(),
                    to: to.clone(),
                    body: self.body,
                });
                if rename {
                    let pre = side(pre_blob.clone(), old_mode.clone());
                    put(
                        from,
                        Transition {
                            pre,
                            post: Side::default(),
                            moved: true,
                            edits: None,
                        },
                    )?;
                }
                let post = side(post_blob, new_mode);
                put(
                    to,
                    Transition {
                        pre: Side::default(),
                        post,
                        moved: true,
                        edits: None,
                    },
                )
            }
            (None, None) => {
                let path = self.path.ok_or(("unparsed diff --git paths", None))?;
                let absent = |blob: &Option<String>| {
                    blob.as_deref()
                        .is_some_and(|b| b.bytes().all(|c| c == b'0'))
                };
                let t = match (self.created, self.deleted) {
                    (true, false) if absent(&pre_blob) || pre_blob.is_none() => Transition {
                        pre: Side::default(),
                        post: side(post_blob, new_mode),
                        moved: false,
                        edits: None,
                    },
                    (false, true) if absent(&post_blob) || post_blob.is_none() => Transition {
                        pre: side(pre_blob, old_mode),
                        post: Side::default(),
                        moved: false,
                        edits: None,
                    },
                    (false, false) if old_mode.is_some() && new_mode.is_some() => {
                        let edits = if old_mode == new_mode
                            && matches!(old_mode.as_deref(), Some("100644" | "100755"))
                        {
                            if absent(&pre_blob) || absent(&post_blob) {
                                return Err(("inconsistent file section", Some(path)));
                            }
                            regular_text_edits(
                                &path,
                                &self.body,
                                changed(&pre_blob, &post_blob),
                                intermediate,
                            )?
                        } else {
                            None
                        };
                        Transition {
                            edits,
                            pre: side(pre_blob, old_mode),
                            post: side(post_blob, new_mode),
                            moved: false,
                        }
                    }
                    _ => return Err(("inconsistent file section", Some(path))),
                };
                put(path, t)
            }
            _ => Err(("incomplete rename or copy header", self.path)),
        }
    }
}

/// A full-index patch as per-path transitions.
fn transitions(patch: &[u8], intermediate: Intermediate) -> Result<Parsed<'_>, Refusal> {
    let mut paths = Parsed::default();
    if patch.is_empty() {
        return Ok(paths);
    }
    let patch = patch
        .strip_suffix(b"\n")
        .ok_or(("patch ends mid-line", None))?;
    let mut section: Option<Section> = None;
    let mut in_header = false;
    for line in patch.split(|b| *b == b'\n') {
        if let Some(rest) = line.strip_prefix(b"diff --git ") {
            if let Some(done) = section.replace(Section::start(rest)) {
                done.finish(&mut paths, intermediate)?;
            }
            in_header = true;
            continue;
        }
        if !in_header {
            if let Some(current) = section.as_mut() {
                current.body.push(line);
            } else if !line.is_empty() {
                return Err(("text outside a file section", None));
            }
            continue;
        }
        let current = section.as_mut().expect("a header belongs to a section");
        in_header = current
            .line(line)
            .map_err(|why| (why, current.path.clone()))?;
        if !in_header {
            current.body.push(line);
        }
    }
    if let Some(done) = section {
        done.finish(&mut paths, intermediate)?;
    }
    Ok(paths)
}

/// Sorted raw paths pinned by a complete original patch. Renames contribute
/// both endpoints, and a copy contributes its changed destination.
pub(crate) fn changed_paths(patch: &[u8]) -> Result<Vec<Vec<u8>>, &'static str> {
    transitions(patch, Intermediate::After)
        .map(|parsed| parsed.paths.into_keys().collect())
        .map_err(|(why, _)| why)
}

/// Require a shared changed path between the retained and amended task patches.
pub(crate) fn related(original: &[u8], amended: &[u8]) -> bool {
    match (
        transitions(original, Intermediate::After),
        transitions(amended, Intermediate::After),
    ) {
        (Ok(original), Ok(amended)) => original
            .paths
            .keys()
            .any(|path| amended.paths.contains_key(path)),
        _ => false,
    }
}

/// Two known values that differ; an unprinted value is unchanged.
fn changed(pre: &Option<String>, post: &Option<String>) -> bool {
    matches!((pre, post), (Some(a), Some(b)) if a != b)
}
/// One attribute the original changed (`then`), judged by the later one.
fn attribute(
    then: (&Option<String>, &Option<String>),
    later: (&Option<String>, &Option<String>),
) -> Judged {
    if !changed(then.0, then.1) || !changed(later.0, later.1) {
        // Not the original's change, or untouched since.
        return Judged::Intact;
    }
    if later.1 == then.0 {
        Judged::Reverted
    } else {
        Judged::Ambiguous("the same file changed again later")
    }
}
/// Why a file the original created and a later commit moved is not delivered.
const MOVED_CREATION: &str = "a created file moved later";
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Judged {
    Intact,
    Ambiguous(&'static str),
    Reverted,
}
impl Judged {
    /// An exact revert outranks an ambiguity, which outranks intact.
    fn rank(self) -> u8 {
        match self {
            Self::Intact => 0,
            Self::Ambiguous(_) => 1,
            Self::Reverted => 2,
        }
    }
}

/// One path the original changed, against the later patch's transition of it.
fn judge(then: &Transition<'_>, later: &Transition<'_>) -> Result<Judged, &'static str> {
    let (at_head, now) = (&then.post, &later.post);
    let agree = |a: &Option<String>, b: &Option<String>| a.is_none() || b.is_none() || a == b;
    if at_head.present != later.pre.present
        || !agree(&at_head.blob, &later.pre.blob)
        || !agree(&at_head.mode, &later.pre.mode)
    {
        return Err("the patches disagree on the original head");
    }
    if let (Some(first), Some(next)) = (&then.edits, &later.edits)
        && !first.intermediate_agrees(next)
    {
        return Err("the hunks disagree on lines in the original head");
    }
    Ok(match (then.pre.present, at_head.present) {
        // A creation: undone only by deleting the path (not by moving it).
        (false, true) if !now.present && !later.moved => Judged::Reverted,
        (false, true) if !now.present => Judged::Ambiguous(MOVED_CREATION),
        (false, true) => Judged::Ambiguous("a created file changed later"),
        // A deletion: undone by the exact pre-change file at the path.
        (true, false) => {
            let exact = |a: &Option<String>, b: &Option<String>| a.is_some() && a == b;
            if exact(&then.pre.blob, &now.blob) && exact(&then.pre.mode, &now.mode) {
                Judged::Reverted
            } else {
                Judged::Ambiguous("a deleted path exists again")
            }
        }
        (true, true) if !now.present => {
            Judged::Ambiguous("a changed file was deleted or moved later")
        }
        (true, true) => {
            let content = attribute(
                (&then.pre.blob, &at_head.blob),
                (&later.pre.blob, &now.blob),
            );
            let content = match (&content, &then.edits, &later.edits) {
                (Judged::Ambiguous(_), Some(first), Some(next)) if first.disjoint_from(next) => {
                    Judged::Intact
                }
                _ => content,
            };
            let mode = attribute(
                (&then.pre.mode, &at_head.mode),
                (&later.pre.mode, &now.mode),
            );
            if content.rank() >= mode.rank() {
                content
            } else {
                mode
            }
        }
        (false, false) => Judged::Intact,
    })
}

/// Whether the change `original` (source base to original head) survives on
/// the published main, judged from `later` (original head to published main).
/// Both are `git_diff_binary_full_index_v1` patches; `later` is empty when the
/// original head is the published main.
pub fn survival(original: &[u8], later: &[u8]) -> Survival {
    judge_patches(original, later, false).0
}

/// [`survival`], except that a migration the original created and the later
/// history only renumbered (see [`Renumbering`]) counts as intact. Every other
/// path is judged exactly as [`survival`] judges it. Returns the renumberings
/// it accepted, in path order, for the caller's receipt.
pub fn survival_renumbered(original: &[u8], later: &[u8]) -> (Survival, Vec<Renumbering>) {
    judge_patches(original, later, true)
}

fn judge_patches(original: &[u8], later: &[u8], renumber: bool) -> (Survival, Vec<Renumbering>) {
    let unverifiable = |(why, path): Refusal| Survival::Unverifiable {
        path: path.map(|p| String::from_utf8_lossy(&p).into_owned()),
        why,
    };
    let (original, later) = match (
        transitions(original, Intermediate::After),
        transitions(later, Intermediate::Before),
    ) {
        (Ok(o), Ok(l)) => (o, l),
        (Err(e), _) | (_, Err(e)) => return (unverifiable(e), Vec::new()),
    };
    let mut worst = (Judged::Intact, None);
    let mut renumbered = Vec::new();
    for (path, then) in &original.paths {
        let Some(after) = later.paths.get(path) else {
            continue;
        };
        let mut judged = match judge(then, after) {
            Ok(j) => j,
            Err(why) => return (unverifiable((why, Some(path.clone()))), Vec::new()),
        };
        if renumber && judged == Judged::Ambiguous(MOVED_CREATION) {
            judged = match renumbered::judge(path, then, after, &later) {
                Ok(renumbering) => {
                    renumbered.push(renumbering);
                    Judged::Intact
                }
                Err(why) => Judged::Ambiguous(why),
            };
        }
        if judged.rank() > worst.0.rank() {
            worst = (judged, Some(path));
        }
    }
    let path = worst.1.map(|p| String::from_utf8_lossy(p).into_owned());
    let survival = match worst.0 {
        Judged::Intact => Survival::Intact,
        Judged::Reverted => Survival::Reverted {
            path: path.unwrap_or_default(),
        },
        Judged::Ambiguous(why) => Survival::Unverifiable { path, why },
    };
    if survival != Survival::Intact {
        renumbered.clear();
    }
    (survival, renumbered)
}

/// An exact path whose later text edit needs an explicit review.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Overlap {
    pub path: String,
    pub reason: &'static str,
}

/// List every ambiguous path that can be reviewed. A malformed patch, a
/// reverted change or a removed path cannot be cleared by this review.
pub fn reviewable_overlaps(original: &[u8], later: &[u8]) -> Result<Vec<Overlap>, &'static str> {
    let parse_error = |(why, _): Refusal| why;
    let original = transitions(original, Intermediate::After).map_err(parse_error)?;
    let later = transitions(later, Intermediate::Before).map_err(parse_error)?;
    let mut paths = Vec::new();
    for (path, then) in &original.paths {
        let Some(next) = later.paths.get(path) else {
            continue;
        };
        match judge(then, next)? {
            Judged::Intact => {}
            Judged::Reverted => return Err("an original change was reverted"),
            Judged::Ambiguous(_) if then.text_undone_by(next) => {
                return Err("an original change was reverted");
            }
            Judged::Ambiguous(reason) if next.edits.is_some() => {
                let path = std::str::from_utf8(path).map_err(|_| "path is not valid UTF-8")?;
                paths.push(Overlap {
                    path: path.into(),
                    reason,
                });
            }
            Judged::Ambiguous(_) => {
                return Err("an original path was removed or is not reviewable as text");
            }
        }
    }
    if !(1..=32).contains(&paths.len()) {
        return Err("expected between one and 32 overlapping paths");
    }
    Ok(paths)
}

/// Every later change of a path the original changed, judged against the
/// original as [`survival`] judges it, but naming each ambiguous path rather
/// than only the first. An exact revert or an unreadable patch still decides
/// alone: neither can be reviewed into a delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaterEdits {
    /// No later change touched what the original changed.
    Intact,
    /// A changed path (or its mode) is back at its exact pre-change state.
    Reverted { path: String },
    /// Later different changes of these paths (with why): a reviewer must
    /// judge each against the original criteria.
    Ambiguous { paths: Vec<(String, &'static str)> },
    /// The patches are not exact evidence.
    Unreadable {
        path: Option<String>,
        why: &'static str,
    },
}

/// [`LaterEdits`] of `original` (source base to original head) under `later`
/// (original head to the integrated head).
pub fn later_edits(original: &[u8], later: &[u8]) -> LaterEdits {
    let lossy = |p: &[u8]| String::from_utf8_lossy(p).into_owned();
    let (original, later) = match (
        transitions(original, Intermediate::After),
        transitions(later, Intermediate::Before),
    ) {
        (Ok(o), Ok(l)) => (o, l),
        (Err((why, path)), _) | (_, Err((why, path))) => {
            return LaterEdits::Unreadable {
                path: path.as_deref().map(lossy),
                why,
            };
        }
    };
    let mut reverted = None;
    let mut ambiguous = Vec::new();
    for (path, then) in &original.paths {
        let Some(after) = later.paths.get(path) else {
            continue;
        };
        match judge(then, after) {
            Err(why) => {
                return LaterEdits::Unreadable {
                    path: Some(lossy(path)),
                    why,
                };
            }
            Ok(Judged::Reverted) => {
                reverted.get_or_insert_with(|| lossy(path));
            }
            Ok(Judged::Ambiguous(_)) if then.text_undone_by(after) => {
                reverted.get_or_insert_with(|| lossy(path));
            }
            Ok(Judged::Ambiguous(why)) => {
                let Ok(path) = std::str::from_utf8(path) else {
                    return LaterEdits::Unreadable {
                        path: None,
                        why: "an overlapping path is not valid UTF-8",
                    };
                };
                ambiguous.push((path.to_owned(), why));
            }
            Ok(Judged::Intact) => {}
        }
    }
    match (reverted, ambiguous.is_empty()) {
        (Some(path), _) => LaterEdits::Reverted { path },
        (None, true) => LaterEdits::Intact,
        (None, false) => LaterEdits::Ambiguous { paths: ambiguous },
    }
}

/// [`survival_renumbered`] for a reviewed settlement (task d864d725): every
/// later text edit that overlaps the original's own hunks is listed for a
/// reviewer instead of refused, each with why the proof could not decide it.
/// An exact revert (of a path, an attribute or the original's text) and every
/// other ambiguity or unreadable patch still decide alone, as in
/// [`survival_renumbered`]: a review cannot clear them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reviewable {
    /// Nothing needs a review: [`Survival::Intact`].
    Intact,
    /// A changed path is back at its exact pre-change state.
    Reverted { path: String },
    /// Only later text edits overlapping the original's hunks, in path order.
    Overlaps(Vec<Overlap>),
    /// Anything else the proof refuses.
    Unverifiable {
        path: Option<String>,
        why: &'static str,
    },
}

/// [`Reviewable`] of `original` under `later`, with the renumberings the
/// proof accepted (empty unless the verdict is `Intact` or `Overlaps`).
pub fn reviewable_survival(original: &[u8], later: &[u8]) -> (Reviewable, Vec<Renumbering>) {
    let lossy = |p: &[u8]| String::from_utf8_lossy(p).into_owned();
    let (original, later) = match (
        transitions(original, Intermediate::After),
        transitions(later, Intermediate::Before),
    ) {
        (Ok(o), Ok(l)) => (o, l),
        (Err((why, path)), _) | (_, Err((why, path))) => {
            let path = path.as_deref().map(lossy);
            return (Reviewable::Unverifiable { path, why }, Vec::new());
        }
    };
    let mut reverted = None;
    let mut other = None;
    let mut overlaps = Vec::new();
    let mut renumbered = Vec::new();
    for (path, then) in &original.paths {
        let Some(after) = later.paths.get(path) else {
            continue;
        };
        let judged = match judge(then, after) {
            Ok(judged) => judged,
            Err(why) => {
                let path = Some(lossy(path));
                return (Reviewable::Unverifiable { path, why }, Vec::new());
            }
        };
        match judged {
            Judged::Intact => {}
            Judged::Reverted => {
                reverted.get_or_insert_with(|| lossy(path));
            }
            Judged::Ambiguous(MOVED_CREATION) => {
                match renumbered::judge(path, then, after, &later) {
                    Ok(renumbering) => renumbered.push(renumbering),
                    Err(why) => {
                        other.get_or_insert((lossy(path), why));
                    }
                }
            }
            Judged::Ambiguous(_) if then.text_undone_by(after) => {
                reverted.get_or_insert_with(|| lossy(path));
            }
            Judged::Ambiguous(reason) if then.edits.is_some() && after.edits.is_some() => {
                match std::str::from_utf8(path) {
                    Ok(path) => overlaps.push(Overlap {
                        path: path.into(),
                        reason,
                    }),
                    Err(_) => {
                        other
                            .get_or_insert((lossy(path), "an overlapping path is not valid UTF-8"));
                    }
                }
            }
            Judged::Ambiguous(why) => {
                other.get_or_insert((lossy(path), why));
            }
        }
    }
    let verdict = match (reverted, other) {
        (Some(path), _) => Reviewable::Reverted { path },
        (None, Some((path, why))) => Reviewable::Unverifiable {
            path: Some(path),
            why,
        },
        (None, None) if overlaps.is_empty() => Reviewable::Intact,
        (None, None) => Reviewable::Overlaps(overlaps),
    };
    if !matches!(verdict, Reviewable::Intact | Reviewable::Overlaps(_)) {
        renumbered.clear();
    }
    (verdict, renumbered)
}

#[cfg(test)]
mod git_tests;
