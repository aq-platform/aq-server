//! Both patches name the intermediate blob. The original edit's output and
//! the later edit's input therefore use the same line coordinates.
use std::ops::Range;

#[derive(Clone, Copy)]
pub(super) enum Intermediate {
    Before,
    After,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub(super) struct TextEdits<'a> {
    before: Vec<Range<u64>>,
    after: Vec<Range<u64>>,
    intermediate: Vec<(u64, &'a [u8])>,
    changed_on_other_side: Vec<(u64, &'a [u8])>,
    unterminated: bool,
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

impl<'a> TextEdits<'a> {
    pub(super) fn parse(hunks: &[&'a [u8]], side: Intermediate) -> Option<Self> {
        let mut lines = hunks.iter().copied().peekable();
        let (mut old_end, mut new_end) = (0, 0);
        let (mut old_eof, mut new_eof) = (false, false);
        let mut edits = Self::default();
        while let Some(header) = lines.next() {
            let mut fields = header.strip_prefix(b"@@ ")?.split(|&c| c == b' ');
            let old = extent(fields.next()?, b'-')?;
            let new = extent(fields.next()?, b'+')?;
            if old_eof
                || new_eof
                || fields.next()? != b"@@"
                || old.start.checked_sub(old_end)? != new.start.checked_sub(new_end)?
            {
                return None;
            }
            let (mut a, mut b) = (old.start, new.start);
            let mut run = None;
            let previous = edits.before.len();
            let mut prefix = None;
            while let Some(&line) = lines.peek() {
                if line.starts_with(b"@@ ") {
                    break;
                }
                lines.next();
                if line == b"\\ No newline at end of file" {
                    match prefix.take()? {
                        b' ' => (old_eof, new_eof) = (true, true),
                        b'-' => old_eof = true,
                        b'+' => new_eof = true,
                        _ => return None,
                    }
                    continue;
                }
                let (&kind, content) = line.split_first()?;
                prefix = Some(kind);
                match (side, kind) {
                    (Intermediate::Before, b' ' | b'-') => edits.intermediate.push((a, content)),
                    (Intermediate::After, b' ' | b'+') => edits.intermediate.push((b, content)),
                    (Intermediate::Before, b'+') => edits.changed_on_other_side.push((b, content)),
                    (Intermediate::After, b'-') => edits.changed_on_other_side.push((a, content)),
                    _ => {}
                }
                match kind {
                    b' ' if old_eof || new_eof => return None,
                    b'-' if old_eof => return None,
                    b'+' if new_eof => return None,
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
            }
            edits.close(&mut run, a, b);
            if a != old.end || b != new.end || edits.before.len() == previous {
                return None;
            }
            (old_end, new_end) = (a, b);
        }
        edits.unterminated = old_eof || new_eof;
        (!edits.before.is_empty()).then_some(edits)
    }
    fn close(&mut self, run: &mut Option<(u64, u64)>, a: u64, b: u64) {
        if let Some((start_a, start_b)) = run.take() {
            self.before.push(start_a..a);
            self.after.push(start_b..b);
        }
    }
    pub(super) fn disjoint_from(&self, later: &Self) -> bool {
        // Keep the comparison to complete lines.
        if self.unterminated || later.unterminated {
            return false;
        }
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

    pub(super) fn intermediate_agrees(&self, later: &Self) -> bool {
        // The index headers name the same blob. Every line shown on both
        // intermediate sides must also agree at its stated coordinate.
        let mut next = later.intermediate.iter().peekable();
        for (line, content) in &self.intermediate {
            while next.peek().is_some_and(|(other, _)| other < line) {
                next.next();
            }
            if next
                .peek()
                .is_some_and(|(other, text)| other == line && text != content)
            {
                return false;
            }
        }
        true
    }

    /// Later edits exactly invert every original text edit, possibly alongside
    /// other changes in the same file.
    pub(super) fn undone_by(&self, later: &Self) -> bool {
        if self.unterminated || later.unterminated {
            return false;
        }
        self.before.iter().zip(&self.after).all(|(before, shared)| {
            let i = later
                .before
                .partition_point(|other| other.start < shared.start);
            later.before.get(i) == Some(shared)
                && self
                    .changed_lines(before)
                    .eq(later.changed_lines(&later.after[i]))
        })
    }

    fn changed_lines(&self, block: &Range<u64>) -> impl Iterator<Item = &'a [u8]> {
        let start = self
            .changed_on_other_side
            .partition_point(|(line, _)| *line < block.start);
        self.changed_on_other_side[start..]
            .iter()
            .take_while(|(line, _)| *line < block.end)
            .map(|(_, text)| *text)
    }
}
