//! Opt-in auto-approval triage.
//!
//! Deterministic repository rules decide whether a reviewed change request may
//! be approved without a human. Every rule must pass and any doubt fails
//! closed: the decision then asks for human review. The model never approves
//! on its own; its findings can only block. Rules are evaluated on the whole
//! change request at the reviewed head, not on the latest increment.

use crate::config::{AppConfig, AutoApprovalConfig, Severity};
use crate::review::ReviewOutput;
use anyhow::Context as _;
use globset::{Glob, GlobSet, GlobSetBuilder};
use serde::Serialize;
use std::fmt::Write as _;

pub const NOTICE_MARKER: &str = "<!-- cururu:auto-approval:v1 -->";
pub const TRIAGE_CHECK_NAME: &str = "Cururu triage";

/// Why a change request cannot be approved automatically.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum Veto {
    BlockedPath {
        path: String,
        pattern: String,
    },
    /// A `[[auto_approval.rules]]` entry with `approve = false` matched.
    RuleRequiresHuman {
        purpose: String,
        path: String,
        /// Changed paths matching the rule, `path` included.
        count: usize,
        /// Those paths, for the reading guide; not part of the outputs.
        #[serde(skip)]
        paths: Vec<String>,
    },
    UnparsedPath {
        path: String,
    },
    Unreviewable {
        path: String,
    },
    UnconfirmedCoverage {
        path: String,
    },
    TruncatedDiff {
        path: String,
    },
    DroppedFindings {
        count: usize,
    },
    OutsideAllowedPaths {
        path: String,
    },
    NotReviewed {
        path: String,
    },
    TooManyFiles {
        count: usize,
        max: usize,
    },
    TooManyLines {
        count: usize,
        max: usize,
    },
    IncompleteCoverage {
        reviewed: usize,
        changed: usize,
    },
    Finding {
        severity: String,
        path: String,
        line: Option<u32>,
        title: String,
    },
    AnalysisNotPassed {
        status: String,
    },
    ApprovalNotPermitted {
        detail: String,
    },
    StaleApprovalNotDismissed {
        detail: String,
    },
    QualityGateFailed {
        findings: usize,
    },
    /// `review.max_reviews_per_pr` paid reviews ran; pushes are no longer
    /// reviewed automatically.
    ReviewLimitReached {
        count: usize,
        max: usize,
    },
    /// `review.max_reviews_per_pr` is set but the earlier reviews could not
    /// be counted; pushes are not reviewed automatically meanwhile.
    ReviewHistoryUnavailable {
        detail: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Decision {
    /// Whether Cururu approves. Always false in observe mode.
    pub approved: bool,
    /// What the policy decided: equal to `approved` unless observing.
    pub would_approve: bool,
    /// The policy runs in observe mode: nothing is approved.
    pub observe: bool,
    pub head_sha: String,
    pub changed_files: usize,
    pub changed_lines: usize,
    pub vetoes: Vec<Veto>,
    /// Head of the earlier verified review whose unchanged files were
    /// carried over instead of being sent again.
    pub carried_from: Option<String>,
    /// Files sent again in a verification re-review (0 when nothing changed).
    pub rereviewed_files: usize,
    /// Files carried over from the verified review.
    pub carried_files: usize,
}

impl Decision {
    /// The value of the `auto_approval` workflow output: what happened. In
    /// observe mode nothing is approved, so it is `needs_human`.
    pub const fn status(&self) -> &'static str {
        if self.approved {
            "approved"
        } else {
            "needs_human"
        }
    }

    /// The value of the `auto_approval_verdict` workflow output: what the
    /// policy decided, in either mode.
    pub const fn verdict(&self) -> &'static str {
        if self.would_approve {
            "approved"
        } else {
            "needs_human"
        }
    }

    /// Block the decision with `veto`.
    pub fn veto(&mut self, veto: Veto) {
        self.approved = false;
        self.would_approve = false;
        self.vetoes.push(veto);
    }

    /// Record that the SCM refused the approval; a human must review instead.
    pub fn refuse(&mut self, detail: &str) {
        self.approved = false;
        self.would_approve = false;
        self.vetoes.push(Veto::ApprovalNotPermitted {
            detail: detail.into(),
        });
    }
}

/// Per-path rules with their compiled globs.
struct Rules<'a> {
    rules: Vec<(GlobSet, &'a crate::config::AutoApprovalRule)>,
}

impl<'a> Rules<'a> {
    fn new(policy: &'a AutoApprovalConfig) -> anyhow::Result<Self> {
        let rules = policy
            .rules
            .iter()
            .map(|rule| Ok((matcher(&rule.paths)?, rule)))
            .collect::<anyhow::Result<_>>()?;
        Ok(Self { rules })
    }

    /// The severity at or above which a finding in `path` blocks: the
    /// strictest `block_on` of the rules matching it, or `default`.
    fn block_on(&self, path: &str, default: Severity) -> Severity {
        self.rules
            .iter()
            .filter(|(set, _)| set.is_match(path))
            .filter_map(|(_, rule)| rule.block_on)
            .max_by_key(|severity| severity.rank())
            .unwrap_or(default)
    }
}

fn matcher(patterns: &[String]) -> anyhow::Result<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        builder.add(Glob::new(pattern)?);
    }
    Ok(builder.build()?)
}

/// Paths touched by one file patch, read from the per-path header lines
/// (`rename from`, `--- a/`, …) so renames and deletions out of a protected
/// area are caught. `Err` names a quoted path that cannot be checked safely.
pub fn touched_paths(file: &crate::diff::ChangedFile) -> Result<Vec<String>, String> {
    let mut paths = vec![file.path.clone()];
    for line in file.patch.lines().skip(1) {
        if line.starts_with("@@ ") {
            break;
        }
        if line.starts_with("--- \"") || line.starts_with("+++ \"") {
            return Err(file.path.clone());
        }
        let path = [
            "rename from ",
            "rename to ",
            "copy from ",
            "copy to ",
            "--- a/",
            "+++ b/",
        ]
        .iter()
        .find_map(|prefix| line.strip_prefix(prefix));
        let Some(path) = path else { continue };
        if path.starts_with('"') {
            return Err(file.path.clone());
        }
        if !paths.iter().any(|known| known == path) {
            paths.push(path.to_string());
        }
    }
    Ok(paths)
}

/// Added and removed lines inside hunks; header lines such as `+++ b/x` are
/// not counted, but an added line whose content starts with `++` is.
pub fn changed_line_count(file: &crate::diff::ChangedFile) -> usize {
    let mut in_hunk = false;
    let mut count = 0;
    for line in file.patch.lines() {
        if line.starts_with("@@ ") {
            in_hunk = true;
        } else if line.starts_with("diff --git ") {
            in_hunk = false;
        } else if in_hunk && (line.starts_with('+') || line.starts_with('-')) {
            count += 1;
        }
    }
    count
}

fn blocks(severity: &str, threshold: Severity) -> bool {
    // An unknown severity is treated as blocking.
    Severity::from_name(severity).is_none_or(|severity| severity.rank() <= threshold.rank())
}

/// Vetoes for parts of the change the review did not fully cover.
fn coverage_vetoes(output: &ReviewOutput) -> Vec<Veto> {
    let mut vetoes = Vec::new();
    for path in &output.ignored_paths {
        vetoes.push(Veto::NotReviewed { path: path.clone() });
    }
    for path in &output.unreviewable_paths {
        vetoes.push(Veto::Unreviewable { path: path.clone() });
    }
    for path in &output.unconfirmed_paths {
        vetoes.push(Veto::UnconfirmedCoverage { path: path.clone() });
    }
    for path in &output.truncated_paths {
        vetoes.push(Veto::TruncatedDiff { path: path.clone() });
    }
    if output.dropped_findings > 0 {
        vetoes.push(Veto::DroppedFindings {
            count: output.dropped_findings,
        });
    }
    vetoes
}

