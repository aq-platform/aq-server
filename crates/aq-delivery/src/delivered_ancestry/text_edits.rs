//! Both patches name the intermediate blob. The original edit's output and
//! the later edit's input therefore use the same line coordinates.
use std::ops::Range;

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub(super) struct TextEdits {
    before: Vec<Range<u64>>,
    after: Vec<Range<u64>>,
}

fn extent(bytes: &[u8], prefix: u8) -> Option<Range<u64>> {
    let text = std::str::from_utf8(bytes.strip_prefix(&[prefix])?).ok()?;
    let (start, count) = text.split_once(',').unwrap_or((text, "1"));
    if ![start, count]
        .iter()
        .all(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit()))
    {
        return None;
    }
    let count = count.parse::<u32>().ok()? as u64;
    let start = (start.parse::<u32>().ok()? as u64).checked_sub(u64::from(count != 0))?;
    Some(start..start + count)
}

impl TextEdits {
    pub(super) fn parse(path: &[u8], body: &[&[u8]]) -> Option<Self> {
        let [old, new, hunks @ ..] = body else {
            return None;
        };
        if old.strip_prefix(b"--- a/")? != path || new.strip_prefix(b"+++ b/")? != path {
            return None;
        }
        let mut lines = hunks.iter().copied().peekable();
        let (mut old_end, mut new_end) = (0, 0);
        let mut edits = Self::default();
        while let Some(header) = lines.next() {
            let mut fields = header.strip_prefix(b"@@ ")?.split(|&c| c == b' ');
            let old = extent(fields.next()?, b'-')?;
            let new = extent(fields.next()?, b'+')?;
            if fields.next()? != b"@@"
                || old.start.checked_sub(old_end)? != new.start.checked_sub(new_end)?
            {
                return None;
            }
            let (mut a, mut b) = (old.start, new.start);
            let mut run = None;
            let previous = edits.before.len();
            while let Some(&line) = lines.peek() {
                if line.starts_with(b"@@ ") {
                    break;
                }
                match line.first()? {
                    b' ' => {
                        edits.close(&mut run, a, b);
                        a += 1;
                        b += 1;
                    }
                    b'-' => {
                        run.get_or_insert((a, b));
                        a += 1;
                    }
                    b'+' => {
                        run.get_or_insert((a, b));
                        b += 1;
                    }
                    _ => return None,
                }
                lines.next();
            }
            edits.close(&mut run, a, b);
            if a != old.end || b != new.end || edits.before.len() == previous {
                return None;
            }
            (old_end, new_end) = (a, b);
        }
        (!edits.before.is_empty()).then_some(edits)
    }
    fn close(&mut self, run: &mut Option<(u64, u64)>, a: u64, b: u64) {
        if let Some((start_a, start_b)) = run.take() {
            self.before.push(start_a..a);
            self.after.push(start_b..b);
        }
    }
    pub(super) fn disjoint_from(&self, later: &Self) -> bool {
        let mut first = 0;
        for (old, block) in self.before.iter().zip(&self.after) {
            while later
                .before
                .get(first)
                .is_some_and(|other| other.end < block.start)
            {
                first += 1;
            }
            for other in later.before[first..]
                .iter()
                .take_while(|other| other.start <= block.end)
            {
                // A second pure insertion beside the original pure insertion
                // preserves every original line. An insertion into its middle,
                // or an insertion that might restore deleted text, stays held.
                let beside_addition = old.is_empty()
                    && other.is_empty()
                    && (other.start == block.start || other.start == block.end);
                if !beside_addition {
                    return false;
                }
            }
        }
        true
    }
}
