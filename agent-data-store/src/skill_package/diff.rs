//! Bounded line diff between two package versions. It is the single diff used
//! by online editing previews and by model-authored proposals.

use super::SkillPackage;
use desk_agent_protocol::ai_agent::skill::{
    SkillDiffHunk, SkillDiffLine, SkillDiffOp, SkillFileChange, SkillFileDiff,
};
use desk_utils::line_diff::{Edit, edit_script};

const CONTEXT: usize = 2;

fn lines(text: &str) -> Vec<&str> {
    text.split_inclusive('\n')
        .map(|line| line.trim_end_matches('\n').trim_end_matches('\r'))
        .collect()
}

struct Budget {
    remaining: usize,
}

impl Budget {
    fn take(&mut self, text: &str) -> bool {
        match self.remaining.checked_sub(text.len() + 8) {
            Some(rest) => {
                self.remaining = rest;
                true
            }
            None => false,
        }
    }
}

fn file_diff(
    path: &str,
    old: Option<&str>,
    new: Option<&str>,
    budget: &mut Budget,
) -> Option<SkillFileDiff> {
    let change = match (old, new) {
        (Some(a), Some(b)) if a == b => return None,
        (None, None) => return None,
        (None, Some(_)) => SkillFileChange::Added,
        (Some(_), None) => SkillFileChange::Removed,
        (Some(_), Some(_)) => SkillFileChange::Modified,
    };
    let (old_lines, new_lines) = (lines(old.unwrap_or("")), lines(new.unwrap_or("")));
    let edits = edit_script(&old_lines, &new_lines);
    let changed: Vec<usize> = edits
        .iter()
        .enumerate()
        .filter(|(_, edit)| !matches!(edit, Edit::Same(..)))
        .map(|(index, _)| index)
        .collect();
    let mut groups: Vec<(usize, usize)> = Vec::new();
    for index in changed {
        let start = index.saturating_sub(CONTEXT);
        let end = (index + CONTEXT + 1).min(edits.len());
        match groups.last_mut() {
            Some(last) if start <= last.1 => last.1 = end,
            _ => groups.push((start, end)),
        }
    }
    let mut result = SkillFileDiff {
        path: path.into(),
        change,
        hunks: Vec::new(),
        truncated: false,
    };
    // Position of each edit in the old and new texts, 0-based.
    let mut positions = Vec::with_capacity(edits.len());
    let (mut o, mut n) = (0usize, 0usize);
    for edit in &edits {
        positions.push((o, n));
        match edit {
            Edit::Same(..) => {
                o += 1;
                n += 1;
            }
            Edit::Remove(_) => o += 1,
            Edit::Add(_) => n += 1,
        }
    }
    'groups: for (start, end) in groups {
        let (old_pos, new_pos) = positions[start];
        let mut hunk = SkillDiffHunk {
            old_start: if old.is_some() { old_pos as u32 + 1 } else { 0 },
            new_start: if new.is_some() { new_pos as u32 + 1 } else { 0 },
            lines: Vec::new(),
        };
        for edit in &edits[start..end] {
            let (op, text) = match *edit {
                Edit::Same(i) => (SkillDiffOp::Context, old_lines[i]),
                Edit::Remove(i) => (SkillDiffOp::Remove, old_lines[i]),
                Edit::Add(j) => (SkillDiffOp::Add, new_lines[j]),
            };
            if !budget.take(text) {
                result.truncated = true;
                if !hunk.lines.is_empty() {
                    result.hunks.push(hunk);
                }
                break 'groups;
            }
            hunk.lines.push(SkillDiffLine {
                op,
                text: text.into(),
            });
        }
        result.hunks.push(hunk);
    }
    Some(result)
}