/// Vetoes from the paths each file touches (rules, blocked and allowed
/// paths); returns the number of changed lines.
fn path_vetoes(
    policy: &AutoApprovalConfig,
    rules: &Rules<'_>,
    output: &ReviewOutput,
    vetoes: &mut Vec<Veto>,
) -> anyhow::Result<usize> {
    let allowed = matcher(&policy.allowed_paths)?;
    let blocked = matcher(&policy.blocked_paths)?;
    let mut human_rules: std::collections::BTreeMap<usize, Vec<String>> =
        std::collections::BTreeMap::new();
    let mut changed_lines = 0usize;
    for file in &output.changed_files {
        changed_lines = changed_lines.saturating_add(changed_line_count(file));
        let paths = match touched_paths(file) {
            Ok(paths) => paths,
            Err(path) => {
                vetoes.push(Veto::UnparsedPath { path });
                continue;
            }
        };
        for path in paths {
            for (index, (set, rule)) in rules.rules.iter().enumerate() {
                if !rule.approve && set.is_match(&path) {
                    let entry = human_rules.entry(index).or_default();
                    if !entry.contains(&path) {
                        entry.push(path.clone());
                    }
                }
            }
            if let Some(index) = blocked.matches(&path).first() {
                vetoes.push(Veto::BlockedPath {
                    path: path.clone(),
                    pattern: policy.blocked_paths[*index].clone(),
                });
            }
            if !policy.allowed_paths.is_empty() && !allowed.is_match(&path) {
                vetoes.push(Veto::OutsideAllowedPaths { path });
            }
        }
    }
    for (index, paths) in human_rules {
        vetoes.push(Veto::RuleRequiresHuman {
            purpose: rules.rules[index].1.purpose.clone(),
            path: paths[0].clone(),
            count: paths.len(),
            paths,
        });
    }
    Ok(changed_lines)
}

/// Evaluate the policy for a completed review of the current head.
pub fn evaluate(
    policy: &AutoApprovalConfig,
    analysis_enabled: bool,
    output: &ReviewOutput,
) -> anyhow::Result<Decision> {
    let rules = Rules::new(policy)?;
    let mut vetoes = coverage_vetoes(output);
    let changed_lines = path_vetoes(policy, &rules, output, &mut vetoes)?;
    let changed_files =
        output.changed_files.len() + output.ignored_paths.len() + output.unreviewable_paths.len();
    if changed_files > policy.max_changed_files {
        vetoes.push(Veto::TooManyFiles {
            count: changed_files,
            max: policy.max_changed_files,
        });
    }
    if changed_lines > policy.max_changed_lines {
        vetoes.push(Veto::TooManyLines {
            count: changed_lines,
            max: policy.max_changed_lines,
        });
    }
    if output.review.files_reviewed < output.changed_files.len() {
        vetoes.push(Veto::IncompleteCoverage {
            reviewed: output.review.files_reviewed,
            changed: output.changed_files.len(),
        });
    }
    // Analyzer findings may have been filtered out of the published review
    // by policy; they still block.
    for finding in output
        .review
        .findings
        .iter()
        .chain(&output.analysis.findings)
    {
        let duplicate = vetoes.iter().any(|veto| {
            matches!(veto, Veto::Finding { path, line, title, .. }
                if *path == finding.path && *line == finding.line && *title == finding.title)
        });
        if !duplicate
            && blocks(
                &finding.severity,
                rules.block_on(&finding.path, policy.block_on),
            )
        {
            vetoes.push(Veto::Finding {
                severity: finding.severity.clone(),
                path: finding.path.clone(),
                line: finding.line,
                title: finding.title.clone(),
            });
        }
    }
    let (carried_from, rereviewed_files, carried_files) =
        output
            .incremental
            .as_ref()
            .map_or((None, 0, 0), |selection| {
                (
                    Some(selection.since_head.clone()),
                    selection.changed.len(),
                    selection.unchanged.len(),
                )
            });
    if analysis_enabled && output.analysis.status != "passed" {
        vetoes.push(Veto::AnalysisNotPassed {
            status: output.analysis.status.clone(),
        });
    }
    Ok(Decision {
        approved: vetoes.is_empty(),
        would_approve: vetoes.is_empty(),
        observe: false,
        head_sha: output.head_sha.clone(),
        changed_files,
        changed_lines,
        vetoes,
        carried_from,
        rereviewed_files,
        carried_files,
    })
}

/// Whether runs record a verified state (see
/// [`crate::incremental::ReviewedFiles::verified`]): auto-approval is on, or
/// a quality gate is combined with `incremental = "changed_files"`.
pub fn records_verified_state(config: &AppConfig) -> bool {
    config.auto_approval.enabled
        || (config.review.policy.fail_on != cururu_core::FailOn::Off
            && config.review.policy.incremental.changed_files())
}

/// The quality gate's threshold, when one is configured.
const fn gate_threshold(config: &AppConfig) -> Option<Severity> {
    match config.review.policy.fail_on {
        cururu_core::FailOn::Off => None,
        cururu_core::FailOn::Critical => Some(Severity::Critical),
        cururu_core::FailOn::High => Some(Severity::High),
        cururu_core::FailOn::Medium => Some(Severity::Medium),
        cururu_core::FailOn::Low => Some(Severity::Low),
    }
}

/// Fingerprint of everything a verified state was checked against. A state
/// recorded under another policy is not carried over.
pub fn policy_fingerprint(config: &AppConfig) -> String {
    use sha2::{Digest, Sha256};
    // Everything that decides which findings a carried file had: the
    // findings policy (not how pushes are re-reviewed) and the analyzers.
    let mut findings_policy = config.review.policy.clone();
    findings_policy.incremental = cururu_engine::review_policy::Incremental::Off;
    let mut policy = serde_json::json!({
        "auto_approval": config.auto_approval.enabled.then_some(&config.auto_approval),
        "gate": gate_threshold(config).map(Severity::as_str),
        "findings_policy": format!("{findings_policy:?}"),
        "analysis": format!("{:?}", config.analysis),
    });
    // Absent for `single`, so states recorded before strategies stay valid.
    if config.review.strategy.kind != crate::review_strategy::StrategyKind::Single {
        policy["strategy"] = config.review.strategy.describe().into();
    }
    hex::encode(Sha256::digest(policy.to_string().as_bytes()))
        .chars()
        .take(16)
        .collect()
}

/// Paths with a finding that blocks auto-approval (per path, with the
/// rules) or fails the quality gate; an unknown severity counts. A verified
/// state leaves them out, so they are reviewed again.
pub fn blocking_paths<'a>(
    config: &AppConfig,
    findings: impl IntoIterator<Item = &'a cururu_core::ReviewFinding>,
) -> anyhow::Result<Vec<String>> {
    let approval = &config.auto_approval;
    let rules = Rules::new(approval)?;
    let gate = gate_threshold(config);
    let mut paths: Vec<String> = Vec::new();
    for finding in findings {
        let approval_blocks = approval.enabled
            && blocks(
                &finding.severity,
                rules.block_on(&finding.path, approval.block_on),
            );
        let gate_blocks = gate.is_some_and(|gate| blocks(&finding.severity, gate));
        if (approval_blocks || gate_blocks) && !paths.contains(&finding.path) {
            paths.push(finding.path.clone());
        }
    }
    Ok(paths)
}

/// Attach the decision to a review when the policy is enabled.
pub fn attach(config: &AppConfig, output: &mut ReviewOutput) -> anyhow::Result<()> {
    if config.auto_approval.enabled {
        let mut decision = evaluate(&config.auto_approval, config.analysis.enabled, output)?;
        // Never approve a review that fails the configured quality gate,
        // whatever `block_on` says.
        let report = crate::quality::evaluate(&output.review, config.review.policy.fail_on);
        if !report.passed {
            decision.veto(Veto::QualityGateFailed {
                findings: report.findings_count,
            });
        }
        if config.auto_approval.mode == crate::config::AutoApprovalMode::Observe {
            decision.observe = true;
            decision.approved = false;
        }
        output.auto_approval = Some(decision);
    }
    Ok(())
}

fn portuguese(language: &str) -> bool {
    language.to_ascii_lowercase().starts_with("pt")
}

fn code(value: &str) -> String {
    format!(
        "`{}`",
        crate::output::neutralize_markers(value).replace('`', "'")
    )
}

fn location(path: &str, line: Option<u32>) -> String {
    line.map_or_else(|| code(path), |line| code(&format!("{path}:{line}")))
}

