//! Workspace-confined syntactic checks for non-code Markdown deliverables.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use super::path::{ConfinedPathError, resolve_confined_file};
use crate::model::DocCheck;

/// Runs only the enabled [`DocCheck`] checks on a non-code Markdown deliverable.
///
/// Link checks reject `file://` URLs, absolute paths, `..` traversal, and
/// symlinks escaping `workspace_root`, and ignore fenced and inline code spans.
#[must_use]
pub fn check_non_code_markdown_checks(
    content: &str,
    checks: &BTreeSet<DocCheck>,
    workspace_root: Option<&Path>,
) -> Vec<String> {
    let mut issues = Vec::new();

    for check in checks {
        match check {
            DocCheck::RequiredHeadings { headings } => {
                for heading in headings {
                    let target = heading.as_str().trim();
                    if !contains_unfenced_heading(content, target) {
                        issues.push(format!("missing required heading `{heading}`"));
                    }
                }
            }
            DocCheck::Mermaid => check_mermaid_blocks(content, &mut issues),
            DocCheck::Links => {
                if let Some(root) = workspace_root {
                    match fs::canonicalize(root) {
                        Ok(canonical_root) => {
                            check_markdown_links(content, &canonical_root, &mut issues);
                        }
                        Err(error) => issues.push(format!(
                            "cannot canonicalize workspace root `{}` for link check: {error}",
                            root.display()
                        )),
                    }
                }
            }
        }
    }
    issues
}

static MARKDOWN_LINK_RE: LazyLock<Result<Regex, regex::Error>> =
    LazyLock::new(|| Regex::new(r"\]\(([^)]+)\)"));

fn contains_unfenced_heading(content: &str, target: &str) -> bool {
    let mut active_fence: Option<CodeFence> = None;
    for line in content.lines() {
        let step = step_code_fence(&mut active_fence, line);
        if matches!(step, FenceStep::Body) && active_fence.is_none() && line.trim() == target {
            return true;
        }
    }
    false
}

fn check_mermaid_blocks(content: &str, issues: &mut Vec<String>) {
    let mut active_fence: Option<CodeFence> = None;
    let mut in_mermaid = false;
    for (index, line) in content.lines().enumerate() {
        match step_code_fence(&mut active_fence, line) {
            FenceStep::Opened { info } => {
                in_mermaid = info.split_whitespace().next() == Some("mermaid");
            }
            FenceStep::Closed => in_mermaid = false,
            FenceStep::Body => {
                if in_mermaid && (contains_quoted_angle_bracket(line) || line.contains("<br")) {
                    issues.push(format!(
                        "mermaid line {} contains raw angle bracket or HTML tag",
                        index + 1
                    ));
                }
            }
        }
    }
}

fn check_markdown_links(content: &str, canonical_root: &Path, issues: &mut Vec<String>) {
    let Ok(link_regex) = MARKDOWN_LINK_RE.as_ref() else {
        return;
    };
    let mut active_fence: Option<CodeFence> = None;
    for line in content.lines() {
        let step = step_code_fence(&mut active_fence, line);
        if !matches!(step, FenceStep::Body) || active_fence.is_some() {
            continue;
        }
        let stripped = strip_inline_code_spans(line);
        for capture in link_regex.captures_iter(&stripped) {
            let Some(raw_target) = capture.get(1).map(|matched| matched.as_str().trim()) else {
                continue;
            };
            let target = strip_link_title(raw_target);
            if target.starts_with("http://")
                || target.starts_with("https://")
                || target.starts_with("mailto:")
                || target.starts_with('#')
            {
                continue;
            }
            if target.starts_with("file://") || Path::new(target).is_absolute() {
                issues.push(format!(
                    "Markdown link target `{target}` must be workspace-relative"
                ));
                continue;
            }
            let without_fragment = target.split('#').next().unwrap_or("");
            let without_query = without_fragment.split('?').next().unwrap_or("");
            if without_query.is_empty() {
                continue;
            }
            match resolve_confined_file(canonical_root, without_query) {
                Ok(_) | Err(ConfinedPathError::Symlink) => {}
                Err(ConfinedPathError::MissingOrEscaping | ConfinedPathError::Unreadable) => {
                    if !is_confined_directory(canonical_root, without_query) {
                        issues.push(format!(
                            "broken or escaping Markdown link target `{target}`"
                        ));
                    }
                }
            }
        }
    }
}

