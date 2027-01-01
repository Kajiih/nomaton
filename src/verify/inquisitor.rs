//! Layer 3 deterministic Inquisitor: pure worktree grounding, symlink confinement, and 2D sorting.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::path::{ConfinedPathError, resolve_confined_file};
use crate::model::{
    AtomicFinding, CriticLens, FindingCategory, FindingSeverity, NomatonError, ReviewVerdict,
    WorkspaceRelPath,
};

const MAX_GROUNDED_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// Reason a candidate finding was dismissed by [`triage_verdicts_with_targets`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DismissalReason {
    /// Cited `target_file` is invalid, missing, or escapes the workspace root.
    MissingTargetFile,
    /// Cited 1-based `target_line` is past the end of `target_file`.
    LineOutOfRange,
    /// Cited `target_symbol` does not appear in `target_file`.
    MissingSymbol,
    /// Cited `target_file` or an intermediate directory is a symlink inside `workspace_root` (not a hallucination).
    SymlinkTarget,
    /// Target file exists but exceeded the size cap or could not be read (not a hallucination).
    UnreadableFile,
}

impl DismissalReason {
    /// Returns `true` when dismissal indicates an ungrounded critic hallucination.
    #[must_use]
    pub const fn is_hallucination(self) -> bool {
        matches!(
            self,
            Self::MissingTargetFile | Self::LineOutOfRange | Self::MissingSymbol
        )
    }
}

/// Audit record written to `dismissed_findings.jsonl` for human traceability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DismissedFinding {
    /// Critic lens that emitted the finding.
    pub lens: CriticLens,
    /// Original finding payload.
    pub finding: AtomicFinding,
    /// Deterministic dismissal cause.
    pub reason: DismissalReason,
}

/// Lexicographic blocking-finding counts `(S0, S1)` for stagnation detection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct BlockingCounts {
    /// Count of surviving `S0Blocker` findings.
    pub blockers: usize,
    /// Count of surviving `S1Critical` findings.
    pub criticals: usize,
}

impl BlockingCounts {
    /// Returns `true` when zero blocking findings remain.
    #[must_use]
    pub const fn is_zero(self) -> bool {
        self.blockers == 0 && self.criticals == 0
    }
}

/// Deterministic triage result across a parallel batch of [`ReviewVerdict`]s.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TriageReport {
    /// Surviving findings sorted strictly by `RepairOrder` then `FindingSeverity`.
    pub surviving: Vec<AtomicFinding>,
    /// Dismissed findings queued for `dismissed_findings.jsonl`.
    pub dismissed: Vec<DismissedFinding>,
    /// Lenses whose *entire* set of blocking findings failed worktree grounding.
    pub hallucinating_lenses: Vec<CriticLens>,
    /// Lenses that returned [`ReviewVerdict::DeclinedToJudge`].
    pub abstaining_lenses: Vec<CriticLens>,
    /// Surviving `(S0, S1)` blocking counts.
    pub blocking_counts: BlockingCounts,
}