// A table of localized messages; splitting it would hurt readability.
#[allow(clippy::too_many_lines)]
pub fn describe(veto: &Veto, language: &str) -> String {
    let pt = portuguese(language);
    match veto {
        Veto::BlockedPath { path, pattern } => {
            if pt {
                format!(
                    "{} corresponde ao caminho protegido {}",
                    code(path),
                    code(pattern)
                )
            } else {
                format!(
                    "{} matches the protected path {}",
                    code(path),
                    code(pattern)
                )
            }
        }
        Veto::RuleRequiresHuman {
            purpose,
            path,
            count,
            ..
        } => {
            let purpose = if purpose.is_empty() {
                String::new()
            } else {
                format!(": {}", code(&purpose.replace('\n', " ")))
            };
            let others = count.saturating_sub(1);
            if pt {
                let more = if others > 0 {
                    format!(" e mais {others} arquivo(s)")
                } else {
                    String::new()
                };
                format!(
                    "{}{more} exige(m) review humano pela regra de auto-aprovação{purpose}",
                    code(path)
                )
            } else {
                let more = if others > 0 {
                    format!(" and {others} more file(s)")
                } else {
                    String::new()
                };
                format!(
                    "{}{more} always need(s) a human reviewer under the auto-approval rule{purpose}",
                    code(path)
                )
            }
        }
        Veto::ReviewLimitReached { count, max } => {
            if pt {
                format!(
                    "o PR já teve {count} review(s) do Cururu que chamaram o modelo (limite `review.max_reviews_per_pr` = {max}), então novos pushes não são revisados automaticamente; comente `/cururu review` para revisar de novo"
                )
            } else {
                format!(
                    "the PR already had {count} Cururu review(s) that called the model (limit `review.max_reviews_per_pr` = {max}), so new pushes are not reviewed automatically; comment `/cururu review` to review again"
                )
            }
        }
        Veto::ReviewHistoryUnavailable { detail } => {
            let detail = code(detail);
            if pt {
                format!(
                    "não foi possível contar os reviews anteriores do Cururu ({detail}) para aplicar `review.max_reviews_per_pr`, então este push não foi revisado automaticamente; comente `/cururu review` para revisar"
                )
            } else {
                format!(
                    "Cururu's earlier reviews could not be counted ({detail}) to apply `review.max_reviews_per_pr`, so this push was not reviewed automatically; comment `/cururu review` to review it"
                )
            }
        }
        Veto::UnconfirmedCoverage { path } => {
            if pt {
                format!(
                    "o modelo não confirmou ter revisado {} por completo",
                    code(path)
                )
            } else {
                format!(
                    "the model did not confirm reviewing {} completely",
                    code(path)
                )
            }
        }
        Veto::DroppedFindings { count } => {
            if pt {
                format!(
                    "{count} achado(s) apontavam para linhas fora do diff e foram descartados, então não dá para confirmar que o PR está limpo"
                )
            } else {
                format!(
                    "{count} finding(s) pointed at lines outside the diff and were dropped, so the PR cannot be confirmed clean"
                )
            }
        }
        Veto::TruncatedDiff { path } => {
            if pt {
                format!(
                    "uma linha do diff de {} é maior que `review.chunk_bytes` e foi cortada, então ele foi revisado só em parte",
                    code(path)
                )
            } else {
                format!(
                    "a diff line in {} is longer than `review.chunk_bytes` and was cut, so it was only partially reviewed",
                    code(path)
                )
            }
        }
        Veto::Unreviewable { path } => {
            if pt {
                format!(
                    "{} é um arquivo binário ou submódulo e não foi revisado",
                    code(path)
                )
            } else {
                format!(
                    "{} is a binary file or submodule change and was not reviewed",
                    code(path)
                )
            }
        }
        Veto::UnparsedPath { path } => {
            if pt {
                format!(
                    "um caminho em {} está entre aspas e não pode ser verificado com segurança",
                    code(path)
                )
            } else {
                format!(
                    "a path in {} is quoted and cannot be checked safely",
                    code(path)
                )
            }
        }
        Veto::OutsideAllowedPaths { path } => {
            if pt {
                format!(
                    "{} está fora dos caminhos permitidos para auto-aprovação",
                    code(path)
                )
            } else {
                format!(
                    "{} is outside the paths allowed for auto-approval",
                    code(path)
                )
            }
        }
        Veto::NotReviewed { path } => {
            if pt {
                format!(
                    "{} foi alterado, mas está excluído do review pela configuração",
                    code(path)
                )
            } else {
                format!(
                    "{} changed but is excluded from review by configuration",
                    code(path)
                )
            }
        }
        Veto::TooManyFiles { count, max } => {
            if pt {
                format!("{count} arquivos alterados (limite: {max})")
            } else {
                format!("{count} changed files (limit: {max})")
            }
        }
        Veto::TooManyLines { count, max } => {
            if pt {
                format!("{count} linhas alteradas (limite: {max})")
            } else {
                format!("{count} changed lines (limit: {max})")
            }
        }
        Veto::IncompleteCoverage { reviewed, changed } => {
            if pt {
                format!("o review cobriu {reviewed} de {changed} arquivos")
            } else {
                format!("the review covered {reviewed} of {changed} files")
            }
        }
        Veto::Finding {
            severity,
            path,
            line,
            title,
        } => {
            // Model-written text: render it literally so Markdown, HTML or
            // mentions cannot change the message.
            let title = code(&title.replace('\n', " "));
            if pt {
                format!(
                    "achado {} em {}: {title}",
                    code(severity),
                    location(path, *line)
                )
            } else {
                format!(
                    "{} finding at {}: {title}",
                    code(severity),
                    location(path, *line)
                )
            }
        }
        Veto::AnalysisNotPassed { status } => {
            if pt {
                format!("a evidência dos analisadores está {}", code(status))
            } else {
                format!("analyzer evidence is {}", code(status))
            }
        }
        Veto::QualityGateFailed { findings } => {
            if pt {
                format!(
                    "o quality gate configurado (`policy.fail_on`) reprovou o review com {findings} achado(s)"
                )
            } else {
                format!(
                    "the configured quality gate (`policy.fail_on`) failed with {findings} finding(s)"
                )
            }
        }
        Veto::StaleApprovalNotDismissed { detail } => {
            let detail = code(detail);
            if pt {
                format!(
                    "não foi possível dispensar uma aprovação anterior do Cururu ({detail}). Ela pode continuar valendo para a proteção da branch: dispense-a manualmente antes do merge"
                )
            } else {
                format!(
                    "an earlier Cururu approval could not be dismissed ({detail}). It may still satisfy branch protection: dismiss it manually before merging"
                )
            }
        }
        Veto::ApprovalNotPermitted { detail } => {
            let detail = code(detail);
            if pt {
                format!(
                    "o GitHub recusou a aprovação ({detail}). Em GitHub Actions, habilite *Settings → Actions → General → Allow GitHub Actions to create and approve pull requests*, ou use o GitHub App do Cururu com permissão de escrita em Pull requests"
                )
            } else {
                format!(
                    "GitHub refused the approval ({detail}). In GitHub Actions, enable *Settings → Actions → General → Allow GitHub Actions to create and approve pull requests*, or use the Cururu GitHub App with Pull requests write permission"
                )
            }
        }
    }
}

/// Most files listed in the reading guide; the rest are counted.
const MAX_FOCUS_PATHS: usize = 20;

/// The changed files a human should read first, from the decision's
/// reasons, in order of first mention. Empty when nothing names a file.
pub fn human_review_paths(decision: &Decision) -> Vec<String> {
    let mut paths: Vec<String> = Vec::new();
    for veto in &decision.vetoes {
        let (Veto::BlockedPath { path, .. }
        | Veto::RuleRequiresHuman { path, .. }
        | Veto::UnparsedPath { path }
        | Veto::Unreviewable { path }
        | Veto::UnconfirmedCoverage { path }
        | Veto::TruncatedDiff { path }
        | Veto::OutsideAllowedPaths { path }
        | Veto::NotReviewed { path }
        | Veto::Finding { path, .. }) = veto
        else {
            continue;
        };
        if !paths.contains(path) {
            paths.push(path.clone());
        }
    }
    paths
}

/// Whether every file outside the reading guide is known to be reviewed
/// without a blocking finding.
fn rest_is_covered(decision: &Decision) -> bool {
    !decision.vetoes.iter().any(|veto| {
        matches!(
            veto,
            Veto::IncompleteCoverage { .. }
                | Veto::DroppedFindings { .. }
                | Veto::AnalysisNotPassed { .. }
                | Veto::QualityGateFailed { .. }
                | Veto::ReviewLimitReached { .. }
                | Veto::ReviewHistoryUnavailable { .. }
        )
    })
}

