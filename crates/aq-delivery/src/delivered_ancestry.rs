//! Whether a retained change that is already in the published main's ancestry
//! is still present there. Ancestry alone is not delivery: a later commit can
//! revert the change while its commit stays an ancestor. This module only reads
//! aq-git's full-index patches (`diff.patch`); it publishes, settles and
//! approves nothing.
//!
//! The original change is the patch `source_base..original_head`; the later
//! history is the patch `original_head..published_head`. Both name every
//! changed file's blobs in full (`index <pre>..<post>`). A file whose later
//! transition is exactly the original one reversed (`post..pre`) is back at its
//! pre-change content on main: the change was (at least partly) reverted.

/// The evidence kind recorded when delivery is proven by observed ancestry.
pub const KIND: &str = "aq.delivered-by-ancestry.v1";

/// One file's blob transition in a full-index patch: (pre, post) hex.
pub type BlobChange = (String, String);

fn blob(hex: &str) -> bool {
    hex.len() == 40 && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The `index <pre>..<post>[ <mode>]` header of each file section. Only header
/// lines are read: hunk and binary data are skipped.
pub fn blob_changes(patch: &[u8]) -> Vec<BlobChange> {
    let mut out = Vec::new();
    let mut header = false;
    for line in patch.split(|b| *b == b'\n') {
        if line.starts_with(b"diff --git ") {
            header = true;
            continue;
        }
        if !header {
            continue;
        }
        if line.starts_with(b"--- ")
            || line.starts_with(b"@@")
            || line.starts_with(b"GIT binary patch")
            || line.starts_with(b"Binary files ")
        {
            header = false;
            continue;
        }
        let Some(rest) = line.strip_prefix(b"index ") else {
            continue;
        };
        let Ok(rest) = std::str::from_utf8(rest) else {
            continue;
        };
        let range = rest.split(' ').next().unwrap_or_default();
        if let Some((pre, post)) = range.split_once("..")
            && blob(pre)
            && blob(post)
        {
            out.push((pre.to_ascii_lowercase(), post.to_ascii_lowercase()));
        }
    }
    out
}

/// True when some file of `original` is back at its pre-change blob on the
/// published main, judged from the `later` patch (original head to main).
pub fn reverted(original: &[u8], later: &[u8]) -> bool {
    let later = blob_changes(later);
    blob_changes(original)
        .into_iter()
        .filter(|(pre, post)| pre != post)
        .any(|(pre, post)| later.iter().any(|(a, b)| *a == post && *b == pre))
}

#[cfg(test)]
mod tests {
    use super::*;
    const ZERO: &str = "0000000000000000000000000000000000000000";
    const A: &str = "1111111111111111111111111111111111111111";
    const B: &str = "2222222222222222222222222222222222222222";
    const C: &str = "3333333333333333333333333333333333333333";

    fn modify(path: &str, pre: &str, post: &str) -> String {
        format!(
            "diff --git a/{path} b/{path}\nindex {pre}..{post} 100644\n--- a/{path}\n+++ b/{path}\n@@ -1 +1 @@\n-index {post}..{pre}\n+x\n"
        )
    }

    #[test]
    fn headers_are_read_and_hunk_lines_are_not() {
        let patch = format!(
            "{}diff --git a/new b/new\nnew file mode 100644\nindex {ZERO}..{C}\nGIT binary patch\nliteral 3\nKcmZ?wG5`\n",
            modify("f", A, B)
        );
        assert_eq!(
            blob_changes(patch.as_bytes()),
            vec![(A.into(), B.into()), (ZERO.into(), C.into())]
        );
        assert!(blob_changes(b"index 1..2\n").is_empty(), "no file header");
    }

    #[test]
    fn a_change_still_present_or_edited_later_is_not_a_revert() {
        let original = modify("f", A, B);
        assert!(!reverted(original.as_bytes(), b""));
        // Main edited the file again, to new content: the change was built on.
        assert!(!reverted(original.as_bytes(), modify("f", B, C).as_bytes()));
        // An unrelated file moving between the same blobs elsewhere is unrelated.
        assert!(!reverted(original.as_bytes(), modify("g", C, A).as_bytes()));
    }

    #[test]
    fn a_restored_pre_image_is_a_revert() {
        let original = format!("{}{}", modify("f", A, B), modify("g", A, C));
        assert!(reverted(original.as_bytes(), modify("g", C, A).as_bytes()));
        // An added file deleted again, and a deleted file restored.
        let added = format!("diff --git a/n b/n\nnew file mode 100644\nindex {ZERO}..{C}\n");
        let deleted = format!("diff --git a/n b/n\ndeleted file mode 100644\nindex {C}..{ZERO}\n");
        assert!(reverted(added.as_bytes(), deleted.as_bytes()));
        assert!(reverted(deleted.as_bytes(), added.as_bytes()));
    }
}