/// Changes from `old` to `new`, `SKILL.md` first, within `max_bytes` of line text.
pub fn diff_packages(
    old: Option<&SkillPackage>,
    new: &SkillPackage,
    max_bytes: usize,
) -> Vec<SkillFileDiff> {
    let mut budget = Budget {
        remaining: max_bytes,
    };
    let mut out = Vec::new();
    let old_md = old.map(SkillPackage::render_skill_md);
    out.extend(file_diff(
        super::SKILL_FILE,
        old_md.as_deref(),
        Some(&new.render_skill_md()),
        &mut budget,
    ));
    let mut paths: Vec<&str> = new.resources.iter().map(|r| r.path.as_str()).collect();
    if let Some(old) = old {
        paths.extend(old.resources.iter().map(|r| r.path.as_str()));
    }
    paths.sort_unstable();
    paths.dedup();
    fn text<'a>(package: Option<&'a SkillPackage>, path: &str) -> Option<&'a str> {
        package.and_then(|p| {
            p.resources
                .iter()
                .find(|r| r.path == path)
                .map(|r| r.text.as_str())
        })
    }
    for path in paths {
        out.extend(file_diff(
            path,
            text(old, path),
            text(Some(new), path),
            &mut budget,
        ));
    }
    let mut asset_paths: Vec<&str> = new.assets.iter().map(|a| a.path.as_str()).collect();
    if let Some(old) = old {
        asset_paths.extend(old.assets.iter().map(|a| a.path.as_str()));
    }
    asset_paths.sort_unstable();
    asset_paths.dedup();
    fn asset_sha<'a>(package: Option<&'a SkillPackage>, path: &str) -> Option<&'a str> {
        package.and_then(|p| {
            p.assets
                .iter()
                .find(|a| a.path == path)
                .map(|a| a.sha256.as_str())
        })
    }
    for path in asset_paths {
        let change = match (asset_sha(old, path), asset_sha(Some(new), path)) {
            (Some(a), Some(b)) if a == b => continue,
            (None, None) => continue,
            (None, Some(_)) => SkillFileChange::Added,
            (Some(_), None) => SkillFileChange::Removed,
            (Some(_), Some(_)) => SkillFileChange::Modified,
        };
        out.push(SkillFileDiff {
            path: path.into(),
            change,
            hunks: Vec::new(),
            truncated: false,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(diff: &SkillFileDiff) -> Vec<String> {
        diff.hunks
            .iter()
            .flat_map(|h| {
                h.lines.iter().map(|l| {
                    let sign = match l.op {
                        SkillDiffOp::Context => ' ',
                        SkillDiffOp::Add => '+',
                        SkillDiffOp::Remove => '-',
                    };
                    format!("{sign}{}", l.text)
                })
            })
            .collect()
    }

    #[test]
    fn modified_lines_are_shown_with_context_and_line_numbers() {
        let old = "a\nb\nc\nd\ne\nf\ng\n";
        let new = "a\nb\nc\nD\ne\nf\ng\n";
        let mut budget = Budget { remaining: 10_000 };
        let diff = file_diff("x", Some(old), Some(new), &mut budget).unwrap();
        assert_eq!(diff.change, SkillFileChange::Modified);
        assert_eq!(diff.hunks.len(), 1);
        assert_eq!(diff.hunks[0].old_start, 2);
        assert_eq!(diff.hunks[0].new_start, 2);
        assert_eq!(render(&diff), [" b", " c", "-d", "+D", " e", " f"]);
    }

    #[test]
    fn distant_changes_form_separate_hunks_and_unchanged_files_are_omitted() {
        let old: String = (0..20).map(|i| format!("l{i}\n")).collect();
        let new = old.replace("l1\n", "x\n").replace("l18\n", "y\n");
        let mut budget = Budget { remaining: 10_000 };
        let diff = file_diff("x", Some(&old), Some(&new), &mut budget).unwrap();
        assert_eq!(diff.hunks.len(), 2);
        assert!(file_diff("x", Some(&old), Some(&old), &mut budget).is_none());
    }

    #[test]
    fn added_and_removed_files_use_zero_for_the_missing_side() {
        let mut budget = Budget { remaining: 10_000 };
        let added = file_diff("x", None, Some("a\nb"), &mut budget).unwrap();
        assert_eq!(added.change, SkillFileChange::Added);
        assert_eq!((added.hunks[0].old_start, added.hunks[0].new_start), (0, 1));
        assert_eq!(render(&added), ["+a", "+b"]);
        let removed = file_diff("x", Some("a"), None, &mut budget).unwrap();
        assert_eq!(
            (removed.hunks[0].old_start, removed.hunks[0].new_start),
            (1, 0)
        );
    }

    #[test]
    fn output_is_cut_at_the_byte_budget() {
        let new: String = (0..200).map(|i| format!("line {i}\n")).collect();
        let mut budget = Budget { remaining: 300 };
        let diff = file_diff("x", None, Some(&new), &mut budget).unwrap();
        assert!(diff.truncated);
        assert!(diff.hunks[0].lines.len() < 200);
    }

    #[test]
    fn large_rewrites_fall_back_to_replacement() {
        let old: String = (0..1500).map(|i| format!("a{i}\n")).collect();
        let new: String = (0..1500).map(|i| format!("b{i}\n")).collect();
        let edits = edit_script(&lines(&old), &lines(&new));
        assert_eq!(edits.len(), 3000);
    }
}