/// "Where to look" for a decision that needs a human on a PR with more
/// files than the ones it names; empty otherwise.
fn render_reading_guide(decision: &Decision, language: &str) -> String {
    let paths = human_review_paths(decision);
    // A rule names its first path; the others it matched are counted once,
    // even when several rules or reasons name the same file.
    let mut more_by_path: std::collections::BTreeMap<&str, usize> =
        std::collections::BTreeMap::new();
    let mut counted: std::collections::BTreeSet<&str> = paths.iter().map(String::as_str).collect();
    for veto in &decision.vetoes {
        if let Veto::RuleRequiresHuman {
            path,
            paths: matched,
            ..
        } = veto
        {
            for other in matched {
                if counted.insert(other.as_str()) {
                    *more_by_path.entry(path.as_str()).or_default() += 1;
                }
            }
        }
    }
    let focus = counted.len();
    if paths.is_empty() || decision.changed_files <= focus {
        return String::new();
    }
    let pt = portuguese(language);
    let mut out = format!(
        "\n#### {}\n\n",
        if pt {
            format!(
                "Onde focar: {} de {} arquivos",
                focus, decision.changed_files
            )
        } else {
            format!(
                "Where to look: {} of {} files",
                focus, decision.changed_files
            )
        }
    );
    for path in paths.iter().take(MAX_FOCUS_PATHS) {
        match more_by_path.get(path.as_str()) {
            Some(more) if *more > 0 => {
                let _ = writeln!(out, "- {} (+{more})", code(path));
            }
            _ => {
                let _ = writeln!(out, "- {}", code(path));
            }
        }
    }
    if paths.len() > MAX_FOCUS_PATHS {
        let more = paths.len() - MAX_FOCUS_PATHS;
        let _ = writeln!(
            out,
            "- {}",
            if pt {
                format!("e mais {more}")
            } else {
                format!("and {more} more")
            }
        );
    }
    if rest_is_covered(decision) {
        // The source and destination of a rename are two paths but one
        // changed file, so `focus` can overcount: the rest only undercounts.
        let rest = decision.changed_files.saturating_sub(focus);
        let _ = writeln!(
            out,
            "\n{}",
            if pt {
                format!(
                    "Os outros {rest} arquivo(s) foram revisados pelo Cururu sem achado bloqueante. O Cururu pode errar: leia-os se o risco do PR pedir."
                )
            } else {
                format!(
                    "The other {rest} file(s) were reviewed by Cururu without a blocking finding. Cururu can miss things: read them if the PR's risk calls for it."
                )
            }
        );
    }
    out
}

/// A decision that needs a human for `veto`, made without a review.
pub fn needs_human_without_review(config: &AppConfig, head: &str, veto: Veto) -> Decision {
    Decision {
        approved: false,
        would_approve: false,
        observe: config.auto_approval.mode == crate::config::AutoApprovalMode::Observe,
        head_sha: head.into(),
        changed_files: 0,
        changed_lines: 0,
        vetoes: vec![veto],
        carried_from: None,
        rereviewed_files: 0,
        carried_files: 0,
    }
}

/// Report a decision made without a review in the triage check.
pub async fn report_without_review(
    source_control: &dyn crate::scm::ScmProvider,
    decision: &Decision,
    language: &str,
) {
    report_check(source_control, decision, language).await;
}

/// Markdown section explaining the decision, in the configured language.
pub fn render_section(decision: &Decision, language: &str) -> String {
    let mut out = render_decision(decision, language);
    if let Some(since) = &decision.carried_from
        && decision.rereviewed_files > 0
    {
        let since = code(since.get(..12).unwrap_or(since));
        let (sent, kept) = (decision.rereviewed_files, decision.carried_files);
        let _ = writeln!(
            out,
            "\n{}",
            if portuguese(language) {
                format!(
                    "Review de verificação: {sent} arquivo(s) com patch alterado foram revisados de novo; {kept} arquivo(s) com o mesmo patch do review verificado em {since} foram reaproveitados (eles não tinham achado bloqueante). As regras foram avaliadas sobre o PR inteiro neste commit. Comente `/cururu review --full` para um review completo."
                )
            } else {
                format!(
                    "Verification re-review: {sent} file(s) whose patch changed were reviewed again; {kept} file(s) with the same patch as in the verified review at {since} were carried over (they had no blocking finding). The rules were evaluated on the whole PR at this commit. Comment `/cururu review --full` for a complete review."
                )
            }
        );
    } else if let Some(since) = &decision.carried_from {
        let since = code(since.get(..12).unwrap_or(since));
        let _ = writeln!(
            out,
            "\n{}",
            if portuguese(language) {
                format!(
                    "Nenhum patch de arquivo mudou desde o review verificado em {since} (por exemplo, só a branch base foi incorporada): o resultado dele foi reaproveitado sem chamar o modelo, e as regras foram avaliadas de novo neste commit. O código novo que veio da base não foi revisado junto com o PR: só os checks de CI obrigatórios conferem essa combinação."
                )
            } else {
                format!(
                    "No file's patch changed since the verified review at {since} (for example, only the base branch was merged): its result was carried over without a model call, and the rules were evaluated again at this commit. New code from the base was not reviewed together with the PR: only required CI checks verify that combination."
                )
            }
        );
    }
    out
}

/// The section in observe mode: what the policy would decide.
fn render_observed(decision: &Decision, language: &str) -> String {
    let pt = portuguese(language);
    let mut out = String::new();
    let _ = writeln!(
        out,
        "### {}\n",
        match (pt, decision.would_approve) {
            (true, true) => "🔭 Modo observação: o Cururu aprovaria",
            (true, false) => "🔭 Modo observação: precisaria de review humano",
            (false, true) => "🔭 Observe mode: Cururu would approve",
            (false, false) => "🔭 Observe mode: would need human review",
        }
    );
    let _ = writeln!(
        out,
        "{}\n",
        if pt {
            "A política de auto-aprovação está em `mode = \"observe\"`: ela registra a decisão, mas nada é aprovado. Compare com a decisão das pessoas revisoras antes de mudar para `enforce`."
        } else {
            "The auto-approval policy runs with `mode = \"observe\"`: it records its decision but approves nothing. Compare it with your reviewers' decisions before switching to `enforce`."
        }
    );
    if decision.would_approve {
        let _ = writeln!(
            out,
            "{}",
            if pt {
                format!(
                    "Todas as regras passariam: {} arquivos e {} linhas alterados.",
                    decision.changed_files, decision.changed_lines
                )
            } else {
                format!(
                    "Every rule would pass: {} changed files and {} changed lines.",
                    decision.changed_files, decision.changed_lines
                )
            }
        );
    } else {
        let _ = writeln!(
            out,
            "{}\n",
            if pt {
                "A auto-aprovação não se aplicaria porque:"
            } else {
                "Auto-approval would not apply because:"
            }
        );
        for veto in &decision.vetoes {
            let _ = writeln!(out, "- {}", describe(veto, language));
        }
        out.push_str(&render_reading_guide(decision, language));
    }
    out
}

fn render_decision(decision: &Decision, language: &str) -> String {
    let pt = portuguese(language);
    let mut out = String::new();
    if decision.observe {
        return render_observed(decision, language);
    }
    if decision.approved {
        let _ = writeln!(
            out,
            "### {}\n",
            if pt {
                "✅ Auto-aprovado"
            } else {
                "✅ Auto-approved"
            }
        );
        let _ = writeln!(
            out,
            "{}",
            if pt {
                format!(
                    "Todas as regras de auto-aprovação passaram: {} arquivos e {} linhas alterados, caminhos permitidos, nenhum caminho protegido e nenhum achado bloqueante.",
                    decision.changed_files, decision.changed_lines
                )
            } else {
                format!(
                    "Every auto-approval rule passed: {} changed files and {} changed lines, allowed paths only, no protected path and no blocking finding.",
                    decision.changed_files, decision.changed_lines
                )
            }
        );
    } else {
        let _ = writeln!(
            out,
            "### {}\n",
            if pt {
                "👀 Precisa de review humano"
            } else {
                "👀 Needs human review"
            }
        );
        let _ = writeln!(
            out,
            "{}\n",
            if pt {
                "A auto-aprovação não se aplica porque:"
            } else {
                "Auto-approval does not apply because:"
            }
        );
        for veto in &decision.vetoes {
            let _ = writeln!(out, "- {}", describe(veto, language));
        }
        out.push_str(&render_reading_guide(decision, language));
    }
    out
}