fn is_confined_directory(canonical_root: &Path, relative: &str) -> bool {
    let Ok(parsed) = crate::model::WorkspaceRelPath::try_new(relative) else {
        return false;
    };
    fs::canonicalize(canonical_root.join(parsed.as_str()))
        .is_ok_and(|target| target.starts_with(canonical_root) && target.is_dir())
}

fn strip_link_title(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(after_open) = trimmed.strip_prefix('<')
        && let Some((dest, _)) = after_open.split_once('>')
    {
        return dest.trim();
    }
    let split_index = [trimmed.find(" \""), trimmed.find(" '")]
        .into_iter()
        .flatten()
        .min();
    split_index.map_or(trimmed, |index| trimmed[..index].trim())
}

#[derive(Debug, Clone, Copy)]
struct CodeFence {
    marker: char,
    len: usize,
    indent: usize,
}

enum FenceStep<'a> {
    Opened { info: &'a str },
    Closed,
    Body,
}

const MIN_FENCE_LEN: usize = 3;
const MAX_CLOSING_FENCE_INDENT_OFFSET: usize = 3;
const MARKDOWN_TAB_STOP: usize = 4;

fn step_code_fence<'a>(active: &mut Option<CodeFence>, line: &'a str) -> FenceStep<'a> {
    let indented = split_leading_indent(line);
    let indent = indented.columns;
    let trimmed = indented.rest;
    if let Some(fence) = *active {
        let run = trimmed
            .chars()
            .take_while(|&character| character == fence.marker)
            .count();
        if indent <= fence.indent.saturating_add(MAX_CLOSING_FENCE_INDENT_OFFSET)
            && run >= fence.len
            && trimmed[run..].trim().is_empty()
        {
            *active = None;
            return FenceStep::Closed;
        }
        return FenceStep::Body;
    }
    let Some(marker) = trimmed
        .chars()
        .next()
        .filter(|&character| character == '`' || character == '~')
    else {
        return FenceStep::Body;
    };
    let run = trimmed
        .chars()
        .take_while(|&character| character == marker)
        .count();
    let rest = &trimmed[run..];
    if run >= MIN_FENCE_LEN && (marker == '~' || !rest.contains('`')) {
        *active = Some(CodeFence {
            marker,
            len: run,
            indent,
        });
        FenceStep::Opened { info: rest.trim() }
    } else {
        FenceStep::Body
    }
}

struct IndentedLine<'a> {
    columns: usize,
    rest: &'a str,
}

fn split_leading_indent(line: &str) -> IndentedLine<'_> {
    let mut columns = 0usize;
    let mut offset = 0usize;
    for byte in line.bytes() {
        match byte {
            b' ' => {
                columns += 1;
                offset += 1;
            }
            b'\t' => {
                columns += MARKDOWN_TAB_STOP - (columns % MARKDOWN_TAB_STOP);
                offset += 1;
            }
            _ => break,
        }
    }
    IndentedLine {
        columns,
        rest: &line[offset..],
    }
}

fn strip_inline_code_spans(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'\\'
            && index + 1 < bytes.len()
            && matches!(bytes[index + 1], b'\\' | b'`')
        {
            out.push_str(&line[index..index + 2]);
            index += 2;
            continue;
        }
        if bytes[index] != b'`' {
            let Some(character) = line[index..].chars().next() else {
                break;
            };
            out.push(character);
            index += character.len_utf8();
            continue;
        }
        let open_end = count_byte_run(bytes, index, b'`');
        let run_len = open_end - index;
        if let Some(close_end) = find_matching_backtick_run(bytes, open_end, run_len) {
            out.push(' ');
            index = close_end;
        } else {
            out.push_str(&line[index..open_end]);
            index = open_end;
        }
    }
    out
}

const fn find_matching_backtick_run(bytes: &[u8], start: usize, run_len: usize) -> Option<usize> {
    let mut cursor = start;
    while cursor < bytes.len() {
        if bytes[cursor] == b'`' {
            let end = count_byte_run(bytes, cursor, b'`');
            if end - cursor == run_len {
                return Some(end);
            }
            cursor = end;
        } else {
            cursor += 1;
        }
    }
    None
}

const fn count_byte_run(bytes: &[u8], start: usize, target: u8) -> usize {
    let mut end = start;
    while end < bytes.len() && bytes[end] == target {
        end += 1;
    }
    end
}