/// Grounds critic findings strictly against `inline_targets` (for non-code artifacts) and
/// confined regular files under `workspace_root`, then sorts surviving items strictly by
/// `RepairOrder` then `FindingSeverity`.
///
/// # Errors
/// Returns [`NomatonError::Io`] if `workspace_root` itself cannot be canonicalized.
pub fn triage_verdicts_with_targets(
    verdicts: &[ReviewVerdict],
    workspace_root: &Path,
    inline_targets: &BTreeMap<String, String>,
) -> Result<TriageReport, NomatonError> {
    let canonical_root = fs::canonicalize(workspace_root)?;
    let mut cache: BTreeMap<PathBuf, Result<String, DismissalReason>> = BTreeMap::new();
    let mut report = TriageReport::default();
    let mut merged_blocking_slots: BTreeMap<BlockingSlot, Vec<FindingSeverity>> = BTreeMap::new();

    for verdict in verdicts {
        match verdict {
            ReviewVerdict::DeclinedToJudge { critic_lens, .. } => {
                report.abstaining_lenses.push(*critic_lens);
            }
            ReviewVerdict::Completed {
                critic_lens,
                findings,
                ..
            } => {
                let mut blocking_total = 0usize;
                let mut blocking_hallucinated = 0usize;
                let mut lens_blocking_slots: BTreeMap<BlockingSlot, Vec<FindingSeverity>> =
                    BTreeMap::new();

                for finding in findings {
                    if finding.severity.is_blocking() {
                        blocking_total += 1;
                    }
                    match check_finding(finding, &canonical_root, inline_targets, &mut cache) {
                        Err(reason) => {
                            if finding.severity.is_blocking() && reason.is_hallucination() {
                                blocking_hallucinated += 1;
                            }
                            report.dismissed.push(DismissedFinding {
                                lens: *critic_lens,
                                finding: finding.clone(),
                                reason,
                            });
                        }
                        Ok(normalized_target) => {
                            let normalized_finding =
                                finding.with_normalized_target(&normalized_target);
                            if normalized_finding.severity.is_blocking() {
                                let slot = blocking_slot(&normalized_finding);
                                lens_blocking_slots
                                    .entry(slot)
                                    .or_default()
                                    .push(normalized_finding.severity);
                            }
                            report.surviving.push(normalized_finding);
                        }
                    }
                }

                merge_lens_blocking_slots(&mut merged_blocking_slots, lens_blocking_slots);

                if blocking_total > 0 && blocking_hallucinated == blocking_total {
                    report.hallucinating_lenses.push(*critic_lens);
                }
            }
        }
    }

    report.blocking_counts = counts_from_blocking_slots(&merged_blocking_slots);

    report.surviving.sort_by(|left, right| {
        (
            left.repair_order,
            left.severity,
            left.check_key.as_str(),
            left.target_file.as_str(),
            left.target_line,
        )
            .cmp(&(
                right.repair_order,
                right.severity,
                right.check_key.as_str(),
                right.target_file.as_str(),
                right.target_line,
            ))
    });

    Ok(report)
}

fn check_finding(
    finding: &AtomicFinding,
    canonical_root: &Path,
    inline_targets: &BTreeMap<String, String>,
    cache: &mut BTreeMap<PathBuf, Result<String, DismissalReason>>,
) -> Result<WorkspaceRelPath, DismissalReason> {
    let parsed_rel = WorkspaceRelPath::try_new(finding.target_file.as_str())
        .map_err(|_| DismissalReason::MissingTargetFile)?;
    let normalized = parsed_rel.as_str();

    if let Some(contents) = inline_targets.get(normalized) {
        check_contents(finding, normalized, contents, inline_targets)?;
        return Ok(parsed_rel);
    }

    let canonical = match resolve_confined_file(canonical_root, normalized) {
        Ok(file) => file.canonical,
        Err(ConfinedPathError::MissingOrEscaping) => {
            return Err(DismissalReason::MissingTargetFile);
        }
        Err(ConfinedPathError::Unreadable) => return Err(DismissalReason::UnreadableFile),
        Err(ConfinedPathError::Symlink) => return Err(DismissalReason::SymlinkTarget),
    };

    let contents = read_cached_file(&canonical, cache)?;
    check_contents(finding, normalized, contents, inline_targets)?;
    Ok(parsed_rel)
}

fn read_cached_file<'a>(
    canonical: &Path,
    cache: &'a mut BTreeMap<PathBuf, Result<String, DismissalReason>>,
) -> Result<&'a str, DismissalReason> {
    if !cache.contains_key(canonical) {
        let loaded = read_bounded_lossy(canonical);
        cache.insert(canonical.to_path_buf(), loaded);
    }
    match cache.get(canonical) {
        Some(Ok(text)) => Ok(text.as_str()),
        Some(Err(reason)) => Err(*reason),
        None => Err(DismissalReason::UnreadableFile),
    }
}

