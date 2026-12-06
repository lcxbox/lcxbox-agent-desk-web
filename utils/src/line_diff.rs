//! Line diffs: the LCS edit script shared with Skill previews, and a bounded
//! text diff that is either complete or reported as too large.
//!
//! `bounded_text_diff` never previews part of a change: it trims the common
//! prefix and suffix by bytes, refuses a changed region above
//! `MAX_DIFF_MIDDLE_BYTES` or `MAX_DIFF_MIDDLE_LINES` before splitting it into
//! lines, and measures the JSON encoding of the borrowed hunks with a writer
//! that stops at the caller's byte limit, so a long line is neither copied
//! nor escaped into a buffer.
use serde::Serialize;
use std::io::{self, Write};

/// Larger changed regions are shown as a whole replacement instead of an LCS.
pub const MAX_LCS_CELLS: usize = 1_000_000;
/// Bytes of either side of the changed region a bounded diff compares.
pub const MAX_DIFF_MIDDLE_BYTES: usize = 64 * 1024;
/// Lines of either side of the changed region a bounded diff compares.
pub const MAX_DIFF_MIDDLE_LINES: usize = 2048;
/// Unchanged lines shown before and after each change.
pub const DIFF_CONTEXT: usize = 2;

#[cfg(test)]
thread_local! {
    /// Lines split from the inputs by `bounded_text_diff` on this thread.
    static SPLIT_LINES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Largest number of bytes one budget writer accepted on this thread.
    static ACCEPTED_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// One step of an edit script; indexes refer to the old (`Same`, `Remove`)
/// or new (`Add`) sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edit {
    Same(usize),
    Remove(usize),
    Add(usize),
}