fn contains_quoted_angle_bracket(line: &str) -> bool {
    let mut inside_quotes = false;
    for character in line.chars() {
        if character == '"' {
            inside_quotes = !inside_quotes;
        } else if inside_quotes && matches!(character, '<' | '>') {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use tempfile::TempDir;

    use super::*;
    use crate::model::{NonEmptyText, NonEmptyVec};

    #[test]
    fn rejects_external_and_traversal_links_while_ignoring_code_spans_and_queries() {
        let temp = TempDir::new().unwrap();
        fs::write(temp.path().join("ok.md"), "# ok\n").unwrap();
        let doc = concat!(
            "[good](ok.md?raw=1#sec \"Title\")\n",
            "`[ignored](missing.md)`\n",
            "```md\n",
            "[fenced](missing.md)\n",
            "```\n",
            "[abs](/etc/passwd)\n",
            "[uri](file:///etc/passwd)\n",
            "[escape](../secret.txt)\n",
        );
        let checks = BTreeSet::from([DocCheck::Links]);
        let issues = check_non_code_markdown_checks(doc, &checks, Some(temp.path()));
        assert_eq!(issues.len(), 3);
        assert!(
            issues
                .iter()
                .all(|issue| !issue.contains("ok.md") && !issue.contains("missing.md"))
        );
    }

    #[test]
    fn flags_missing_heading_and_mermaid_angle_bracket_selectively() {
        let doc = concat!(
            "# Title\n",
            "```mermaid\n",
            "flowchart TD\n",
            "    a[\"bad<tag>\"]\n",
            "```\n",
        );
        let checks = BTreeSet::from([
            DocCheck::Mermaid,
            DocCheck::RequiredHeadings {
                headings: NonEmptyVec::singleton(NonEmptyText::try_new("## Missing").unwrap()),
            },
        ]);
        let issues = check_non_code_markdown_checks(doc, &checks, None);
        let only_links =
            check_non_code_markdown_checks(doc, &BTreeSet::from([DocCheck::Links]), None);
        assert!(
            issues
                .iter()
                .any(|issue| issue.contains("missing required heading"))
        );
        assert!(
            issues
                .iter()
                .any(|issue| issue.contains("raw angle bracket"))
        );
        assert_eq!(only_links, Vec::<String>::new());
    }

    #[test]
    fn handles_four_backtick_fences_and_inner_info_lines_without_flipping() {
        let temp = TempDir::new().unwrap();
        let doc = concat!(
            "````mermaid\n",
            "flowchart TD\n",
            "    a[\"bad<tag>\"]\n",
            "```\n",
            "````\n",
            "```md\n",
            "```js\n",
            "```\n",
            "[escape](/etc/passwd)\n",
        );
        let checks = BTreeSet::from([DocCheck::Mermaid, DocCheck::Links]);
        let issues = check_non_code_markdown_checks(doc, &checks, Some(temp.path()));
        assert_eq!(issues.len(), 2);
        assert!(issues.iter().any(|issue| issue.contains("mermaid line 3")));
        assert!(issues.iter().any(|issue| issue.contains("/etc/passwd")));
    }

    #[test]
    fn inline_code_spans_respect_run_lengths_and_missing_root_fails_closed() {
        let temp = TempDir::new().unwrap();
        let doc = concat!(
            "unmatched ` backtick and [one](/etc/a)\n",
            "escaped \\` backtick and [two](/etc/b)\n",
            "``inner ` [ignored](missing.md)`` and [three](/etc/c)\n",
        );
        let checks = BTreeSet::from([DocCheck::Links]);
        let issues = check_non_code_markdown_checks(doc, &checks, Some(temp.path()));
        let missing_root =
            check_non_code_markdown_checks("[ok](a.md)", &checks, Some(&temp.path().join("nope")));
        assert_eq!(issues.len(), 3);
        assert!(
            missing_root
                .iter()
                .any(|issue| issue.contains("canonicalize"))
        );
    }

    #[test]
    fn required_headings_ignore_fences_and_angle_bracket_links_keep_destination() {
        let temp = TempDir::new().unwrap();
        fs::write(temp.path().join("guide.md"), "# Guide\n").unwrap();
        let doc = concat!(
            "```md\n",
            "## Required\n",
            "    ```\n",
            "```\n",
            "[g](<guide.md> \"Guide\")\n",
            "[s](guide.md 'say \"hi\"')\n",
        );
        let checks = BTreeSet::from([
            DocCheck::Links,
            DocCheck::RequiredHeadings {
                headings: NonEmptyVec::singleton(NonEmptyText::try_new("## Required").unwrap()),
            },
        ]);
        let issues = check_non_code_markdown_checks(doc, &checks, Some(temp.path()));
        assert_eq!(
            issues,
            vec![String::from("missing required heading `## Required`")]
        );
    }
}