/// A short PR notice for a change request that needs human review. It names
/// the reasons only; findings themselves are published after approval.
pub fn render_notice(decision: &Decision, language: &str) -> String {
    let pt = portuguese(language);
    let mut out = format!(
        "{NOTICE_MARKER}\n<!-- cururu:auto-approval:head={} -->\n",
        decision.head_sha
    );
    out.push_str(&render_section(decision, language));
    let _ = write!(
        out,
        "\n{}\n",
        if pt {
            format!(
                "Revisado no commit `{}`. Isto não é uma aprovação nem uma reprovação; uma pessoa revisora precisa avaliar o PR.",
                decision.head_sha
            )
        } else {
            format!(
                "Reviewed at commit `{}`. This is neither an approval nor a rejection; a human reviewer needs to evaluate the PR.",
                decision.head_sha
            )
        }
    );
    out
}

/// Body of the approval review, bound to the reviewed head.
pub fn render_approval(decision: &Decision, language: &str) -> String {
    format!(
        "<!-- cururu:auto-approval:approved head={} -->\n{}",
        decision.head_sha,
        render_section(decision, language)
    )
}

/// How the hosted flow continues after triage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// The policy is not enabled; the regular flow applies.
    Disabled,
    /// Approved at the reviewed head; publish the review directly.
    Approved,
    /// A human must review; the regular approval-gated flow applies.
    NeedsHuman,
}

/// Revoke every Cururu auto-approval for this change request once the decision
/// needs a human. A failed revocation is recorded as a veto, so the published
/// notice says the approval may still satisfy branch protection.
async fn revoke_for_human(source_control: &dyn crate::scm::ScmProvider, decision: &mut Decision) {
    match source_control.revoke_auto_approvals().await {
        Ok(0) => {}
        Ok(count) => {
            tracing::info!(count, "revoked Cururu auto-approvals for this head");
        }
        Err(error) => {
            tracing::warn!(%error, "could not revoke the Cururu auto-approval for this head");
            decision.veto(Veto::StaleApprovalNotDismissed {
                detail: error.to_string().chars().take(300).collect(),
            });
        }
    }
}

/// Run the auto-approval policy for a completed review, approving or posting
/// the "needs human review" notice. Approval happens before anything else is
/// published, so the summary always reflects whether it actually succeeded.
pub async fn decide(
    config: &AppConfig,
    source_control: &dyn crate::scm::ScmProvider,
    output: &mut ReviewOutput,
) -> anyhow::Result<Route> {
    if !config.auto_approval.enabled {
        return Ok(Route::Disabled);
    }
    let dismissal_error = match source_control
        .dismiss_stale_auto_approvals(&output.head_sha)
        .await
    {
        Ok(0) => None,
        Ok(count) => {
            tracing::info!(count, "dismissed stale Cururu auto-approvals");
            None
        }
        Err(error) => {
            tracing::warn!(%error, "could not dismiss stale Cururu auto-approvals");
            Some(error.to_string())
        }
    };
    attach(config, output)?;
    if let (Some(detail), Some(decision)) = (dismissal_error, output.auto_approval.as_mut()) {
        // An earlier approval may still satisfy branch protection; never add
        // another one and ask a human to dismiss it.
        decision.veto(Veto::StaleApprovalNotDismissed {
            detail: detail.chars().take(300).collect(),
        });
    }
    let language = output.language.clone();
    let head = output.head_sha.clone();
    let decision = output
        .auto_approval
        .as_mut()
        .expect("decision attached when enabled");
    if !decision.approved {
        // `dismiss_stale_auto_approvals` deliberately keeps the approval for
        // this head. Re-evaluating it to needs_human (a changed policy or a
        // new blocking finding) must not leave that approval active.
        revoke_for_human(source_control, decision).await;
    }
    if decision.approved {
        crate::review::ensure_review_head_unchanged(
            &head,
            &source_control.fetch_head_sha().await?,
        )?;
        let outcome = match source_control
            .approve_change_request(&head, &render_approval(decision, &language))
            .await
        {
            Ok(outcome) => outcome,
            Err(error) => {
                // The approval may have been recorded even though the response
                // was lost; never leave it active without a published review.
                return Err(match source_control.revoke_auto_approvals().await {
                    Ok(_) => error.context(
                        "the approval outcome is unknown; Cururu revoked any auto-approval and a human review is required",
                    ),
                    Err(revoke) => error.context(format!(
                        "the approval outcome is unknown and revoking it failed ({revoke}); dismiss any Cururu approval manually"
                    )),
                });
            }
        };
        match outcome {
            // The success check is reported by `publish_approved`, once the
            // review is actually published.
            crate::scm::ApprovalOutcome::Approved => return Ok(Route::Approved),
            crate::scm::ApprovalOutcome::NotPermitted(detail) => {
                decision.refuse(&detail);
                // The new approval was refused after the "approved" branch
                // started, so the earlier check above did not run. An approval
                // for this head that `dismiss_stale_auto_approvals` kept must
                // not stay active while a human is asked to review.
                revoke_for_human(source_control, decision).await;
            }
        }
    }
    if let Err(error) = source_control
        .upsert_auto_approval_notice(&render_notice(decision, &language))
        .await
    {
        tracing::warn!(%error, "could not post the needs-human-review notice");
    }
    report_check(source_control, decision, &language).await;
    Ok(Route::NeedsHuman)
}

/// Publish an auto-approved review, then report the successful triage. If
/// anything fails, the approval is revoked so a PR is never left approved
/// without its published review, and the triage check says so.
pub async fn publish_approved(
    candidate: &crate::hosted_publication::HostedCandidate,
    source_control: &dyn crate::scm::ScmProvider,
    output: &ReviewOutput,
) -> anyhow::Result<()> {
    let decision = output
        .auto_approval
        .as_ref()
        .context("auto-approval decision is missing")?;
    let published = async {
        crate::review::ensure_review_head_unchanged(
            &candidate.head_sha,
            &source_control.fetch_head_sha().await?,
        )?;
        crate::hosted_publication::publish_candidate(candidate, source_control, None).await
    };
    let Err(error) = published.await else {
        crate::hosted_publication::record_published(
            candidate,
            source_control,
            "Published after Cururu's auto-approval.",
        )
        .await;
        report_check(source_control, decision, &output.language).await;
        return Ok(());
    };
    let revoked = source_control.revoke_auto_approvals().await;
    let mut failed = decision.clone();
    match &revoked {
        Ok(_) => failed.refuse("the review could not be published; the approval was revoked"),
        Err(revoke) => failed.refuse(&format!(
            "the review could not be published and revoking the approval failed ({revoke}); the approval may still satisfy branch protection, so dismiss it manually"
        )),
    }
    report_check(source_control, &failed, &output.language).await;
    match revoked {
        Ok(_) => Err(error.context(
            "publishing the auto-approved review failed; Cururu revoked its approval and a human review is required",
        )),
        Err(revoke) => Err(error.context(format!(
            "publishing the auto-approved review failed and revoking the approval also failed ({revoke}); dismiss the Cururu approval manually"
        ))),
    }
}

async fn report_check(
    source_control: &dyn crate::scm::ScmProvider,
    decision: &Decision,
    language: &str,
) {
    let (conclusion, title) = match (decision.approved, decision.observe, decision.would_approve) {
        (true, _, _) => ("success", "Auto-approved"),
        (false, true, true) => ("neutral", "Observe mode: would approve"),
        (false, true, false) => ("neutral", "Observe mode: would need human review"),
        (false, false, _) => ("neutral", "Needs human review"),
    };
    if let Err(error) = source_control
        .create_status_check(
            TRIAGE_CHECK_NAME,
            &decision.head_sha,
            conclusion,
            title,
            &render_section(decision, language),
        )
        .await
    {
        tracing::warn!(%error, "could not report the Cururu triage check");
    }
}

#[derive(Serialize)]
struct OutputReason<'a> {
    #[serde(flatten)]
    veto: &'a Veto,
    message: String,
}