/// Shortest edit script from `old` to `new` after trimming equal ends; a
/// middle larger than `MAX_LCS_CELLS` becomes one removal and one addition.
pub fn edit_script<T: PartialEq>(old: &[T], new: &[T]) -> Vec<Edit> {
    let prefix = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let suffix = old[prefix..]
        .iter()
        .rev()
        .zip(new[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let (a, b) = (
        &old[prefix..old.len() - suffix],
        &new[prefix..new.len() - suffix],
    );
    let mut edits: Vec<Edit> = (0..prefix).map(Edit::Same).collect();
    if a.len().saturating_mul(b.len()) <= MAX_LCS_CELLS && a.len() < u16::MAX as usize {
        // table[i][j] = LCS length of a[i..] and b[j..].
        let width = b.len() + 1;
        let mut table = vec![0u16; (a.len() + 1) * width];
        for i in (0..a.len()).rev() {
            for j in (0..b.len()).rev() {
                table[i * width + j] = if a[i] == b[j] {
                    table[(i + 1) * width + j + 1] + 1
                } else {
                    table[(i + 1) * width + j].max(table[i * width + j + 1])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < a.len() || j < b.len() {
            if i < a.len() && j < b.len() && a[i] == b[j] {
                edits.push(Edit::Same(prefix + i));
                i += 1;
                j += 1;
            } else if i < a.len()
                && (j == b.len() || table[(i + 1) * width + j] >= table[i * width + j + 1])
            {
                edits.push(Edit::Remove(prefix + i));
                i += 1;
            } else {
                edits.push(Edit::Add(prefix + j));
                j += 1;
            }
        }
    } else {
        edits.extend((0..a.len()).map(|i| Edit::Remove(prefix + i)));
        edits.extend((0..b.len()).map(|j| Edit::Add(prefix + j)));
    }
    edits.extend((0..suffix).map(|k| Edit::Same(old.len() - suffix + k)));
    edits
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffOp {
    Context,
    Add,
    Remove,
}

/// The terminator a line had in its text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LineEnding {
    Lf,
    Crlf,
    None,
}

/// A line borrowed from the compared text, without its terminator.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct DiffLine<'a> {
    pub op: DiffOp,
    pub text: &'a str,
    pub ending: LineEnding,
}

/// Line numbers are 1-based; a side that does not exist starts at 0.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DiffHunk<'a> {
    pub old_start: u32,
    pub new_start: u32,
    pub lines: Vec<DiffLine<'a>>,
}

/// The diff exceeds a comparison or output bound; no part of it is returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TooLarge;

/// Counts encoded bytes and fails once they exceed the remaining budget.
struct Budget {
    remaining: usize,
    #[cfg(test)]
    accepted: usize,
}
impl Write for Budget {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.remaining = self
            .remaining
            .checked_sub(buf.len())
            .ok_or_else(|| io::Error::other("diff output budget exceeded"))?;
        #[cfg(test)]
        {
            self.accepted += buf.len();
            ACCEPTED_BYTES.with(|max| max.set(max.get().max(self.accepted)));
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn line_count(text: &str) -> usize {
    text.bytes().filter(|&byte| byte == b'\n').count()
        + usize::from(!text.is_empty() && !text.ends_with('\n'))
}

fn split(line: &str) -> (&str, LineEnding) {
    if let Some(text) = line.strip_suffix("\r\n") {
        (text, LineEnding::Crlf)
    } else if let Some(text) = line.strip_suffix('\n') {
        (text, LineEnding::Lf)
    } else {
        (line, LineEnding::None)
    }
}

fn lines(text: &str) -> impl DoubleEndedIterator<Item = &str> {
    text.split_inclusive('\n').inspect(|_| {
        #[cfg(test)]
        SPLIT_LINES.with(|count| count.set(count.get() + 1));
    })
}

/// Complete line diff from `old` to `new` (an absent side is a missing
/// file), or `TooLarge`. Lines are compared with their terminators, so a
/// change of line endings alone is a change. `encoded_overhead` is the JSON
/// size of the enclosing value with an empty hunk list; the hunks and their
/// separators must fit in `max_bytes` together with it.
pub fn bounded_text_diff<'a>(
    old: Option<&'a str>,
    new: Option<&'a str>,
    encoded_overhead: usize,
    max_bytes: usize,
) -> Result<Vec<DiffHunk<'a>>, TooLarge> {
    let (o, n) = (old.unwrap_or(""), new.unwrap_or(""));
    // Common prefix and suffix, aligned to whole lines of both texts.
    let common = o.bytes().zip(n.bytes()).take_while(|(a, b)| a == b).count();
    let prefix = o.as_bytes()[..common]
        .iter()
        .rposition(|&byte| byte == b'\n')
        .map_or(0, |index| index + 1);
    let (o_rest, n_rest) = (&o[prefix..], &n[prefix..]);
    let common = o_rest
        .bytes()
        .rev()
        .zip(n_rest.bytes().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let line_start = |text: &str, at: usize| at == 0 || text.as_bytes()[at - 1] == b'\n';
    let suffix =
        if line_start(o_rest, o_rest.len() - common) && line_start(n_rest, n_rest.len() - common) {
            common
        } else {
            let tail = &o_rest.as_bytes()[o_rest.len() - common..];
            tail.iter()
                .position(|&byte| byte == b'\n')
                .map_or(0, |index| common - index - 1)
        };
    let (o_mid, n_mid) = (
        &o_rest[..o_rest.len() - suffix],
        &n_rest[..n_rest.len() - suffix],
    );
    if o_mid.is_empty() && n_mid.is_empty() {
        return Ok(Vec::new());
    }
    if o_mid.len() > MAX_DIFF_MIDDLE_BYTES
        || n_mid.len() > MAX_DIFF_MIDDLE_BYTES
        || line_count(o_mid) > MAX_DIFF_MIDDLE_LINES
        || line_count(n_mid) > MAX_DIFF_MIDDLE_LINES
    {
        return Err(TooLarge);
    }
    let (old_lines, new_lines): (Vec<&str>, Vec<&str>) =
        (lines(o_mid).collect(), lines(n_mid).collect());
    let mut before: Vec<&str> = lines(&o[..prefix]).rev().take(DIFF_CONTEXT).collect();
    before.reverse();
    let after = lines(&o_rest[o_rest.len() - suffix..]).take(DIFF_CONTEXT);
    let mut items: Vec<(DiffOp, &str)> = before.iter().map(|l| (DiffOp::Context, *l)).collect();
    items.extend(
        edit_script(&old_lines, &new_lines)
            .into_iter()
            .map(|edit| match edit {
                Edit::Same(i) => (DiffOp::Context, old_lines[i]),
                Edit::Remove(i) => (DiffOp::Remove, old_lines[i]),
                Edit::Add(j) => (DiffOp::Add, new_lines[j]),
            }),
    );
    items.extend(after.map(|line| (DiffOp::Context, line)));
    // 0-based old and new line of each item.
    let first = o[..prefix].bytes().filter(|&byte| byte == b'\n').count() - before.len();
    let mut positions = Vec::with_capacity(items.len());
    let (mut o_pos, mut n_pos) = (first, first);
    for (op, _) in &items {
        positions.push((o_pos, n_pos));
        match op {
            DiffOp::Context => {
                o_pos += 1;
                n_pos += 1;
            }
            DiffOp::Remove => o_pos += 1,
            DiffOp::Add => n_pos += 1,
        }
    }
    let mut groups: Vec<(usize, usize)> = Vec::new();
    for index in (0..items.len()).filter(|&index| items[index].0 != DiffOp::Context) {
        let start = index.saturating_sub(DIFF_CONTEXT);
        let end = (index + DIFF_CONTEXT + 1).min(items.len());
        match groups.last_mut() {
            Some(last) if start <= last.1 => last.1 = end,
            _ => groups.push((start, end)),
        }
    }
    let start = |present: bool, pos: usize| {
        if present {
            u32::try_from(pos + 1).unwrap_or(u32::MAX)
        } else {
            0
        }
    };
    let hunks: Vec<DiffHunk<'a>> = groups
        .into_iter()
        .map(|(from, to)| DiffHunk {
            old_start: start(old.is_some(), positions[from].0),
            new_start: start(new.is_some(), positions[from].1),
            lines: items[from..to]
                .iter()
                .map(|&(op, line)| {
                    let (text, ending) = split(line);
                    DiffLine { op, text, ending }
                })
                .collect(),
        })
        .collect();
    let mut budget = Budget {
        remaining: max_bytes.checked_sub(encoded_overhead).ok_or(TooLarge)?,
        #[cfg(test)]
        accepted: 0,
    };
    for (index, hunk) in hunks.iter().enumerate() {
        if index > 0 {
            budget.write_all(b",").map_err(|_| TooLarge)?;
        }
        serde_json::to_writer(&mut budget, hunk).map_err(|_| TooLarge)?;
    }
    Ok(hunks)
}

#[cfg(test)]
#[path = "line_diff_tests.rs"]
mod tests;
