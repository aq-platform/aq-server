//! A migration the original created and the later history only renumbered
//! (server #465: `0220_terminal_retention_confirmations.sql` reached main as
//! `0231_terminal_retention_confirmations.sql`, identical but for its
//! `state_format_version` stamp, 220 to 231).
//!
//! `scripts/renumber-migrations.py` (and the host's
//! `branch.renumber_migrations`, which runs it) renames a migration the branch
//! adds to follow main's newest one and rewrites its stamp. Judged as an
//! ordinary path, the created file "moved later" and is unverifiable. This
//! judgment accepts exactly that transformation and nothing else:
//! - the created path is a migration (`crates/aq-server/migrations/NNNN_desc.sql`)
//!   whose exact created blob the later patch renames, once, to a higher
//!   number with the same description, a new path that main did not hold;
//! - no other later section copies it, and no other migration with the same
//!   description appears in the later history (an ambiguous copy);
//! - the rename's text hunks change one line only: the stamp
//!   `UPDATE meta SET value='N' WHERE key='state_format_version';` with the
//!   old number becomes the same statement with the new number;
//! - the file stays a regular, non-executable file.
//!
//! Anything else (a further edit, a revert of the stamp, a second copy, a
//! mode change, a patch this reader cannot parse exactly) stays unverifiable.
use super::{
    Parsed, Transition,
    text_edits::{Intermediate, TextEdits},
    text_path,
};
use serde::Serialize;

/// The migration catalog `scripts/renumber-migrations.py` renumbers.
pub const MIGRATIONS: &str = "crates/aq-server/migrations/";
const REGULAR: &str = "100644";

/// One created migration that the later history renumbered and nothing else.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Renumbering {
    /// The path the original created.
    pub from: String,
    /// The path the later history renamed it to.
    pub to: String,
    pub from_number: u32,
    pub to_number: u32,
}

/// `(number, description)` of a catalog migration path.
pub(crate) fn migration(path: &[u8]) -> Option<(u32, &str)> {
    let name = std::str::from_utf8(path).ok()?.strip_prefix(MIGRATIONS)?;
    let (number, rest) = name.split_at_checked(4)?;
    let description = rest.strip_prefix('_')?.strip_suffix(".sql")?;
    let named = number.bytes().all(|b| b.is_ascii_digit())
        && !description.is_empty()
        && description
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    named.then_some(())?;
    Some((number.parse().ok()?, description))
}

/// The stamp statements a migration writes, in the catalog's two spellings.
fn stamps(number: u32) -> [String; 2] {
    [
        format!("UPDATE meta SET value='{number}' WHERE key='state_format_version';"),
        format!("UPDATE meta SET value = '{number}' WHERE key = 'state_format_version';"),
    ]
}

/// Whether the created migration `path` (`then`), moved away later (`after`),
/// was only renumbered by the later patch `later`.
pub(super) fn judge(
    path: &[u8],
    then: &Transition<'_>,
    after: &Transition<'_>,
    later: &Parsed<'_>,
) -> Result<Renumbering, &'static str> {
    let Some((from_number, description)) = migration(path) else {
        return Err(super::MOVED_CREATION);
    };
    let regular = |mode: &Option<String>| mode.as_deref() == Some(REGULAR);
    if then.pre.present || !then.post.present || !regular(&then.post.mode) {
        return Err("a renumbered migration was not created as a regular file");
    }
    if after.pre.blob.is_none() {
        // A rename without an index line changed nothing: the old stamp.
        return Err("a renumbered migration kept its old stamp");
    }
    // The later patch names the exact blob the original created.
    if then.post.blob.is_none() || after.pre.blob != then.post.blob || after.post.present {
        return Err("a renumbered migration is not the created blob");
    }
    let mut moves = later.moves.iter().filter(|m| m.from == path);
    let (Some(only), None) = (moves.next(), moves.next()) else {
        return Err("a created migration was copied or moved more than once");
    };
    if !only.rename {
        return Err("a created migration was copied later");
    }
    let Some((to_number, to_description)) = migration(&only.to) else {
        return Err("a created migration moved out of the migration catalog");
    };
    if to_description != description || to_number <= from_number {
        return Err("a created migration moved to another name");
    }
    let copies = later.paths.iter().any(|(other, t)| {
        other != &only.to
            && t.post.present
            && migration(other).is_some_and(|(_, d)| d == description)
    });
    if copies {
        return Err("another migration with the same name appears later");
    }
    let to = later
        .paths
        .get(&only.to)
        .ok_or("a renumbered migration has no destination")?;
    if to.pre.present || !to.post.present || !regular(&to.post.mode) {
        return Err("a renumbered migration's destination is not a new regular file");
    }
    if to.post.blob.is_none() || to.post.blob == then.post.blob {
        return Err("a renumbered migration kept its old stamp");
    }
    stamp_only(&only.body, path, &only.to, (from_number, to_number))?;
    let text = |p: &[u8]| String::from_utf8_lossy(p).into_owned();
    Ok(Renumbering {
        from: text(path),
        to: text(&only.to),
        from_number,
        to_number,
    })
}

/// The rename's hunks change one line: the stamp from `numbers.0` to `numbers.1`.
fn stamp_only(
    body: &[&[u8]],
    from: &[u8],
    to: &[u8],
    (old, new): (u32, u32),
) -> Result<(), &'static str> {
    let malformed = "a renumbered migration's patch is not exact";
    let [minus, plus, hunks @ ..] = body else {
        return Err(malformed);
    };
    if text_path(minus, b"--- ", b"a/").as_deref() != Some(from)
        || text_path(plus, b"+++ ", b"b/").as_deref() != Some(to)
        || TextEdits::parse(hunks, Intermediate::Before).is_none()
    {
        return Err(malformed);
    }
    if hunks.iter().any(|line| line.starts_with(b"\\")) {
        return Err("a renumbered migration's stamp line is unterminated");
    }
    let lines = |prefix: u8| -> Vec<&[u8]> {
        hunks
            .iter()
            .filter_map(|line| line.strip_prefix(&[prefix]))
            .collect()
    };
    let (removed, added) = (lines(b'-'), lines(b'+'));
    let ([removed], [added]) = (removed.as_slice(), added.as_slice()) else {
        return Err("a renumbered migration changed more than its stamp");
    };
    let stamped = stamps(old)
        .iter()
        .zip(stamps(new))
        .any(|(was, now)| *removed == was.as_bytes() && *added == now.as_bytes());
    if stamped {
        Ok(())
    } else {
        Err("a renumbered migration changed more than its stamp")
    }
}

#[cfg(test)]
mod git_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_catalog_migration_names_are_renumbered() {
        fn name(s: &str) -> Option<(u32, &str)> {
            migration(s.as_bytes())
        }
        assert_eq!(
            name("crates/aq-server/migrations/0220_terminal_retention_confirmations.sql"),
            Some((220, "terminal_retention_confirmations"))
        );
        for other in [
            "crates/aq-server/migrations/220_x.sql",
            "crates/aq-server/migrations/0220_X.sql",
            "crates/aq-server/migrations/0220_.sql",
            "crates/aq-server/migrations/0220_x.sql.bak",
            "crates/aq-server/migrations/nested/0220_x.sql",
            "migrations/0220_x.sql",
        ] {
            assert_eq!(name(other), None, "{other}");
        }
    }
}