/// JSON for the `auto_approval_reasons` workflow output.
pub fn reasons_json(decision: &Decision, language: &str) -> String {
    let mut reasons: Vec<serde_json::Value> = decision
        .vetoes
        .iter()
        .filter_map(|veto| {
            serde_json::to_value(OutputReason {
                veto,
                message: describe(veto, language),
            })
            .ok()
        })
        .collect();
    if decision.observe {
        // Observe mode approves nothing: say so, so a notification can tell
        // "would approve" from "needs a human".
        reasons.push(serde_json::json!({
            "code": "observe_mode",
            "message": if portuguese(language) {
                "a auto-aprovação está em modo observação e não aprova"
            } else {
                "auto-approval runs in observe mode and does not approve"
            },
        }));
    }
    serde_json::to_string(&reasons).unwrap_or_else(|_| "[]".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{ReviewFinding, ReviewResult};

    fn file(new_path: &str, old: &str, added: usize) -> crate::diff::ChangedFile {
        let mut body = format!(
            "diff --git a/{old} b/{new_path}\n--- a/{old}\n+++ b/{new_path}\n@@ -1 +1 @@\n"
        );
        for _ in 0..added {
            body.push_str("+line\n");
        }
        crate::diff::ChangedFile {
            path: new_path.into(),
            patch: body,
            right_lines: vec![1],
        }
    }

    fn output(files: Vec<crate::diff::ChangedFile>, findings: Vec<ReviewFinding>) -> ReviewOutput {
        ReviewOutput {
            review: ReviewResult {
                model: "m".into(),
                files_reviewed: files.len(),
                summary: "s".into(),
                findings,
            },
            usage: None,
            context_files: vec![],
            model: "m".into(),
            show_usage: false,
            show_cost: false,
            logo_url: None,
            changed_files: files,
            head_sha: "head".into(),
            analysis: crate::analysis::AnalysisReport {
                status: "disabled".into(),
                tools: vec![],
                findings: vec![],
            },
            evaluation: None,
            run_id: "run".into(),
            pr_usage: None,
            ignored_paths: vec![],
            unreviewable_paths: vec![],
            truncated_paths: vec![],
            unconfirmed_paths: vec![],
            dropped_findings: 0,
            auto_approval: None,
            language: "en".into(),
            reviewed_files: None,
            incremental: None,
            model_choice: None,
            reasoning_effort: None,
            critical_review: None,
            strategy: None,
        }
    }

    fn finding(severity: &str) -> ReviewFinding {
        ReviewFinding {
            severity: severity.into(),
            path: "docs/a.md".into(),
            line: Some(2),
            title: "Typo".into(),
            message: "m".into(),
            suggestion: "s".into(),
            confidence: 0.9,
            suggested_change: None,
            source: None,
            rule: None,
        }
    }

    fn policy() -> AutoApprovalConfig {
        AutoApprovalConfig {
            enabled: true,
            mode: crate::config::AutoApprovalMode::Enforce,
            allowed_paths: vec!["docs/**".into(), "**/*.md".into()],
            blocked_paths: vec!["**/payments/**".into()],
            max_changed_files: 3,
            max_changed_lines: 10,
            block_on: Severity::Low,
            rereview: crate::config::Rereview::Full,
            full_review_every: 5,
            rules: Vec::new(),
        }
    }

    #[test]
    fn simple_docs_change_without_findings_is_approved() {
        let decision = evaluate(
            &policy(),
            false,
            &output(vec![file("docs/a.md", "docs/a.md", 2)], vec![]),
        )
        .unwrap();
        assert!(decision.approved, "{decision:?}");
        assert_eq!(decision.status(), "approved");
        assert_eq!((decision.changed_files, decision.changed_lines), (1, 2));
    }

    #[test]
    fn per_path_rules_require_humans_and_set_thresholds_strictest_first() {
        let rule = |purpose: &str, paths: &[&str], approve: bool, block_on: Option<Severity>| {
            crate::config::AutoApprovalRule {
                purpose: purpose.into(),
                paths: paths.iter().map(|path| (*path).to_owned()).collect(),
                approve,
                block_on,
            }
        };
        let mut policy = policy();
        policy.allowed_paths = Vec::new();
        policy.max_changed_files = 100;
        policy.max_changed_lines = 1000;
        policy.rules = vec![
            rule("Auth needs a person", &["src/auth/**"], false, None),
            // Docs: only medium or worse blocks; a stricter rule wins.
            rule("", &["docs/**"], true, Some(Severity::Medium)),
            rule("", &["docs/security/**"], true, Some(Severity::Low)),
        ];
        let mut many: Vec<_> = (0..3)
            .map(|index| {
                file(
                    &format!("src/auth/m{index}.rs"),
                    &format!("src/auth/m{index}.rs"),
                    1,
                )
            })
            .collect();
        many.push(file("docs/a.md", "docs/a.md", 1));
        let decision = evaluate(&policy, false, &output(many, vec![finding("low")])).unwrap();
        // One reason per rule, however many files match it; the low finding
        // in docs does not block.
        assert_eq!(
            decision.vetoes,
            [Veto::RuleRequiresHuman {
                purpose: "Auth needs a person".into(),
                path: "src/auth/m0.rs".into(),
                count: 3,
                paths: vec![
                    "src/auth/m0.rs".into(),
                    "src/auth/m1.rs".into(),
                    "src/auth/m2.rs".into()
                ],
            }]
        );
        assert!(describe(&decision.vetoes[0], "en").contains("and 2 more file(s)"));

        let docs = || vec![file("docs/security/a.md", "docs/security/a.md", 1)];
        let mut low = finding("low");
        low.path = "docs/security/a.md".into();
        let decision = evaluate(&policy, false, &output(docs(), vec![low])).unwrap();
        assert!(
            !decision.approved,
            "the stricter docs/security rule blocks low"
        );
        let decision = evaluate(
            &policy,
            false,
            &output(
                vec![file("docs/a.md", "docs/a.md", 1)],
                vec![finding("medium")],
            ),
        )
        .unwrap();
        assert!(
            !decision.approved,
            "medium still blocks under the docs rule"
        );
    }

    #[test]
    fn the_fingerprint_follows_the_findings_policy_and_analyzers() {
        let mut config = AppConfig::from_local_env().unwrap();
        config.auto_approval.enabled = true;
        let base = policy_fingerprint(&config);
        config.review.policy.incremental = cururu_engine::review_policy::Incremental::ChangedFiles;
        config.auto_approval.rereview = crate::config::Rereview::ChangedFiles;
        config.auto_approval.full_review_every = 9;
        config.auto_approval.mode = crate::config::AutoApprovalMode::Observe;
        assert_eq!(
            policy_fingerprint(&config),
            base,
            "how pushes are re-reviewed"
        );
        let mut stricter = config.clone();
        stricter.review.policy.minimum_confidence += 0.1;
        assert_ne!(policy_fingerprint(&stricter), base);
        let mut analyzers = config;
        analyzers.analysis.max_findings += 1;
        assert_ne!(policy_fingerprint(&analyzers), base);
    }

    #[test]
    fn verified_state_leaves_out_files_blocking_approval_or_the_gate() {
        let mut config = AppConfig::from_local_env().unwrap();
        config.auto_approval = policy();
        config.auto_approval.rules = vec![crate::config::AutoApprovalRule {
            purpose: String::new(),
            paths: vec!["docs/**".into()],
            approve: true,
            block_on: Some(Severity::Medium),
        }];
        let low = finding("low");
        assert_eq!(
            blocking_paths(&config, [&low]).unwrap(),
            Vec::<String>::new()
        );
        config.review.policy.fail_on = cururu_core::FailOn::Low;
        assert_eq!(blocking_paths(&config, [&low]).unwrap(), ["docs/a.md"]);
    }

    #[test]
    fn reading_guide_names_the_files_to_read_and_counts_the_rest() {
        let config = AppConfig::from_local_env().unwrap();
        let finding_at = |path: &str| Veto::Finding {
            severity: "high".into(),
            path: path.into(),
            line: Some(3),
            title: "t".into(),
        };
        let mut decision = needs_human_without_review(&config, "h", finding_at("src/a.rs"));
        decision.vetoes.push(finding_at("src/a.rs"));
        let auth = |purpose: &str| Veto::RuleRequiresHuman {
            purpose: purpose.into(),
            path: "src/auth/x.rs".into(),
            count: 3,
            paths: vec![
                "src/auth/x.rs".into(),
                "src/auth/y.rs".into(),
                "src/auth/z.rs".into(),
            ],
        };
        decision.vetoes.push(auth("Auth"));
        // A second rule over the same files does not count them again.
        decision.vetoes.push(auth("Security"));
        decision.changed_files = 60;
        assert_eq!(human_review_paths(&decision), ["src/a.rs", "src/auth/x.rs"]);
        let guide = render_reading_guide(&decision, "en");
        assert!(guide.contains("Where to look: 4 of 60 files"), "{guide}");
        assert!(guide.contains("`src/auth/x.rs` (+2)"), "{guide}");
        assert!(
            guide.contains("The other 56 file(s) were reviewed"),
            "{guide}"
        );
        assert!(render_section(&decision, "pt-BR").contains("Onde focar: 4 de 60 arquivos"));

        // A failed gate does not name its files: no claim about the others.
        let mut gate = decision.clone();
        gate.vetoes.push(Veto::QualityGateFailed { findings: 1 });
        assert!(!render_reading_guide(&gate, "en").contains("The other"));
        // Unknown coverage: no claim about the other files.
        decision.vetoes.push(Veto::DroppedFindings { count: 1 });
        assert!(!render_reading_guide(&decision, "en").contains("The other"));
        // Every changed file is named already: no guide.
        decision.changed_files = 4;
        assert_eq!(render_reading_guide(&decision, "en"), "");
    }

    #[test]
    fn every_reason_code_is_documented_as_an_output_value() {
        let path = || String::from("p");
        let every = [
            Veto::BlockedPath {
                path: path(),
                pattern: path(),
            },
            Veto::RuleRequiresHuman {
                purpose: path(),
                path: path(),
                count: 1,
                paths: vec![path()],
            },
            Veto::UnparsedPath { path: path() },
            Veto::Unreviewable { path: path() },
            Veto::UnconfirmedCoverage { path: path() },
            Veto::TruncatedDiff { path: path() },
            Veto::DroppedFindings { count: 1 },
            Veto::OutsideAllowedPaths { path: path() },
            Veto::NotReviewed { path: path() },
            Veto::TooManyFiles { count: 1, max: 1 },
            Veto::TooManyLines { count: 1, max: 1 },
            Veto::IncompleteCoverage {
                reviewed: 1,
                changed: 1,
            },
            Veto::Finding {
                severity: path(),
                path: path(),
                line: None,
                title: path(),
            },
            Veto::AnalysisNotPassed { status: path() },
            Veto::ApprovalNotPermitted { detail: path() },
            Veto::StaleApprovalNotDismissed { detail: path() },
            Veto::QualityGateFailed { findings: 1 },
            Veto::ReviewLimitReached { count: 1, max: 1 },
            Veto::ReviewHistoryUnavailable { detail: path() },
        ];
        // A new variant must be added above (the match fails to compile
        // otherwise) and to the documented list.
        for veto in &every {
            match veto {
                Veto::BlockedPath { .. }
                | Veto::RuleRequiresHuman { .. }
                | Veto::UnparsedPath { .. }
                | Veto::Unreviewable { .. }
                | Veto::UnconfirmedCoverage { .. }
                | Veto::TruncatedDiff { .. }
                | Veto::DroppedFindings { .. }
                | Veto::OutsideAllowedPaths { .. }
                | Veto::NotReviewed { .. }
                | Veto::TooManyFiles { .. }
                | Veto::TooManyLines { .. }
                | Veto::IncompleteCoverage { .. }
                | Veto::Finding { .. }
                | Veto::AnalysisNotPassed { .. }
                | Veto::ApprovalNotPermitted { .. }
                | Veto::StaleApprovalNotDismissed { .. }
                | Veto::QualityGateFailed { .. }
                | Veto::ReviewLimitReached { .. }
                | Veto::ReviewHistoryUnavailable { .. } => {}
            }
        }
        let docs = include_str!("../docs/auto-approval.md");
        let mut codes: Vec<String> = every
            .iter()
            .map(|veto| {
                serde_json::to_value(veto).unwrap()["code"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect();
        codes.push("observe_mode".into());
        for code in codes {
            assert!(
                docs.contains(&format!("`{code}`")),
                "{code} is not documented"
            );
        }
        // In observe mode `auto_approval` is needs_human on every PR, so a
        // notification example on it would message the channel for all PRs.
        assert!(
            !docs.contains("outputs.auto_approval == 'needs_human'"),
            "notification examples must test auto_approval_verdict"
        );
    }

    #[test]
    fn sensitive_paths_including_rename_sources_require_humans() {
        let decision = evaluate(
            &policy(),
            false,
            &output(
                vec![file("docs/moved.md", "src/payments/fees.rs", 1)],
                vec![],
            ),
        )
        .unwrap();
        assert!(!decision.approved);
        assert!(decision.vetoes.contains(&Veto::BlockedPath {
            path: "src/payments/fees.rs".into(),
            pattern: "**/payments/**".into()
        }));
        assert!(decision.vetoes.contains(&Veto::OutsideAllowedPaths {
            path: "src/payments/fees.rs".into()
        }));
    }

    #[test]
    fn ambiguous_or_quoted_paths_and_plus_prefixed_lines_are_handled() {
        // A header whose old path contains " b/" is ambiguous; the rename lines are not.
        let renamed = file("docs/new.md", "src/payments/a b/c.rs", 1);
        let decision = evaluate(&policy(), false, &output(vec![renamed], vec![])).unwrap();
        assert!(decision.vetoes.iter().any(|veto| matches!(veto, Veto::BlockedPath { path, .. } if path == "src/payments/a b/c.rs")), "{decision:?}");

        let mut quoted = file("docs/new.md", "docs/new.md", 1);
        quoted.patch = quoted
            .patch
            .replace("--- a/docs/new.md", "--- \"a/src/payments/\\303\\247.rs\"");
        let decision = evaluate(&policy(), false, &output(vec![quoted], vec![])).unwrap();
        assert!(decision.vetoes.contains(&Veto::UnparsedPath {
            path: "docs/new.md".into()
        }));

        let mut counted = file("docs/a.md", "docs/a.md", 0);
        counted.patch.push_str("+++i;\n---j;\n+x\n");
        assert_eq!(changed_line_count(&counted), 3);
    }

    #[test]
    fn quoted_file_headers_fail_review_preparation() {
        let mut config = AppConfig::from_local_env().unwrap();
        config.review.chunk_bytes = 10_000;
        config.review.max_diff_bytes = 10_000;
        let raw = "diff --git a/docs/a.md b/docs/a.md\n@@ -1 +1 @@\n-a\n+b\ndiff --git \"a/src/payments/\\303\\247.rs\" \"b/src/payments/\\303\\247.rs\"\n@@ -1 +1 @@\n-a\n+b\n";
        let error = crate::review_input::prepare(&config, raw, "head".into(), "pr").unwrap_err();
        assert!(
            error.to_string().contains("malformed file headers"),
            "{error}"
        );
    }

    #[test]
    fn analyzer_findings_block_even_when_filtered_from_the_review() {
        let mut out = output(vec![file("docs/a.md", "docs/a.md", 1)], vec![]);
        out.analysis.status = "passed".into();
        out.analysis.findings = vec![finding("medium")];
        let decision = evaluate(&policy(), true, &out).unwrap();
        assert!(!decision.approved);
        // The same finding in both lists is reported once.
        out.review.findings = vec![finding("medium")];
        let decision = evaluate(&policy(), true, &out).unwrap();
        assert_eq!(decision.vetoes.len(), 1, "{decision:?}");
    }

    #[test]
    fn model_text_is_rendered_literally() {
        let mut hostile = finding("high");
        hostile.title = "<img src=x> [click](https://evil) @everyone `x`".into();
        let decision = evaluate(
            &policy(),
            false,
            &output(vec![file("docs/a.md", "docs/a.md", 1)], vec![hostile]),
        )
        .unwrap();
        let text = render_section(&decision, "en");
        assert!(
            text.contains("`<img src=x> [click](https://evil) @everyone 'x'`"),
            "{text}"
        );
    }

    #[test]
    fn a_failing_quality_gate_blocks_auto_approval() {
        let mut config = AppConfig::from_local_env().unwrap();
        config.auto_approval = policy();
        config.auto_approval.block_on = Severity::Critical;
        config.review.policy.fail_on = crate::config::FailOn::Low;
        let mut out = output(
            vec![file("docs/a.md", "docs/a.md", 1)],
            vec![finding("low")],
        );
        attach(&config, &mut out).unwrap();
        let decision = out.auto_approval.unwrap();
        assert!(!decision.approved);
        assert_eq!(
            decision.vetoes,
            vec![Veto::QualityGateFailed { findings: 1 }]
        );
        config.review.policy.fail_on = crate::config::FailOn::Off;
        let mut out = output(
            vec![file("docs/a.md", "docs/a.md", 1)],
            vec![finding("low")],
        );
        attach(&config, &mut out).unwrap();
        assert!(out.auto_approval.unwrap().approved);
    }

    #[test]
    fn any_finding_at_or_above_threshold_blocks_and_unknown_severity_fails_closed() {
        let low = evaluate(
            &policy(),
            false,
            &output(
                vec![file("docs/a.md", "docs/a.md", 1)],
                vec![finding("low")],
            ),
        )
        .unwrap();
        assert!(!low.approved);
        let mut tolerant = policy();
        tolerant.block_on = Severity::High;
        assert!(
            evaluate(
                &tolerant,
                false,
                &output(
                    vec![file("docs/a.md", "docs/a.md", 1)],
                    vec![finding("low")]
                )
            )
            .unwrap()
            .approved
        );
        assert!(
            !evaluate(
                &tolerant,
                false,
                &output(
                    vec![file("docs/a.md", "docs/a.md", 1)],
                    vec![finding("critical")]
                )
            )
            .unwrap()
            .approved
        );
        assert!(
            !evaluate(
                &tolerant,
                false,
                &output(
                    vec![file("docs/a.md", "docs/a.md", 1)],
                    vec![finding("bogus")]
                )
            )
            .unwrap()
            .approved
        );
    }

    #[test]
    fn size_coverage_ignored_files_and_analysis_fail_closed() {
        let files = (0..4)
            .map(|n| file(&format!("docs/{n}.md"), &format!("docs/{n}.md"), 3))
            .collect();
        let mut out = output(files, vec![]);
        out.review.files_reviewed = 2;
        out.ignored_paths = vec!["Cargo.lock".into()];
        out.unreviewable_paths = vec!["logo.png".into()];
        out.truncated_paths = vec!["data/blob.json".into()];
        out.dropped_findings = 1;
        out.analysis.status = "failed".into();
        let decision = evaluate(&policy(), true, &out).unwrap();
        let codes: Vec<String> = decision
            .vetoes
            .iter()
            .map(|veto| {
                serde_json::to_value(veto).unwrap()["code"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        for expected in [
            "unreviewable",
            "truncated_diff",
            "dropped_findings",
            "not_reviewed",
            "too_many_files",
            "too_many_lines",
            "incomplete_coverage",
            "analysis_not_passed",
        ] {
            assert!(
                codes.contains(&expected.to_string()),
                "{expected}: {codes:?}"
            );
        }
        // Disabled analysis is not a veto.
        let mut clean = output(vec![file("docs/a.md", "docs/a.md", 1)], vec![]);
        clean.analysis.status = "disabled".into();
        assert!(evaluate(&policy(), false, &clean).unwrap().approved);
    }

    #[derive(Default)]
    struct ApprovalScm {
        calls: std::sync::Mutex<Vec<&'static str>>,
        notices: std::sync::Mutex<Vec<String>>,
        revoke_fails: bool,
    }

    impl ApprovalScm {
        fn record(&self, call: &'static str) {
            self.calls.lock().unwrap().push(call);
        }
        fn calls(&self) -> Vec<&'static str> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl crate::scm::ScmProvider for ApprovalScm {
        async fn fetch_head_sha(&self) -> anyhow::Result<String> {
            Ok("head".into())
        }
        async fn fetch_diff_with_limit(&self, _: usize) -> anyhow::Result<(String, bool)> {
            Ok((String::new(), false))
        }
        async fn approve_change_request(
            &self,
            head: &str,
            _: &str,
        ) -> anyhow::Result<crate::scm::ApprovalOutcome> {
            self.record("approve");
            assert_eq!(head, "head");
            Ok(crate::scm::ApprovalOutcome::NotPermitted(
                "HTTP 422: refusing to approve this pull request".into(),
            ))
        }
        async fn revoke_auto_approvals(&self) -> anyhow::Result<usize> {
            self.record("revoke");
            if self.revoke_fails {
                anyhow::bail!("synthetic revocation failure");
            }
            Ok(1)
        }
        async fn upsert_auto_approval_notice(&self, body: &str) -> anyhow::Result<()> {
            self.record("notice");
            self.notices.lock().unwrap().push(body.into());
            Ok(())
        }
        async fn create_status_check(
            &self,
            _: &str,
            _: &str,
            conclusion: &str,
            _: &str,
            _: &str,
        ) -> anyhow::Result<()> {
            self.record(if conclusion == "success" {
                "check:success"
            } else {
                "check:neutral"
            });
            Ok(())
        }
    }

    fn approvals_config() -> AppConfig {
        let mut config = AppConfig::from_local_env().unwrap();
        config.auto_approval = policy();
        config.review.language = "en-US".into();
        config
    }

    #[tokio::test]
    async fn a_refused_approval_revokes_the_approval_kept_for_the_same_head() {
        let scm = ApprovalScm::default();
        let mut out = output(vec![file("docs/a.md", "docs/a.md", 1)], vec![]);
        let route = decide(&approvals_config(), &scm, &mut out).await.unwrap();
        assert_eq!(route, Route::NeedsHuman);
        // The refusal arrives after the "approved" branch began, so the
        // earlier revocation (for an initial needs-human decision) did not run.
        assert_eq!(
            scm.calls(),
            ["approve", "revoke", "notice", "check:neutral"]
        );
        let decision = out.auto_approval.unwrap();
        assert!(!decision.approved);
        assert!(
            decision
                .vetoes
                .iter()
                .any(|veto| matches!(veto, Veto::ApprovalNotPermitted { .. }))
        );
        assert!(
            !decision
                .vetoes
                .iter()
                .any(|veto| matches!(veto, Veto::StaleApprovalNotDismissed { .. }))
        );
    }

    #[tokio::test]
    async fn a_refused_approval_names_a_failed_revocation_in_the_notice() {
        let scm = ApprovalScm {
            revoke_fails: true,
            ..ApprovalScm::default()
        };
        let mut out = output(vec![file("docs/a.md", "docs/a.md", 1)], vec![]);
        let route = decide(&approvals_config(), &scm, &mut out).await.unwrap();
        assert_eq!(route, Route::NeedsHuman);
        assert_eq!(
            scm.calls(),
            ["approve", "revoke", "notice", "check:neutral"]
        );
        let decision = out.auto_approval.unwrap();
        assert!(!decision.approved);
        assert!(
            decision
                .vetoes
                .iter()
                .any(|veto| matches!(veto, Veto::StaleApprovalNotDismissed { .. })),
            "{:?}",
            decision.vetoes
        );
        let notice = scm.notices.lock().unwrap().last().cloned().unwrap();
        assert!(
            notice.contains("may still satisfy branch protection"),
            "{notice}"
        );
    }

    #[test]
    fn explanations_are_localized_and_outputs_are_machine_readable() {
        let mut decision = evaluate(
            &policy(),
            false,
            &output(
                vec![file("src/payments/x.rs", "src/payments/x.rs", 1)],
                vec![finding("high")],
            ),
        )
        .unwrap();
        decision.refuse("HTTP 422");
        let pt = render_notice(&decision, "pt-BR");
        assert!(pt.starts_with(NOTICE_MARKER));
        assert!(pt.contains("Precisa de review humano") && pt.contains("caminho protegido"));
        assert!(pt.contains("Allow GitHub Actions to create and approve pull requests"));
        let en = render_section(&decision, "en-US");
        assert!(en.contains("Needs human review") && en.contains("protected path"));
        let reasons: serde_json::Value =
            serde_json::from_str(&reasons_json(&decision, "en")).unwrap();
        assert_eq!(reasons[0]["code"], "blocked_path");
        assert!(
            reasons[0]["message"]
                .as_str()
                .unwrap()
                .contains("protected path")
        );
        assert!(
            reasons
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["code"] == "approval_not_permitted")
        );
        let approved = evaluate(
            &policy(),
            false,
            &output(vec![file("docs/a.md", "docs/a.md", 1)], vec![]),
        )
        .unwrap();
        assert!(render_approval(&approved, "pt-BR").contains("Auto-aprovado"));
        assert!(render_approval(&approved, "en").contains("head=head"));
    }
}