fn read_bounded_lossy(canonical: &Path) -> Result<String, DismissalReason> {
    let file = File::open(canonical).map_err(|_| DismissalReason::UnreadableFile)?;
    let mut bytes = Vec::new();
    let mut limited = file.take(MAX_GROUNDED_FILE_BYTES + 1);
    limited
        .read_to_end(&mut bytes)
        .map_err(|_| DismissalReason::UnreadableFile)?;
    if bytes.len() as u64 > MAX_GROUNDED_FILE_BYTES {
        return Err(DismissalReason::UnreadableFile);
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn check_contents(
    finding: &AtomicFinding,
    normalized_path: &str,
    contents: &str,
    inline_targets: &BTreeMap<String, String>,
) -> Result<(), DismissalReason> {
    if let Some(line) = finding.target_line {
        let line_u32 = line.get();
        let line_count = contents.lines().count();
        let line_usize = usize::try_from(line_u32).unwrap_or(usize::MAX);
        let empty_file_anchor = contents.is_empty() && line_u32 == 1;
        if !empty_file_anchor && line_usize > line_count {
            return Err(DismissalReason::LineOutOfRange);
        }
    }
    if let Some(symbol) = &finding.target_symbol
        && !symbol.trim().is_empty()
    {
        let file_stem = Path::new(normalized_path)
            .file_stem()
            .and_then(|stem| stem.to_str());
        let found_in_target = symbol_matches_text(contents, symbol, file_stem);
        let found_in_inline = !found_in_target
            && !inline_targets.is_empty()
            && inline_targets
                .values()
                .any(|doc| symbol_matches_text(doc, symbol, file_stem));
        if !found_in_target && !found_in_inline {
            return Err(DismissalReason::MissingSymbol);
        }
    }
    Ok(())
}

type BlockingSlot = (String, Option<String>, FindingCategory);

fn blocking_slot(finding: &AtomicFinding) -> BlockingSlot {
    (
        finding.target_file.as_str().to_owned(),
        finding
            .target_symbol
            .as_deref()
            .and_then(normalized_symbol_leaf),
        finding.category,
    )
}

fn normalized_symbol_leaf(symbol: &str) -> Option<String> {
    let trimmed = strip_call_suffix(symbol.trim());
    if trimmed.is_empty() {
        return None;
    }
    let leaf = split_symbol_segments(trimmed).last().copied()?;
    Some(leaf.to_owned())
}

fn merge_lens_blocking_slots(
    merged: &mut BTreeMap<BlockingSlot, Vec<FindingSeverity>>,
    lens_slots: BTreeMap<BlockingSlot, Vec<FindingSeverity>>,
) {
    for (slot, mut incoming) in lens_slots {
        incoming.sort_unstable();
        let entry = merged.entry(slot).or_default();
        for (index, severity) in incoming.into_iter().enumerate() {
            if let Some(existing) = entry.get_mut(index) {
                if severity < *existing {
                    *existing = severity;
                }
            } else {
                entry.push(severity);
            }
        }
    }
}

fn counts_from_blocking_slots(
    merged: &BTreeMap<BlockingSlot, Vec<FindingSeverity>>,
) -> BlockingCounts {
    let mut counts = BlockingCounts::default();
    for severity in merged.values().flatten() {
        match severity {
            FindingSeverity::S0Blocker => counts.blockers += 1,
            FindingSeverity::S1Critical => counts.criticals += 1,
            FindingSeverity::S2Improvement | FindingSeverity::S3Nit => {}
        }
    }
    counts
}

fn symbol_matches_text(contents: &str, symbol: &str, file_stem: Option<&str>) -> bool {
    let trimmed = strip_call_suffix(symbol.trim());
    if trimmed.is_empty() {
        return true;
    }
    if contents.contains(trimmed) {
        return true;
    }
    let segments = split_symbol_segments(trimmed);
    let Some(&leaf) = segments.last() else {
        return false;
    };
    if segments.len() == 1 {
        return contains_identifier_token(contents, leaf);
    }
    if !contains_identifier_token(contents, leaf) {
        return false;
    }
    segments[..segments.len() - 1].iter().all(|&segment| {
        matches!(segment, "crate" | "self" | "super" | "Self")
            || file_stem.is_some_and(|stem| stem == segment)
            || contains_identifier_token(contents, segment)
    })
}

fn strip_call_suffix(symbol: &str) -> &str {
    symbol.strip_suffix("()").unwrap_or(symbol).trim()
}

fn split_symbol_segments(symbol: &str) -> Vec<&str> {
    symbol
        .split("::")
        .flat_map(|part| part.split('.'))
        .map(str::trim)
        .filter(|segment| !segment.is_empty())
        .collect()
}

fn contains_identifier_token(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let starts_ident = needle.chars().next().is_some_and(is_ident_char);
    let ends_ident = needle.chars().next_back().is_some_and(is_ident_char);
    haystack.match_indices(needle).any(|(start, _)| {
        let before_ok = !starts_ident
            || haystack[..start]
                .chars()
                .next_back()
                .is_none_or(|character| !is_ident_char(character));
        let end = start + needle.len();
        let after_ok = !ends_ident
            || haystack[end..]
                .chars()
                .next()
                .is_none_or(|character| !is_ident_char(character));
        before_ok && after_ok
    })
}

const fn is_ident_char(character: char) -> bool {
    character.is_ascii_alphanumeric() || character == '_'
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;
    use std::os::unix::fs::symlink;

    use pretty_assertions::assert_eq;
    use rstest::rstest;
    use tempfile::TempDir;

    use super::*;
    use crate::model::{
        AtomicFindingFields, ConceptualFix, FindingCategory, NonEmptyText, RepairOrder, Sha256Hex,
    };

    fn make_finding(
        key: &str,
        file: &str,
        line: Option<u32>,
        symbol: Option<&str>,
        order: RepairOrder,
        severity: FindingSeverity,
    ) -> AtomicFinding {
        AtomicFinding::try_new(AtomicFindingFields {
            check_key: NonEmptyText::try_new(key).unwrap(),
            target_file: NonEmptyText::try_new(file).unwrap(),
            target_line: line.and_then(NonZeroU32::new),
            target_symbol: symbol.map(String::from),
            repair_order: order,
            severity,
            category: FindingCategory::Correctness,
            falsifiable_evidence: String::from("verified"),
            conceptual_fix: ConceptualFix::try_new("Fix invariant.").unwrap(),
        })
        .unwrap()
    }

    fn completed(lens: CriticLens, findings: Vec<AtomicFinding>) -> ReviewVerdict {
        ReviewVerdict::Completed {
            critic_lens: lens,
            artifact_digest: Sha256Hex::from_digest([0xaa; 32]),
            findings,
            silent_escalation_flags: Vec::new(),
        }
    }

    #[test]
    fn rejects_traversal_before_inline_targets_and_normalizes_dot_slash() {
        let temp = TempDir::new().unwrap();
        let inline = BTreeMap::from([(String::from("design"), String::from("# Spec\n"))]);
        let verdicts = vec![completed(
            CriticLens::Holistic,
            vec![
                make_finding(
                    "../design",
                    "../design",
                    Some(1),
                    None,
                    RepairOrder::P1FunctionalApi,
                    FindingSeverity::S1Critical,
                ),
                make_finding(
                    "ok",
                    "./design",
                    Some(1),
                    None,
                    RepairOrder::P1FunctionalApi,
                    FindingSeverity::S1Critical,
                ),
            ],
        )];
        let report = triage_verdicts_with_targets(&verdicts, temp.path(), &inline).unwrap();
        assert_eq!(report.surviving.len(), 1);
        assert_eq!(report.surviving[0].target_file.as_str(), "design");
        assert_eq!(
            report.dismissed[0].reason,
            DismissalReason::MissingTargetFile
        );
    }

    #[test]
    fn blocks_retargeted_symlink_and_accepts_empty_file_deletion_anchor() {
        let temp = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        fs::write(temp.path().join("untouched.rs"), "pub fn secret() {}\n").unwrap();
        symlink(
            temp.path().join("untouched.rs"),
            temp.path().join("link.rs"),
        )
        .unwrap();
        fs::write(outside.path().join("ext.rs"), "pub fn ext() {}\n").unwrap();
        symlink(outside.path().join("ext.rs"), temp.path().join("escape.rs")).unwrap();
        symlink(
            temp.path().join("missing.rs"),
            temp.path().join("dangling.rs"),
        )
        .unwrap();
        fs::write(temp.path().join("emptied.rs"), "").unwrap();
        let verdicts = vec![completed(
            CriticLens::Holistic,
            vec![
                make_finding(
                    "sym",
                    "link.rs",
                    Some(1),
                    Some("secret"),
                    RepairOrder::P1FunctionalApi,
                    FindingSeverity::S1Critical,
                ),
                make_finding(
                    "esc",
                    "escape.rs",
                    Some(1),
                    Some("ext"),
                    RepairOrder::P1FunctionalApi,
                    FindingSeverity::S1Critical,
                ),
                make_finding(
                    "dang",
                    "dangling.rs",
                    Some(1),
                    None,
                    RepairOrder::P1FunctionalApi,
                    FindingSeverity::S1Critical,
                ),
                make_finding(
                    "del",
                    "emptied.rs",
                    Some(1),
                    None,
                    RepairOrder::P1FunctionalApi,
                    FindingSeverity::S1Critical,
                ),
            ],
        )];
        let report =
            triage_verdicts_with_targets(&verdicts, temp.path(), &BTreeMap::new()).unwrap();
        let dismissed_summary: Vec<(&str, DismissalReason)> = report
            .dismissed
            .iter()
            .map(|dismissed| (dismissed.finding.check_key.as_str(), dismissed.reason))
            .collect();
        assert_eq!(report.surviving.len(), 1);
        assert_eq!(report.surviving[0].check_key.as_str(), "del");
        assert_eq!(
            dismissed_summary,
            vec![
                ("sym", DismissalReason::SymlinkTarget),
                ("esc", DismissalReason::MissingTargetFile),
                ("dang", DismissalReason::MissingTargetFile),
            ]
        );
        assert!(!DismissalReason::SymlinkTarget.is_hallucination());
    }

    #[rstest]
    #[case::code_stage(BTreeMap::new())]
    #[case::non_code_stage(BTreeMap::from([(String::from("design"), String::from("# Design\n"))]))]
    fn rejects_intermediate_dir_symlink_across_severities_and_modalities_without_hallucination(
        #[case] inline: BTreeMap<String, String>,
    ) {
        use FindingSeverity::{S0Blocker, S1Critical, S2Improvement, S3Nit};

        let temp = TempDir::new().unwrap();
        fs::create_dir_all(temp.path().join("real")).unwrap();
        fs::write(temp.path().join("real/target.rs"), "fn a() {}\n").unwrap();
        symlink(temp.path().join("real"), temp.path().join("linked")).unwrap();
        symlink(
            temp.path().join("real/target.rs"),
            temp.path().join("leaf_link.rs"),
        )
        .unwrap();

        let verdicts = vec![completed(
            CriticLens::Holistic,
            vec![
                make_finding(
                    "dir-s0",
                    "linked/target.rs",
                    Some(1),
                    None,
                    RepairOrder::P0Architectural,
                    S0Blocker,
                ),
                make_finding(
                    "dir-s1",
                    "linked/target.rs",
                    Some(1),
                    None,
                    RepairOrder::P1FunctionalApi,
                    S1Critical,
                ),
                make_finding(
                    "leaf-s2",
                    "leaf_link.rs",
                    Some(1),
                    None,
                    RepairOrder::P2LocalScope,
                    S2Improvement,
                ),
                make_finding(
                    "leaf-s3",
                    "leaf_link.rs",
                    Some(1),
                    None,
                    RepairOrder::P3StyleLint,
                    S3Nit,
                ),
            ],
        )];
        let report = triage_verdicts_with_targets(&verdicts, temp.path(), &inline).unwrap();
        let reasons: Vec<DismissalReason> = report
            .dismissed
            .iter()
            .map(|dismissed| dismissed.reason)
            .collect();

        assert_eq!(report.surviving.len(), 0);
        assert_eq!(reasons, vec![DismissalReason::SymlinkTarget; 4]);
        assert_eq!(report.hallucinating_lenses, Vec::new());
    }

    #[test]
    fn allows_empty_file_line_one_anchor() {
        let temp = TempDir::new().unwrap();
        fs::write(temp.path().join("empty.rs"), "").unwrap();
        let report = triage_verdicts_with_targets(
            &[completed(
                CriticLens::Holistic,
                vec![make_finding(
                    "empty",
                    "empty.rs",
                    Some(1),
                    None,
                    RepairOrder::P1FunctionalApi,
                    FindingSeverity::S1Critical,
                )],
            )],
            temp.path(),
            &BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(report.surviving.len(), 1);
    }

    #[test]
    fn grounds_qualified_rust_symbols_and_rejects_hallucinated_containers_or_leaves() {
        let temp = TempDir::new().unwrap();
        fs::create_dir_all(temp.path().join("src")).unwrap();
        let quota_source = [
            "pub struct RateLimiter;",
            "impl RateLimiter {",
            "    pub fn try_acquire_all(&mut self) {}",
            "}",
            "",
        ]
        .join("\n");
        fs::write(temp.path().join("src/quota.rs"), quota_source).unwrap();
        let verdicts = vec![completed(
            CriticLens::Holistic,
            vec![
                make_finding(
                    "qualified-method",
                    "src/quota.rs",
                    Some(3),
                    Some("RateLimiter::try_acquire_all"),
                    RepairOrder::P1FunctionalApi,
                    FindingSeverity::S1Critical,
                ),
                make_finding(
                    "module-stem",
                    "src/quota.rs",
                    Some(3),
                    Some("quota::try_acquire_all()"),
                    RepairOrder::P2LocalScope,
                    FindingSeverity::S2Improvement,
                ),
                make_finding(
                    "fake-container",
                    "src/quota.rs",
                    Some(3),
                    Some("GhostLimiter::try_acquire_all"),
                    RepairOrder::P1FunctionalApi,
                    FindingSeverity::S1Critical,
                ),
                make_finding(
                    "fake-leaf",
                    "src/quota.rs",
                    Some(3),
                    Some("RateLimiter::nonexistent"),
                    RepairOrder::P1FunctionalApi,
                    FindingSeverity::S1Critical,
                ),
            ],
        )];
        let report =
            triage_verdicts_with_targets(&verdicts, temp.path(), &BTreeMap::new()).unwrap();
        let surviving_keys: Vec<&str> = report
            .surviving
            .iter()
            .map(|finding| finding.check_key.as_str())
            .collect();
        let dismissed_summary: Vec<(&str, DismissalReason)> = report
            .dismissed
            .iter()
            .map(|dismissed| (dismissed.finding.check_key.as_str(), dismissed.reason))
            .collect();

        assert_eq!(surviving_keys, vec!["qualified-method", "module-stem"]);
        assert_eq!(
            dismissed_summary,
            vec![
                ("fake-container", DismissalReason::MissingSymbol),
                ("fake-leaf", DismissalReason::MissingSymbol),
            ]
        );
    }

    #[test]
    fn non_code_design_stage_grounds_proposed_symbols_in_inline_artifact_only() {
        let temp = TempDir::new().unwrap();
        fs::create_dir_all(temp.path().join("cfg")).unwrap();
        fs::write(
            temp.path().join("cfg/redact.py"),
            "def redact(v):\n    return v\n",
        )
        .unwrap();
        let inline = BTreeMap::from([(
            String::from("design"),
            String::from("## Section 2\nAdd helper `_mask_url_passwords` called from `redact`.\n"),
        )]);
        let verdicts = vec![completed(
            CriticLens::FirstCitizen,
            vec![
                make_finding(
                    "proposed-helper",
                    "cfg/redact.py",
                    None,
                    Some("_mask_url_passwords"),
                    RepairOrder::P2LocalScope,
                    FindingSeverity::S2Improvement,
                ),
                make_finding(
                    "hallucinated-helper",
                    "cfg/redact.py",
                    None,
                    Some("_never_mentioned"),
                    RepairOrder::P2LocalScope,
                    FindingSeverity::S2Improvement,
                ),
            ],
        )];

        let design_report = triage_verdicts_with_targets(&verdicts, temp.path(), &inline).unwrap();
        let code_report =
            triage_verdicts_with_targets(&verdicts, temp.path(), &BTreeMap::new()).unwrap();

        let design_surviving: Vec<&str> = design_report
            .surviving
            .iter()
            .map(|finding| finding.check_key.as_str())
            .collect();
        let design_dismissed: Vec<(&str, DismissalReason)> = design_report
            .dismissed
            .iter()
            .map(|dismissed| (dismissed.finding.check_key.as_str(), dismissed.reason))
            .collect();
        let code_dismissed: Vec<(&str, DismissalReason)> = code_report
            .dismissed
            .iter()
            .map(|dismissed| (dismissed.finding.check_key.as_str(), dismissed.reason))
            .collect();

        assert_eq!(design_surviving, vec!["proposed-helper"]);
        assert_eq!(
            design_dismissed,
            vec![("hallucinated-helper", DismissalReason::MissingSymbol)]
        );
        assert_eq!(code_report.surviving.len(), 0);
        assert_eq!(
            code_dismissed,
            vec![
                ("proposed-helper", DismissalReason::MissingSymbol),
                ("hallucinated-helper", DismissalReason::MissingSymbol),
            ]
        );
    }

    #[test]
    fn deduplicates_overlapping_blocking_counts_across_lenses_while_preserving_intra_lens_findings()
    {
        let temp = TempDir::new().unwrap();
        fs::create_dir_all(temp.path().join("cfg")).unwrap();
        fs::write(
            temp.path().join("cfg/redact.py"),
            "def redact(v):\n    return v\n",
        )
        .unwrap();
        let make_categorized_finding =
            |key: &str, symbol: &str, severity: FindingSeverity, category: FindingCategory| {
                AtomicFinding::try_new(AtomicFindingFields {
                    check_key: NonEmptyText::try_new(key).unwrap(),
                    target_file: NonEmptyText::try_new("cfg/redact.py").unwrap(),
                    target_line: NonZeroU32::new(1),
                    target_symbol: Some(String::from(symbol)),
                    repair_order: RepairOrder::P1FunctionalApi,
                    severity,
                    category,
                    falsifiable_evidence: String::from("verified"),
                    conceptual_fix: ConceptualFix::try_new("Fix invariant.").unwrap(),
                })
                .unwrap()
            };
        let verdicts = vec![
            completed(
                CriticLens::Holistic,
                vec![
                    make_categorized_finding(
                        "h-sec-1",
                        "redact",
                        FindingSeverity::S1Critical,
                        FindingCategory::Security,
                    ),
                    make_categorized_finding(
                        "h-sec-2",
                        "redact",
                        FindingSeverity::S1Critical,
                        FindingCategory::Security,
                    ),
                ],
            ),
            completed(
                CriticLens::FirstCitizen,
                vec![
                    make_categorized_finding(
                        "fc-sec-1",
                        "redact.redact",
                        FindingSeverity::S0Blocker,
                        FindingCategory::Security,
                    ),
                    make_categorized_finding(
                        "fc-corr-1",
                        "redact",
                        FindingSeverity::S1Critical,
                        FindingCategory::Correctness,
                    ),
                ],
            ),
        ];

        let report =
            triage_verdicts_with_targets(&verdicts, temp.path(), &BTreeMap::new()).unwrap();

        // Security slot joins [S1, S1] with [S0] => [S0, S1]; Correctness adds [S1] => {1, 2}.
        assert_eq!(report.surviving.len(), 4);
        assert_eq!(
            report.blocking_counts,
            BlockingCounts {
                blockers: 1,
                criticals: 2,
            }
        );
    }

    #[test]
    fn keeps_grounded_s1_omissions_header_anchors_and_untouched_callers_while_blocking_symlinks() {
        use FindingSeverity::{S0Blocker, S1Critical, S2Improvement};

        let temp = TempDir::new().unwrap();
        let src = temp.path().join("src");
        fs::create_dir_all(&src).unwrap();
        let reconcile = ["pub fn recover() {", "    let last_seq = 1;", "}", ""].join("\n");
        fs::write(src.join("reconcile.rs"), reconcile).unwrap();
        fs::write(src.join("caller.rs"), "pub fn missing_caller() {}\n").unwrap();
        symlink(src.join("caller.rs"), src.join("alias.rs")).unwrap();

        let mk = |key, file, line, sym, sev| {
            make_finding(
                key,
                file,
                Some(line),
                Some(sym),
                RepairOrder::P1FunctionalApi,
                sev,
            )
        };
        let verdicts = vec![completed(
            CriticLens::Holistic,
            vec![
                mk("header-s0", "src/reconcile.rs", 1, "recover", S0Blocker),
                mk("header-s1", "src/reconcile.rs", 1, "recover", S1Critical),
                mk(
                    "touched-s2",
                    "src/reconcile.rs",
                    2,
                    "recover",
                    S2Improvement,
                ),
                mk(
                    "untouched-omission-s0",
                    "src/caller.rs",
                    1,
                    "missing_caller",
                    S0Blocker,
                ),
                mk(
                    "untouched-caller-s1",
                    "src/caller.rs",
                    1,
                    "missing_caller",
                    S1Critical,
                ),
                mk("symlink-s0", "src/alias.rs", 1, "missing_caller", S0Blocker),
            ],
        )];

        let report =
            triage_verdicts_with_targets(&verdicts, temp.path(), &BTreeMap::new()).unwrap();
        let surviving_keys: Vec<&str> = report
            .surviving
            .iter()
            .map(|finding| finding.check_key.as_str())
            .collect();
        let dismissed_summary: Vec<(&str, DismissalReason)> = report
            .dismissed
            .iter()
            .map(|dismissed| (dismissed.finding.check_key.as_str(), dismissed.reason))
            .collect();

        assert_eq!(
            surviving_keys,
            vec![
                "header-s0",
                "untouched-omission-s0",
                "header-s1",
                "untouched-caller-s1",
                "touched-s2",
            ]
        );
        assert_eq!(
            dismissed_summary,
            vec![("symlink-s0", DismissalReason::SymlinkTarget)]
        );
    }

    #[test]
    fn grounds_omission_s0_blockers_against_disk_and_flags_hallucinating_lenses() {
        let temp = TempDir::new().unwrap();
        fs::create_dir_all(temp.path().join("src")).unwrap();
        fs::write(
            temp.path().join("src/reconcile.rs"),
            "pub fn recover() {}\n",
        )
        .unwrap();
        fs::write(temp.path().join("src/caller.rs"), "pub fn caller() {}\n").unwrap();

        let verdicts = vec![completed(
            CriticLens::Holistic,
            vec![
                make_finding(
                    "oob-line",
                    "src/reconcile.rs",
                    Some(99),
                    Some("recover"),
                    RepairOrder::P1FunctionalApi,
                    FindingSeverity::S0Blocker,
                ),
                make_finding(
                    "ghost-symbol",
                    "src/caller.rs",
                    Some(1),
                    Some("ghost_fn"),
                    RepairOrder::P1FunctionalApi,
                    FindingSeverity::S0Blocker,
                ),
            ],
        )];

        let report =
            triage_verdicts_with_targets(&verdicts, temp.path(), &BTreeMap::new()).unwrap();
        let dismissed_summary: Vec<(&str, DismissalReason)> = report
            .dismissed
            .iter()
            .map(|dismissed| (dismissed.finding.check_key.as_str(), dismissed.reason))
            .collect();

        assert_eq!(report.surviving.len(), 0);
        assert_eq!(
            dismissed_summary,
            vec![
                ("oob-line", DismissalReason::LineOutOfRange),
                ("ghost-symbol", DismissalReason::MissingSymbol),
            ]
        );
        assert_eq!(report.hallucinating_lenses, vec![CriticLens::Holistic]);
    }

    #[test]
    fn symlink_target_reason_round_trips_and_is_not_hallucination() {
        let symlink: DismissalReason = serde_json::from_str("\"symlink_target\"").unwrap();
        assert_eq!(symlink, DismissalReason::SymlinkTarget);
        assert_eq!(
            serde_json::to_string(&symlink).unwrap(),
            "\"symlink_target\""
        );
        assert!(!symlink.is_hallucination());
    }
}
