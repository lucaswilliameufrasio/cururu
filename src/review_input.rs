//! Bounded snapshots for local and hosted review entry points.
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::Context;
use cururu_core::{ChangedFile, DiffChunk, ReviewInputError};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{config::AppConfig, diff, review, scm::ScmProvider};

#[derive(Debug, Serialize)]
pub struct PreparedReview {
    pub source: &'static str,
    pub revision: String,
    pub diff_sha256: String,
    /// Hash of the full effective snapshot, including filters and chunk layout.
    pub snapshot_sha256: String,
    pub scope: &'static str,
    pub ignored_paths: Vec<String>,
    /// Binary files and submodule changes, which cannot be reviewed as text.
    /// They are left out of the review and reported, not silently dropped.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unreviewable_paths: Vec<String>,
    /// Files sent only partially because a diff line is longer than a chunk.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub truncated_paths: Vec<String>,
    pub review_instructions: &'static str,
    pub review_preferences: serde_json::Value,
    /// Non-fatal notices about the prepared input, such as skipped files,
    /// conflict markers committed in added lines or unavailable optional
    /// hosted context.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository_context: Option<cururu_core::ContextStore>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub prior_feedback: Vec<cururu_core::PriorReviewFeedback>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub analyzer_evidence: Vec<cururu_core::ReviewFinding>,
    pub files: Vec<ChangedFile>,
    pub chunks: Vec<DiffChunk>,
    #[serde(skip)]
    pub policy: crate::config::ReviewPolicy,
    /// Every changed file of the whole diff, before `review.ignore`, for
    /// `[review.model_routing]`.
    #[serde(skip)]
    pub routing_input: crate::model_routing::RoutingInput,
}

#[derive(Deserialize)]
pub struct ChunkReview {
    pub chunk_index: usize,
    pub review: cururu_core::ReviewResult,
}

/// Reject input that cannot be represented as a complete text review.
pub fn ensure_reviewable(prepared: &PreparedReview) -> anyhow::Result<()> {
    anyhow::ensure!(
        !prepared.chunks.is_empty(),
        if prepared.unreviewable_paths.is_empty() {
            "no changes available for review"
        } else if prepared.source == "codebase" {
            "no selected file could be reviewed as text: binary files, submodule changes, files larger than the remaining codebase.max_bytes, or unsafe paths were found"
        } else {
            "no file could be reviewed as text: binary files, submodule changes, oversized files or unsafe paths were found"
        }
    );
    anyhow::ensure!(
        !prepared.files.iter().any(is_unreviewable),
        "binary files and submodule changes cannot be reviewed by this adapter"
    );
    Ok(())
}

/// Whether a file patch is a binary file or a submodule change.
fn is_unreviewable(file: &ChangedFile) -> bool {
    file.patch.lines().any(|line| {
        line.starts_with("Binary files ")
            || line == "GIT binary patch"
            || line.starts_with("+Subproject commit ")
            || line.starts_with("-Subproject commit ")
    })
}

/// Attach only explicitly supplied local files; never follow paths from a manifest.
pub fn attach_local_analysis(
    prepared: &mut PreparedReview,
    sarif: &Path,
    manifest: &Path,
) -> anyhow::Result<()> {
    let manifest_raw = crate::analysis::read_bounded(manifest)?;
    let manifest: cururu_core::AnalysisManifest = serde_json::from_str(&manifest_raw)?;
    anyhow::ensure!(
        manifest.has_supported_schema_version(),
        "unsupported analysis manifest version"
    );
    anyhow::ensure!(
        manifest.commit_sha.as_deref() == Some(prepared.revision.as_str()),
        "analysis manifest must match the reviewed revision"
    );
    let sarif_raw = crate::analysis::read_bounded(sarif)?;
    let findings = cururu_engine::sarif::parse_findings(&sarif_raw, &prepared.files, 1001)?;
    anyhow::ensure!(findings.len() <= 1000, "SARIF exceeds finding limit");
    anyhow::ensure!(
        serde_json::to_vec(&findings)?.len() <= 256 * 1024,
        "SARIF findings exceed byte limit"
    );
    let mut combined = prepared.analyzer_evidence.clone();
    combined.extend(findings);
    anyhow::ensure!(
        combined.len() <= 1000 && serde_json::to_vec(&combined)?.len() <= 256 * 1024,
        "combined analyzer evidence exceeds limit"
    );
    let bytes = serde_json::to_vec(&(&prepared.snapshot_sha256, &manifest_raw, &sarif_raw))?;
    prepared.snapshot_sha256 = hex::encode(Sha256::digest(bytes));
    prepared.analyzer_evidence = combined;
    Ok(())
}

/// Assemble only a complete set of results tied to the current effective input.
pub fn assemble_review(
    prepared: &PreparedReview,
    snapshot_sha256: &str,
    reviews: Vec<ChunkReview>,
) -> anyhow::Result<cururu_core::ReviewResult> {
    assemble_review_with_unconfirmed(prepared, snapshot_sha256, reviews, &[])
}

/// Like [`assemble_review`], but chunks listed in `unconfirmed` (Cururu's own
/// calls whose coverage stayed inconsistent after a retry) skip the coverage
/// count; their findings are still validated.
pub fn assemble_review_with_unconfirmed(
    prepared: &PreparedReview,
    snapshot_sha256: &str,
    reviews: Vec<ChunkReview>,
    unconfirmed: &[usize],
) -> anyhow::Result<cururu_core::ReviewResult> {
    anyhow::ensure!(
        prepared.snapshot_sha256 == snapshot_sha256,
        "snapshot_sha256 does not match the current review input: the snapshot changed since prepare_review (diff, configuration, context or prior feedback), or the value was not copied exactly; call prepare_review again and review the new chunks"
    );
    ensure_reviewable(prepared)?;
    let mut reviews = reviews;
    // Results may arrive in any order; each chunk needs exactly one.
    reviews.sort_by_key(|item| item.chunk_index);
    let expected: Vec<usize> = prepared.chunks.iter().map(|chunk| chunk.index).collect();
    let received: Vec<usize> = reviews.iter().map(|item| item.chunk_index).collect();
    if received != expected {
        let missing: Vec<usize> = expected
            .iter()
            .copied()
            .filter(|index| !received.contains(index))
            .collect();
        let unknown: Vec<usize> = received
            .iter()
            .copied()
            .filter(|index| !expected.contains(index))
            .collect();
        let mut duplicated: Vec<usize> = received
            .windows(2)
            .filter(|pair| pair[0] == pair[1])
            .map(|pair| pair[0])
            .collect();
        duplicated.dedup();
        let mut reasons = Vec::new();
        if !missing.is_empty() {
            reasons.push(format!("missing chunk_index {missing:?}"));
        }
        if !unknown.is_empty() {
            reasons.push(format!("unknown chunk_index {unknown:?}"));
        }
        if !duplicated.is_empty() {
            reasons.push(format!("duplicated chunk_index {duplicated:?}"));
        }
        anyhow::bail!(
            "review is incomplete: expected one result for each chunk_index {expected:?}; {}",
            reasons.join("; ")
        );
    }
    let mut results = Vec::with_capacity(reviews.len());
    for (chunk, mut item) in prepared.chunks.iter().zip(reviews) {
        let checked = if unconfirmed.contains(&chunk.index) {
            validate_chunk_findings(prepared, chunk, &item.review)
        } else {
            validate_chunk_review(prepared, chunk, &item.review)
        };
        checked.with_context(|| format!("chunk_index {}", chunk.index))?;
        for finding in &mut item.review.findings {
            // A model cannot establish analyzer provenance.
            finding.source = None;
            finding.rule = None;
        }
        results.push(item.review);
    }
    // Preserve the model each chunk reported: one model is kept verbatim;
    // distinct models become "mixed" with the per-chunk detail in the
    // summary. "external-agent" is only the fallback when none informs one.
    let mut models: Vec<String> = Vec::new();
    let mut per_chunk: Vec<(usize, String)> = Vec::new();
    for (chunk, review) in prepared.chunks.iter().zip(&results) {
        let model = review.model.trim();
        if model.is_empty() {
            continue;
        }
        if !models.iter().any(|known| known == model) {
            models.push(model.to_owned());
        }
        per_chunk.push((chunk.index, model.to_owned()));
    }
    let model = match models.as_slice() {
        [] => "external-agent".to_owned(),
        [only] => only.clone(),
        _ => "mixed".to_owned(),
    };
    let candidates = cururu_core::collect_review_candidates(
        model.clone(),
        prepared.files.len(),
        results,
        prepared.analyzer_evidence.clone(),
        cururu_core::CandidateOptions {
            include_suggested_changes: prepared.policy.suggested_changes,
            synthesize: prepared.policy.synthesis,
        },
    );
    let mut result = crate::agent::apply_policy(candidates, &prepared.policy);
    result.model = model;
    if models.len() > 1 {
        let detail = per_chunk
            .iter()
            .map(|(index, model)| format!("chunk {index}: {model}"))
            .collect::<Vec<_>>()
            .join("; ");
        result.summary = format!("{} Model per chunk: {detail}.", result.summary);
    }
    Ok(result)
}

/// Validate a model result against both the full diff and its specific chunk.
pub fn validate_chunk_review(
    prepared: &PreparedReview,
    chunk: &DiffChunk,
    review: &cururu_core::ReviewResult,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        coverage_consistent(chunk, review),
        "files_reviewed is {} but the chunk has {} file(s); review every file of the chunk and report that count",
        review.files_reviewed,
        chunk.files.len()
    );
    validate_chunk_findings(prepared, chunk, review)
}

/// Whether the model's self-reported file count matches the chunk.
pub const fn coverage_consistent(chunk: &DiffChunk, review: &cururu_core::ReviewResult) -> bool {
    review.files_reviewed == chunk.files.len()
}

/// One chunk reviewed by Cururu's own model call.
pub struct CheckedChunk {
    pub result: cururu_engine::ChunkResult,
    /// False when the model kept reporting a file count that does not match
    /// the chunk; its findings are valid but its coverage is not confirmed.
    pub coverage_confirmed: bool,
    /// Findings left out because the model kept placing them on lines
    /// outside the diff, where they cannot be published.
    pub dropped_findings: usize,
}

/// Review chunks with Cururu's own agent. A chunk whose findings are invalid
/// or whose reported coverage is inconsistent is requested once more. Invalid
/// findings stay fatal; a coverage count that stays inconsistent is accepted
/// as unconfirmed coverage, so one miscounted chunk does not discard the
/// whole review. External agents (MCP) keep the strict check. Findings that
/// repeat a decision recorded in `prior_feedback` (a resolved thread with a
/// human reply on unchanged code) are dropped.
pub async fn review_chunks_checked(
    agent: &dyn cururu_engine::ReviewAgent,
    prepared: &PreparedReview,
    chunks: &[DiffChunk],
    prior_feedback: &[cururu_core::PriorReviewFeedback],
) -> anyhow::Result<Vec<CheckedChunk>> {
    let mut checked = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        let mut result = review_chunk_or_retry_cut_off(agent, chunk).await?;
        let valid = |result: &cururu_engine::ChunkResult| {
            validate_chunk_findings(prepared, chunk, &result.review).is_ok()
                && coverage_consistent(chunk, &result.review)
        };
        if !valid(&result) {
            tracing::warn!(
                chunk = chunk.index,
                "chunk review was invalid or inconsistent; retrying once"
            );
            let first = result;
            let retried = review_chunk_or_retry_cut_off(agent, chunk).await?;
            // The provider billed both calls, so the chunk reports their sum;
            // if either response lacks metrics the usage stays incomplete.
            let usage = cururu_engine::merge_usage(&[first, retried.clone()]);
            result = cururu_engine::ChunkResult {
                review: retried.review,
                usage,
            };
        }
        // A finding still on a line outside the diff after the retry is
        // dropped and counted; any other invalid finding stays fatal.
        let dropped_findings = if validate_chunk_findings(prepared, chunk, &result.review).is_err()
        {
            drop_findings_outside_diff(prepared, &mut result.review)
        } else {
            0
        };
        if dropped_findings > 0 {
            tracing::warn!(
                chunk = chunk.index,
                dropped_findings,
                "findings on lines outside the diff were dropped"
            );
        }
        validate_chunk_findings(prepared, chunk, &result.review)?;
        let suppressed = crate::prior_feedback::suppress_decided(
            prior_feedback,
            &prepared.files,
            &mut result.review,
        );
        if suppressed > 0 {
            tracing::info!(
                chunk = chunk.index,
                suppressed_as_decided = suppressed,
                "findings repeating recorded decisions were dropped"
            );
        }
        let coverage_confirmed = coverage_consistent(chunk, &result.review);
        if !coverage_confirmed {
            tracing::warn!(chunk = chunk.index, "chunk coverage remains unconfirmed");
        }
        checked.push(CheckedChunk {
            result,
            coverage_confirmed,
            dropped_findings,
        });
    }
    Ok(checked)
}

/// Remove findings that fail *only* because their line is outside the diff of
/// their file, and return how many were removed. Findings with any other
/// problem, such as an unknown severity, are kept so their validation still
/// fails: a misplaced anchor must not launder a malformed finding.
fn drop_findings_outside_diff(
    prepared: &PreparedReview,
    review: &mut cururu_core::ReviewResult,
) -> usize {
    let before = review.findings.len();
    review
        .findings
        .retain(|finding| !fails_only_on_anchor(prepared, finding));
    before - review.findings.len()
}

/// Whether the only thing wrong with `finding` is a line outside the diff.
fn fails_only_on_anchor(prepared: &PreparedReview, finding: &cururu_core::ReviewFinding) -> bool {
    let Some(line) = finding.line else {
        return false;
    };
    let Some(file) = prepared.files.iter().find(|file| file.path == finding.path) else {
        return false;
    };
    if file.right_lines.contains(&line) {
        return false;
    }
    let mut anchored = finding.clone();
    anchored.line = None;
    validate_finding(prepared, &anchored).is_ok()
}

/// Review a chunk; when the response was cut off at the output limit (often
/// by the model's own reasoning), ask once more with a larger limit.
async fn review_chunk_or_retry_cut_off(
    agent: &dyn cururu_engine::ReviewAgent,
    chunk: &DiffChunk,
) -> anyhow::Result<cururu_engine::ChunkResult> {
    match agent.review_chunk(chunk).await {
        Err(error)
            if error
                .downcast_ref::<cururu_engine::InvalidReviewOutput>()
                .is_some_and(|failure| {
                    matches!(failure.finish_reason.as_str(), "length" | "max_tokens")
                }) =>
        {
            tracing::warn!(
                chunk = chunk.index,
                "review was cut off at the output limit; retrying once with a larger limit"
            );
            let mut retried = agent.review_chunk_with_more_output(chunk).await?;
            // The cut-off attempt was billed too, but the failure carries no
            // usage. Mark the chunk's usage as incomplete instead of showing
            // the retry alone as the total.
            retried.usage = None;
            Ok(retried)
        }
        other => other,
    }
}

/// Validate findings against the full diff and the chunk they belong to.
pub fn validate_chunk_findings(
    prepared: &PreparedReview,
    chunk: &DiffChunk,
    review: &cururu_core::ReviewResult,
) -> anyhow::Result<()> {
    validate_findings(prepared, review)?;
    if let Some(index) = review
        .findings
        .iter()
        .position(|finding| !chunk.files.contains(&finding.path))
    {
        anyhow::bail!(
            "findings[{index}]: path is not one of the {} file(s) of this chunk",
            chunk.files.len()
        );
    }
    Ok(())
}

fn validate_finding(
    prepared: &PreparedReview,
    finding: &cururu_core::ReviewFinding,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        cururu_core::Severity::from_name(&finding.severity).is_some(),
        "severity {:?} is not one of critical, high, medium, low",
        finding.severity
    );
    anyhow::ensure!(
        finding.confidence.is_finite() && (0.0..=1.0).contains(&finding.confidence),
        "confidence {} is not between 0 and 1",
        finding.confidence
    );
    anyhow::ensure!(
        !finding.title.trim().is_empty() && !finding.message.trim().is_empty(),
        "title and message are required"
    );
    let file = prepared
        .files
        .iter()
        .find(|file| file.path == finding.path)
        .context("path is not a file of the review diff")?;
    if let Some(line) = finding.line {
        anyhow::ensure!(
            file.right_lines.contains(&line),
            "line {line} is not a changed or context line on the new side of the diff for this path; use a line from the diff or null"
        );
    }
    Ok(())
}

pub fn validate_findings(
    prepared: &PreparedReview,
    result: &cururu_core::ReviewResult,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        result.findings.len() <= 1000,
        "too many findings: {} (at most 1000)",
        result.findings.len()
    );
    for (index, finding) in result.findings.iter().enumerate() {
        validate_finding(prepared, finding).with_context(|| format!("findings[{index}]"))?;
    }
    Ok(())
}

/// Publication may include unchanged-line analyzer findings only when they
/// exactly match evidence collected again for the current snapshot.
pub fn validate_publication_findings(
    prepared: &PreparedReview,
    review: &cururu_core::ReviewResult,
) -> anyhow::Result<()> {
    let mut normalized = review.clone();
    let evidence = prepared
        .analyzer_evidence
        .iter()
        .map(serde_json::to_value)
        .collect::<Result<Vec<_>, _>>()?;
    for finding in &mut normalized.findings {
        let original = serde_json::to_value(&*finding)?;
        if evidence.contains(&original) {
            finding.line = None;
        }
    }
    validate_findings(prepared, &normalized)
}

/// The review prompt for an input source: existing code for a codebase,
/// changes otherwise.
const fn instructions_for(source: &str) -> &'static str {
    if matches!(source.as_bytes(), b"codebase" | b"files") {
        cururu_engine::CODEBASE_REVIEW_PROMPT
    } else {
        cururu_engine::DEFAULT_REVIEW_PROMPT
    }
}

/// Add a non-fatal warning and bind it to the snapshot hash.
pub fn push_warning(prepared: &mut PreparedReview, warning: String) {
    if prepared.warnings.contains(&warning) {
        return;
    }
    prepared.warnings.push(warning);
    if let Ok(bytes) = serde_json::to_vec(&(&prepared.snapshot_sha256, &prepared.warnings)) {
        prepared.snapshot_sha256 = hex::encode(Sha256::digest(bytes));
    }
}

/// Whether a source loads configured repository context from a local Git
/// checkout (or the hosting API for `pr`).
pub const fn context_configured(config: &AppConfig) -> bool {
    config.context.auto.enabled
        || !(config.context.conventions.is_empty()
            && config.context.specifications.is_empty()
            && config.context.skills.is_empty()
            && config.context.additional.is_empty())
}

/// What a prepared review covers, for its source.
fn scope_for(source: &str) -> &'static str {
    match source {
        "local" => "tracked staged and unstaged changes against HEAD; excludes untracked files",
        "codebase" => {
            "committed files at the revision, shown as added to an empty tree; not a change"
        }
        "files" => {
            "files read from disk (plus any pasted snippet), shown as added to an empty tree; not a change"
        }
        _ => "hosted pull request diff",
    }
}

/// Prepare a whole-codebase review of the committed files at `revision`,
/// read through `scm` (a local checkout or the hosting API), with the same
/// repository context as other reviews.
pub async fn prepare_codebase(
    config: &AppConfig,
    scm: &dyn crate::scm::ScmProvider,
    revision: String,
    paths: &[String],
) -> anyhow::Result<PreparedReview> {
    let crate::codebase::Selection {
        files,
        ignored,
        not_reviewed,
    } = crate::codebase::collect(
        scm,
        &revision,
        paths,
        &config.review.ignore,
        config.codebase.max_bytes,
    )
    .await?;
    let raw = crate::codebase::diff_from_empty_tree(&files);
    // The content bound is `codebase.max_bytes`, applied while collecting; the
    // change-request diff limit does not apply to existing code.
    let mut codebase_config = config.clone();
    codebase_config.review.max_diff_bytes = usize::MAX;
    let mut prepared = prepare(&codebase_config, &raw, revision, "codebase")?;
    prepared.unreviewable_paths.extend(not_reviewed);
    prepared.unreviewable_paths.sort();
    prepared.unreviewable_paths.dedup();
    prepared.ignored_paths = ignored;
    // Collection can leave out paths that never reach the diff (empty files
    // and paths unsafe in a diff header), so bind the final exclusions to the
    // snapshot: the same diff with a different reported scope is another input.
    let bytes = serde_json::to_vec(&(
        &prepared.snapshot_sha256,
        &prepared.ignored_paths,
        &prepared.unreviewable_paths,
    ))?;
    prepared.snapshot_sha256 = hex::encode(Sha256::digest(bytes));
    if context_configured(config) {
        match review::fetch_repo_context(config, scm).await {
            Ok(context) => {
                let bytes = serde_json::to_vec(&(&prepared.snapshot_sha256, &context))?;
                prepared.snapshot_sha256 = hex::encode(Sha256::digest(bytes));
                prepared.repository_context = Some(context);
            }
            Err(error) => push_warning(
                &mut prepared,
                format!(
                    "contexto do repositório indisponível para source codebase: {error:#}; a revisão segue sem ele"
                ),
            ),
        }
    }
    Ok(prepared)
}

/// Paths whose patch adds a line holding a conflict marker.
fn files_with_conflict_markers(files: &[ChangedFile]) -> Vec<String> {
    let mut paths = Vec::new();
    for file in files {
        let has_marker = file.patch.lines().any(|line| {
            let Some(content) = line.strip_prefix('+') else {
                return false;
            };
            content.starts_with("<<<<<<<")
                || content.starts_with(">>>>>>>")
                || content.trim_end() == "======="
        });
        if has_marker && !paths.contains(&file.path) {
            paths.push(file.path.clone());
        }
    }
    paths
}

#[allow(clippy::too_many_lines)]
pub fn prepare(
    config: &AppConfig,
    raw: &str,
    revision: String,
    source: &'static str,
) -> anyhow::Result<PreparedReview> {
    let headers = raw
        .lines()
        .filter(|line| line.starts_with("diff --git "))
        .count();
    let parsed = diff::parse_unified_diff(raw);
    anyhow::ensure!(
        headers == parsed.len() && (raw.is_empty() || headers > 0),
        "diff contains unsupported or malformed file headers"
    );
    let conflict_markers = files_with_conflict_markers(&parsed);
    let mut warnings: Vec<String> = Vec::new();
    if !conflict_markers.is_empty() {
        warnings.push(format!(
            "possíveis marcadores de conflito de merge (<<<<<<<, =======, >>>>>>>) em linhas adicionadas de: {}; verifique se o conflito foi resolvido",
            conflict_markers.join(", ")
        ));
    }
    let routing_input = crate::model_routing::RoutingInput::from_files(&parsed);
    // Explicit source files were already selected by the user: `files`
    // never drops a named path through review.ignore.
    let ignored_paths: Vec<String> = if source == "files" {
        Vec::new()
    } else {
        parsed
            .iter()
            .filter(|file| config.review.ignore.is_match(&file.path))
            .map(|file| file.path.clone())
            .collect()
    };
    let retained = if source == "files" {
        parsed
    } else {
        diff::filter_ignored(parsed, &config.review.ignore)
    };
    let (unreviewable, files): (Vec<ChangedFile>, Vec<ChangedFile>) =
        retained.into_iter().partition(is_unreviewable);
    let unreviewable_paths: Vec<String> = unreviewable.into_iter().map(|file| file.path).collect();
    if let Err(error) = review::ensure_review_diff_limits(
        &files,
        config.review.chunk_bytes,
        config.review.max_diff_bytes,
    ) {
        if source == "pr" && error == ReviewInputError::DiffExceedsMaximum {
            return Err(review::DiffTotalLimit { head_sha: revision }.into());
        }
        return Err(error.into());
    }
    let (chunks, truncated_paths) = build_chunks(config, &files);
    let raw_hash = hex::encode(Sha256::digest(raw.as_bytes()));
    let preferences = serde_json::json!({
        "language": config.review.language,
        "tone": config.review.tone,
        "technical_level": config.review.technical_level,
        "suggestion_detail": config.review.suggestion_detail,
        "suggested_changes": config.review.policy.suggested_changes,
        "focus": config.review.policy.focus,
        "minimum_confidence": config.review.policy.minimum_confidence,
        "max_findings": config.review.policy.max_findings,
        "allowed_severities": config.review.policy.allowed_severities,
    });
    let snapshot = serde_json::to_vec(&(
        source,
        if source == "pr" {
            config.source_control.repository.as_str()
        } else {
            ""
        },
        if source == "pr" {
            config.source_control.api_url.as_str()
        } else {
            ""
        },
        if source == "pr" {
            config.source_control.change_request_number
        } else {
            0
        },
        &revision,
        &raw_hash,
        &ignored_paths,
        &unreviewable_paths,
        &files,
        &chunks,
        instructions_for(source),
        &preferences,
        config.review.policy.synthesis,
    ))?;
    let mut snapshot_sha256 = hex::encode(Sha256::digest(snapshot));
    if !warnings.is_empty() {
        // A warning is part of the reviewed snapshot: validate/assemble must
        // recompute the same notice from the same diff.
        let bytes = serde_json::to_vec(&(&snapshot_sha256, &warnings))?;
        snapshot_sha256 = hex::encode(Sha256::digest(bytes));
    }
    Ok(PreparedReview {
        source,
        revision,
        diff_sha256: raw_hash,
        snapshot_sha256,
        scope: scope_for(source),
        ignored_paths,
        unreviewable_paths,
        truncated_paths,
        review_instructions: instructions_for(source),
        review_preferences: preferences,
        warnings,
        repository_context: None,
        prior_feedback: Vec::new(),
        analyzer_evidence: Vec::new(),
        files,
        chunks,
        policy: config.review.policy.clone(),
        routing_input,
    })
}

/// `files` with the ones on a `[review.model_routing]` critical path first,
/// each group in its original order, so critical files share chunks with
/// each other instead of pulling ordinary files to the critical model (at
/// most one chunk mixes both). Unchanged without a critical route.
fn critical_files_first<'a>(
    config: &AppConfig,
    files: &'a [ChangedFile],
) -> std::borrow::Cow<'a, [ChangedFile]> {
    let Some(critical) = config
        .review
        .model_routing
        .as_ref()
        .and_then(|routing| routing.critical.as_ref())
    else {
        return std::borrow::Cow::Borrowed(files);
    };
    let (mut first, rest): (Vec<ChangedFile>, Vec<ChangedFile>) = files
        .iter()
        .cloned()
        .partition(|file| critical.matches(&file.path));
    first.extend(rest);
    std::borrow::Cow::Owned(first)
}

/// Split `files` into review chunks, and the paths sent only partially.
pub fn build_chunks(config: &AppConfig, files: &[ChangedFile]) -> (Vec<DiffChunk>, Vec<String>) {
    let files = &*critical_files_first(config, files);
    // A change larger than one chunk keeps room in every chunk for its
    // cross-reference note, so annotated chunks stay within chunk_bytes.
    let chunk_bytes = config.review.chunk_bytes;
    let diff_bytes: usize = files.iter().map(|file| file.patch.len() + 1).sum();
    let reserve = if diff_bytes > chunk_bytes {
        cururu_core::cross_reference_reserve(chunk_bytes)
    } else {
        0
    };
    let reduced = chunk_bytes - reserve;
    let truncated_paths = diff::truncated_paths(files, reduced);
    if !truncated_paths.is_empty() && reserve > 0 {
        // Cross-reference notes are optional; reviewing a line in full is
        // not. When the reserve would cut a line that fits the configured
        // chunk, prefer the complete layout without notes.
        let complete_truncated = diff::truncated_paths(files, chunk_bytes);
        if complete_truncated.len() < truncated_paths.len() {
            return (
                diff::chunk_files(files, chunk_bytes, config.review.max_diff_bytes),
                complete_truncated,
            );
        }
    }
    let mut chunks = diff::chunk_files(files, reduced, config.review.max_diff_bytes);
    cururu_core::annotate_cross_references(&mut chunks, reserve);
    (chunks, truncated_paths)
}

/// Chunks for an incremental review of `changed`, each annotated with where
/// the names it defines appear in the `unchanged` files of the PR (which are
/// not sent), so a change that breaks a caller elsewhere can still be seen.
/// Also returns the changed files a chunk cut.
pub fn build_incremental_chunks(
    config: &AppConfig,
    changed: &[ChangedFile],
    unchanged: &[ChangedFile],
) -> (Vec<DiffChunk>, Vec<String>) {
    if changed.is_empty() {
        // A carry-over: nothing is sent, so there is nothing to annotate.
        return (Vec::new(), Vec::new());
    }
    if unchanged.is_empty() {
        return build_chunks(config, changed);
    }
    let changed = &*critical_files_first(config, changed);
    let chunk_bytes = config.review.chunk_bytes;
    let reserve = cururu_core::cross_reference_reserve(chunk_bytes);
    let mut chunks =
        diff::chunk_files(changed, chunk_bytes - reserve, config.review.max_diff_bytes);
    let sent = chunks.len();
    // The unchanged files take part only as places where names are used.
    chunks.extend(diff::chunk_files(unchanged, chunk_bytes, usize::MAX));
    cururu_core::annotate_cross_references(&mut chunks, reserve);
    chunks.truncate(sent);
    (
        chunks,
        diff::truncated_paths(changed, chunk_bytes - reserve),
    )
}

/// SHA-256 of each file's patch on the PR diff, by path: what an incremental
/// review compares to decide which files changed since the last review.
pub fn patch_hashes(files: &[ChangedFile]) -> std::collections::BTreeMap<String, String> {
    files
        .iter()
        .map(|file| {
            (
                file.path.clone(),
                hex::encode(Sha256::digest(file.patch.as_bytes())),
            )
        })
        .collect()
}

pub async fn prepare_pr(
    config: &AppConfig,
    scm: &dyn ScmProvider,
) -> anyhow::Result<PreparedReview> {
    let head = scm.fetch_head_sha().await?;
    let (raw, truncated) = scm
        .fetch_diff_with_limit(config.review.max_diff_bytes.saturating_mul(2))
        .await
        .context("failed to fetch change-request diff")?;
    if truncated {
        return Err(review::DiffDownloadLimit { head_sha: head }.into());
    }
    review::ensure_review_head_unchanged(&head, &scm.fetch_head_sha().await?)?;
    prepare(config, &raw, head, "pr")
}

/// Add configured explicit base-revision context for agent-initiated PR reviews.
pub async fn prepare_agent_pr(
    config: &AppConfig,
    scm: &dyn ScmProvider,
) -> anyhow::Result<PreparedReview> {
    let mut prepared = prepare_pr(config, scm).await?;
    let mut context = review::fetch_repo_context(config, scm).await?;
    if config.context.auto.enabled {
        review::append_auto_context(config, scm, &mut context, &prepared.files).await?;
    }
    let feedback = scm
        .fetch_prior_review_feedback(&crate::prior_feedback::FeedbackOptions::for_review(
            &config.review,
            &prepared.files,
        ))
        .await?;
    anyhow::ensure!(
        feedback.len() <= 1000,
        "prior review feedback exceeds entry limit"
    );
    let feedback_bytes = serde_json::to_vec(&feedback)?;
    anyhow::ensure!(
        feedback_bytes.len() <= 256 * 1024,
        "prior review feedback exceeds byte limit"
    );
    let evidence = if config.analysis.enabled && config.analysis.check_runs {
        let annotations = scm
            .list_finding_annotations(&prepared.revision, &config.analysis.check_run_names)
            .await?;
        let evidence = cururu_core::annotations_to_findings(&annotations, &prepared.files);
        anyhow::ensure!(
            evidence.len() <= config.analysis.max_findings,
            "analyzer evidence exceeds finding limit"
        );
        anyhow::ensure!(
            serde_json::to_vec(&evidence)?.len() <= 256 * 1024,
            "analyzer evidence exceeds byte limit"
        );
        evidence
    } else {
        Vec::new()
    };
    review::ensure_review_head_unchanged(&prepared.revision, &scm.fetch_head_sha().await?)?;
    let bytes = serde_json::to_vec(&(&prepared.snapshot_sha256, &context, &feedback, &evidence))?;
    prepared.snapshot_sha256 = hex::encode(Sha256::digest(bytes));
    prepared.repository_context = Some(context);
    prepared.prior_feedback = feedback;
    prepared.analyzer_evidence = evidence;
    Ok(prepared)
}

/// A committed range of a local repository, reviewed the way a PR shows it:
/// the changes from the merge base of `base` and `head` to `head`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalRange {
    /// Target branch tip, whose policy a hosted PR would use.
    pub base: String,
    /// Full SHA of the merge base.
    pub merge_base: String,
    /// Full SHA of the reviewed head commit.
    pub head: String,
}

/// Fail with a clear message unless `root` is a Git working tree.
pub fn ensure_git_repository(root: &Path) -> anyhow::Result<()> {
    anyhow::ensure!(
        root.is_dir(),
        "repository_path {} is not a directory",
        root.display()
    );
    let output = Command::new("git")
        .current_dir(root)
        .args([
            "-c",
            "core.fsmonitor=false",
            "rev-parse",
            "--is-inside-work-tree",
        ])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .context("failed to start git")?;
    anyhow::ensure!(
        output.status.success() && output.stdout.starts_with(b"true"),
        "{} is not a Git repository (or not a working tree); pass repository_path with the repository's directory",
        root.display()
    );
    Ok(())
}

fn resolve_commit(root: &Path, revision: &str) -> anyhow::Result<String> {
    anyhow::ensure!(
        !revision.is_empty() && !revision.starts_with('-') && revision.len() <= 255,
        "invalid revision {revision:?}"
    );
    let spec = format!("{revision}^{{commit}}");
    let output = Command::new("git")
        .current_dir(root)
        .args([
            "-c",
            "core.fsmonitor=false",
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &spec,
        ])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .context("failed to start git")?;
    anyhow::ensure!(
        output.status.success(),
        "revision {revision:?} is not a commit of this repository"
    );
    Ok(String::from_utf8(output.stdout)
        .context("Git revision is not UTF-8")?
        .trim()
        .to_string())
}

/// Resolve `base` and `head` (default `HEAD`) to the range a PR from `head`
/// into `base` would show.
pub fn resolve_local_range(
    root: &Path,
    base: &str,
    head: Option<&str>,
) -> anyhow::Result<LocalRange> {
    let base_sha = resolve_commit(root, base)?;
    let head_sha = resolve_commit(root, head.unwrap_or("HEAD"))?;
    let output = Command::new("git")
        .current_dir(root)
        .args([
            "-c",
            "core.fsmonitor=false",
            "merge-base",
            "--end-of-options",
            &base_sha,
            &head_sha,
        ])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .context("failed to start git merge-base")?;
    anyhow::ensure!(
        output.status.success(),
        "{base:?} and {:?} have no common ancestor",
        head.unwrap_or("HEAD")
    );
    Ok(LocalRange {
        base: base_sha,
        merge_base: String::from_utf8(output.stdout)
            .context("Git merge base is not UTF-8")?
            .trim()
            .to_string(),
        head: head_sha,
    })
}

/// Prepare local changes and, when configured, the same repository context
/// (explicit files and automatic related files) as a hosted review, read
/// from the committed `HEAD` of the checkout, or from the target branch tip
/// of a commit range (the diff itself still runs from its merge base, the way
/// a hosted change request shows it). Both are pinned to the revision
/// captured while preparing the diff, so a later `HEAD` move cannot mix
/// context from another commit into the review.
pub async fn prepare_local_with_context(
    config: &AppConfig,
    root: &Path,
    range: Option<&LocalRange>,
) -> anyhow::Result<PreparedReview> {
    let mut prepared = prepare_local(config, root, range)?;
    if !context_configured(config) {
        return Ok(prepared);
    }
    let local = crate::local_git::LocalGit::with_base(root, context_revision(&prepared, range));
    let mut context = match review::fetch_repo_context(config, &local).await {
        Ok(context) => context,
        Err(error) => {
            push_warning(
                &mut prepared,
                format!(
                    "contexto do repositório indisponível para source local: {error:#}; a revisão segue sem ele"
                ),
            );
            return Ok(prepared);
        }
    };
    if config.context.auto.enabled
        && let Err(error) =
            review::append_auto_context(config, &local, &mut context, &prepared.files).await
    {
        push_warning(
            &mut prepared,
            format!(
                "contexto automático indisponível para source local: {error:#}; a revisão segue sem ele"
            ),
        );
    }
    let bytes = serde_json::to_vec(&(&prepared.snapshot_sha256, &context))?;
    prepared.snapshot_sha256 = hex::encode(Sha256::digest(bytes));
    prepared.repository_context = Some(context);
    Ok(prepared)
}

/// Revision whose committed files supply context: the target branch tip of a
/// range, or the revision `prepare_local` already captured. Pinning it keeps
/// the context on the reviewed commit even if `HEAD` moves afterwards.
fn context_revision(prepared: &PreparedReview, range: Option<&LocalRange>) -> String {
    range.map_or_else(|| prepared.revision.clone(), |range| range.base.clone())
}

/// Tracked staged and unstaged changes against `HEAD`, or with `range` the
/// committed changes from its merge base to its head (the working tree is
/// then ignored).
/// Files with unmerged index entries (a conflict not yet resolved).
fn unmerged_paths(root: &Path) -> anyhow::Result<Vec<String>> {
    let output = Command::new("git")
        .current_dir(root)
        .args([
            "-c",
            "core.quotePath=false",
            "-c",
            "core.fsmonitor=false",
            "ls-files",
            "-u",
            "-z",
        ])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .context("failed to inspect unmerged Git entries")?;
    anyhow::ensure!(
        output.status.success(),
        "failed to inspect unmerged Git entries; verify this repository has a valid index"
    );
    let mut paths = Vec::new();
    for entry in output.stdout.split(|byte| *byte == 0) {
        if entry.is_empty() {
            continue;
        }
        let Some(tab) = entry.iter().position(|byte| *byte == b'\t') else {
            continue;
        };
        let path = String::from_utf8_lossy(&entry[tab + 1..]).into_owned();
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    Ok(paths)
}

pub fn prepare_local(
    config: &AppConfig,
    root: &Path,
    range: Option<&LocalRange>,
) -> anyhow::Result<PreparedReview> {
    let unmerged = unmerged_paths(root)?;
    anyhow::ensure!(
        unmerged.is_empty(),
        "há conflitos de merge não resolvidos no índice do Git em: {}; resolva o conflito e marque os arquivos com `git add` antes de revisar",
        unmerged.join(", ")
    );
    let revision = match range {
        Some(range) => range.head.clone(),
        None => git_head(root)?,
    };
    let mut diff_args = vec![
        "-c",
        "core.quotePath=false",
        "-c",
        "core.fsmonitor=false",
        "--no-pager",
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
    ];
    match range {
        Some(range) => {
            diff_args.extend(["--end-of-options", &range.merge_base, &range.head, "--"]);
        }
        None => diff_args.extend(["HEAD", "--"]),
    }
    let mut child = Command::new("git")
        .current_dir(root)
        .args(&diff_args)
        .stdin(Stdio::null())
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("failed to start git diff")?;
    let mut bytes = Vec::new();
    let limit = config.review.max_diff_bytes.saturating_mul(2);
    let read_result = child
        .stdout
        .take()
        .context("git diff stdout unavailable")?
        .take(u64::try_from(limit.saturating_add(1)).unwrap_or(u64::MAX))
        .read_to_end(&mut bytes);
    if read_result.is_err() || bytes.len() > limit {
        let _ = child.kill();
        let _ = child.wait();
        read_result.context("failed to read git diff")?;
        anyhow::bail!("local diff exceeds the configured review download limit");
    }
    anyhow::ensure!(
        child.wait()?.success(),
        "git diff failed; verify this repository has a HEAD commit"
    );
    let raw = String::from_utf8(bytes).context("local diff is not UTF-8")?;
    if range.is_none() {
        anyhow::ensure!(
            git_head(root)? == revision,
            "repository HEAD changed while preparing review"
        );
    }
    let mut prepared = prepare(config, &raw, revision, "local")?;
    if let Some(range) = range {
        // The same diff from another base is another review input.
        let bytes = serde_json::to_vec(&(&prepared.snapshot_sha256, &range.merge_base))?;
        prepared.snapshot_sha256 = hex::encode(Sha256::digest(bytes));
        prepared.scope = "committed changes from the merge base of base and head to head; excludes the working tree";
    }
    Ok(prepared)
}

fn git_head(root: &Path) -> anyhow::Result<String> {
    let output = Command::new("git")
        .current_dir(root)
        .args([
            "-c",
            "core.fsmonitor=false",
            "rev-parse",
            "--verify",
            "HEAD^{commit}",
        ])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .context("failed to resolve Git HEAD")?;
    anyhow::ensure!(output.status.success(), "cannot resolve repository HEAD");
    let head = String::from_utf8(output.stdout).context("Git HEAD is not UTF-8")?;
    Ok(head.trim().to_string())
}

#[cfg(test)]
mod tests {

    #[test]
    fn binary_files_are_left_out_and_reported_instead_of_aborting() {
        let mut config = AppConfig::from_local_env().unwrap();
        config.review.chunk_bytes = 10_000;
        config.review.max_diff_bytes = 10_000;
        let raw = "diff --git a/logo.png b/logo.png\nBinary files a/logo.png and b/logo.png differ\ndiff --git a/src/a.rs b/src/a.rs\n@@ -1 +1 @@\n-old\n+new\n";
        let prepared = prepare(&config, raw, "head".into(), "pr").unwrap();
        ensure_reviewable(&prepared).unwrap();
        assert_eq!(prepared.unreviewable_paths, ["logo.png"]);
        assert_eq!(prepared.files.len(), 1);
        assert_eq!(prepared.chunks[0].files, ["src/a.rs"]);
        let only_binary =
            "diff --git a/logo.png b/logo.png\nBinary files a/logo.png and b/logo.png differ\n";
        let prepared = prepare(&config, only_binary, "head".into(), "pr").unwrap();
        let error = ensure_reviewable(&prepared).unwrap_err().to_string();
        assert!(
            error.contains("binary files") && error.contains("submodule"),
            "{error}"
        );
    }
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn publication_accepts_only_exact_recollected_off_diff_evidence() {
        let config = AppConfig::from_local_env().unwrap();
        let mut prepared = prepare(
            &config,
            "diff --git a/a b/a\n@@ -1 +1 @@\n-old\n+new\n",
            "head".into(),
            "pr",
        )
        .unwrap();
        let evidence = cururu_core::ReviewFinding {
            severity: "high".into(),
            path: "a".into(),
            line: Some(9),
            title: "tool issue".into(),
            message: "analyzer finding".into(),
            suggestion: "inspect".into(),
            confidence: 1.0,
            source: Some("fixture".into()),
            rule: Some("RULE".into()),
            suggested_change: None,
        };
        prepared.analyzer_evidence.push(evidence.clone());
        let mut review = cururu_core::ReviewResult {
            model: "fixture".into(),
            files_reviewed: 1,
            summary: String::new(),
            findings: vec![evidence],
        };
        assert!(validate_findings(&prepared, &review).is_err());
        assert!(validate_publication_findings(&prepared, &review).is_ok());
        review.findings[0].message = "forged".into();
        assert!(validate_publication_findings(&prepared, &review).is_err());
        review.findings[0].message = "analyzer finding".into();
        prepared.analyzer_evidence.clear();
        assert!(validate_publication_findings(&prepared, &review).is_err());
    }

    #[test]
    fn assembly_removes_model_claimed_provenance_and_executable_suggestion() {
        let config = AppConfig::from_local_env().unwrap();
        let prepared = prepare(
            &config,
            "diff --git a/a b/a\n@@ -1 +1 @@\n-old\n+new\n",
            "head".into(),
            "local",
        )
        .unwrap();
        let review = cururu_core::ReviewResult {
            model: "fixture".into(),
            files_reviewed: 1,
            summary: "ok".into(),
            findings: vec![cururu_core::ReviewFinding {
                severity: "high".into(),
                path: "a".into(),
                line: Some(1),
                title: "issue".into(),
                message: "evidence".into(),
                suggestion: "safe guidance".into(),
                confidence: 0.99,
                suggested_change: Some(cururu_core::SuggestedChange {
                    replacement: "replacement".into(),
                }),
                source: Some("forged-tool".into()),
                rule: Some("forged-rule".into()),
            }],
        };
        let result = assemble_review(
            &prepared,
            &prepared.snapshot_sha256,
            vec![ChunkReview {
                chunk_index: 0,
                review,
            }],
        )
        .unwrap();
        assert_eq!(result.findings.len(), 1);
        let finding = &result.findings[0];
        assert!(finding.source.is_none());
        assert!(finding.rule.is_none());
        assert!(finding.suggested_change.is_none());
        assert_eq!(finding.suggestion, "safe guidance");
        let mut enabled = config;
        enabled.review.policy.suggested_changes = true;
        let with_policy = prepare(
            &enabled,
            "diff --git a/a b/a\n@@ -1 +1 @@\n-old\n+new\n",
            "head".into(),
            "local",
        )
        .unwrap();
        assert_ne!(prepared.snapshot_sha256, with_policy.snapshot_sha256);
        let mut model = result.clone();
        model.findings[0].suggested_change = Some(cururu_core::SuggestedChange {
            replacement: "replacement".into(),
        });
        let assembled = assemble_review(
            &with_policy,
            &with_policy.snapshot_sha256,
            vec![ChunkReview {
                chunk_index: 0,
                review: model,
            }],
        )
        .unwrap();
        assert_eq!(
            assembled.findings[0]
                .suggested_change
                .as_ref()
                .unwrap()
                .replacement,
            "replacement"
        );
    }

    #[test]
    fn chunk_review_rejects_inconsistent_reported_coverage() {
        let config = AppConfig::from_local_env().unwrap();
        let prepared = prepare(
            &config,
            "diff --git a/a b/a\n@@ -1 +1 @@\n-old\n+new\n",
            "head".into(),
            "local",
        )
        .unwrap();
        let mut review = cururu_core::ReviewResult {
            model: "fixture".into(),
            files_reviewed: 0,
            summary: String::new(),
            findings: vec![],
        };
        assert!(validate_chunk_review(&prepared, &prepared.chunks[0], &review).is_err());
        review.files_reviewed = 2;
        assert!(validate_chunk_review(&prepared, &prepared.chunks[0], &review).is_err());
        review.files_reviewed = 1;
        assert!(validate_chunk_review(&prepared, &prepared.chunks[0], &review).is_ok());
    }

    #[test]
    fn explicit_sarif_requires_matching_manifest_and_binds_input() {
        let dir = tempfile::tempdir().unwrap();
        let sarif = dir.path().join("evidence.sarif");
        let manifest = dir.path().join("manifest.json");
        let raw = r#"{"runs":[{"tool":{"driver":{"name":"fixture"}},"results":[{"ruleId":"X","level":"warning","message":{"text":"issue"},"locations":[{"physicalLocation":{"artifactLocation":{"uri":"a"},"region":{"startLine":1}}}]}]}]}"#;
        std::fs::write(&sarif, raw).unwrap();
        std::fs::write(&manifest, r#"{"schema_version":1,"commit_sha":"head","tools":[{"name":"fixture","status":"passed","sarif_path":"/not-followed"}]}"#).unwrap();
        let mut config = AppConfig::from_local_env().unwrap();
        config.review.max_diff_bytes = 1000;
        config.review.chunk_bytes = 1000;
        let make = || {
            prepare(
                &config,
                "diff --git a/a b/a\n@@ -1 +1 @@\n-old\n+new\n",
                "head".into(),
                "local",
            )
            .unwrap()
        };
        let mut first = make();
        attach_local_analysis(&mut first, &sarif, &manifest).unwrap();
        assert_eq!(first.analyzer_evidence.len(), 1);
        let review = cururu_core::ReviewResult {
            model: "fixture".into(),
            files_reviewed: 1,
            summary: String::new(),
            findings: vec![],
        };
        let assembled = assemble_review(
            &first,
            &first.snapshot_sha256,
            vec![ChunkReview {
                chunk_index: 0,
                review,
            }],
        )
        .unwrap();
        assert_eq!(assembled.findings.len(), 1);
        assert_eq!(assembled.findings[0].source.as_deref(), Some("fixture"));
        std::fs::write(&sarif, "{}").unwrap();
        let mut malformed = make();
        assert!(attach_local_analysis(&mut malformed, &sarif, &manifest).is_err());
        std::fs::write(&sarif, raw).unwrap();
        let mut full = make();
        full.analyzer_evidence = vec![first.analyzer_evidence[0].clone(); 1000];
        let original_hash = full.snapshot_sha256.clone();
        assert!(attach_local_analysis(&mut full, &sarif, &manifest).is_err());
        assert_eq!(full.snapshot_sha256, original_hash);
        assert_eq!(full.analyzer_evidence.len(), 1000);
        std::fs::write(&sarif, raw.replace("issue", "changed")).unwrap();
        let mut changed = make();
        attach_local_analysis(&mut changed, &sarif, &manifest).unwrap();
        assert_ne!(first.snapshot_sha256, changed.snapshot_sha256);
        std::fs::write(
            &manifest,
            r#"{"schema_version":1,"commit_sha":"other","tools":[]}"#,
        )
        .unwrap();
        assert!(attach_local_analysis(&mut make(), &sarif, &manifest).is_err());
        std::fs::write(&manifest, r#"{"schema_version":1,"tools":[]}"#).unwrap();
        assert!(attach_local_analysis(&mut make(), &sarif, &manifest).is_err());
    }

    struct ContextScm(&'static str);
    struct AutoScm(&'static str);
    struct EvidenceScm(&'static str);
    #[async_trait::async_trait]
    impl ScmProvider for EvidenceScm {
        async fn fetch_head_sha(&self) -> anyhow::Result<String> {
            Ok("head".into())
        }
        async fn fetch_diff_with_limit(&self, _: usize) -> anyhow::Result<(String, bool)> {
            Ok((
                "diff --git a/a b/a\n@@ -1 +1 @@\n-old\n+new\n".into(),
                false,
            ))
        }
        async fn list_finding_annotations(
            &self,
            revision: &str,
            _: &[String],
        ) -> anyhow::Result<Vec<cururu_core::FindingAnnotation>> {
            assert_eq!(revision, "head");
            Ok(vec![cururu_core::FindingAnnotation {
                path: "a".into(),
                line: Some(1),
                severity: "warning".into(),
                title: Some("Tool".into()),
                message: self.0.into(),
                details: None,
                check_failed: false,
            }])
        }
    }

    #[tokio::test]
    async fn check_run_evidence_is_opt_in_bounded_and_snapshot_bound() {
        let mut config = AppConfig::from_local_env().unwrap();
        config.review.max_diff_bytes = 1000;
        config.review.chunk_bytes = 1000;
        let disabled = prepare_agent_pr(&config, &EvidenceScm("one"))
            .await
            .unwrap();
        assert!(disabled.analyzer_evidence.is_empty());
        config.analysis.enabled = true;
        config.analysis.check_runs = true;
        config.analysis.max_findings = 5;
        let first = prepare_agent_pr(&config, &EvidenceScm("one"))
            .await
            .unwrap();
        assert_eq!(first.analyzer_evidence.len(), 1);
        let second = prepare_agent_pr(&config, &EvidenceScm("two"))
            .await
            .unwrap();
        assert_ne!(first.snapshot_sha256, second.snapshot_sha256);
        config.analysis.max_findings = 0;
        assert!(
            prepare_agent_pr(&config, &EvidenceScm("one"))
                .await
                .is_err()
        );
    }
    struct FeedbackScm<'a>(&'a str);
    #[async_trait::async_trait]
    impl ScmProvider for FeedbackScm<'_> {
        async fn fetch_head_sha(&self) -> anyhow::Result<String> {
            Ok("head".into())
        }
        async fn fetch_diff_with_limit(&self, _: usize) -> anyhow::Result<(String, bool)> {
            Ok((
                "diff --git a/a b/a\n@@ -1 +1 @@\n-old\n+new\n".into(),
                false,
            ))
        }
        async fn fetch_prior_review_feedback(
            &self,
            _options: &crate::prior_feedback::FeedbackOptions,
        ) -> anyhow::Result<Vec<cururu_core::PriorReviewFeedback>> {
            Ok(vec![cururu_core::PriorReviewFeedback {
                location: "a:1".into(),
                comments: vec![cururu_core::PriorReviewComment {
                    author: "reviewer".into(),
                    body: self.0.into(),
                }],
                resolved: false,
                summarized: false,
                decided: None,
            }])
        }
    }

    #[tokio::test]
    async fn prior_feedback_is_bounded_and_invalidates_snapshot() {
        let mut config = AppConfig::from_local_env().unwrap();
        config.review.max_diff_bytes = 1000;
        config.review.chunk_bytes = 1000;
        let first = prepare_agent_pr(&config, &FeedbackScm("first"))
            .await
            .unwrap();
        assert_eq!(first.prior_feedback[0].comments[0].body, "first");
        let changed = prepare_agent_pr(&config, &FeedbackScm("changed"))
            .await
            .unwrap();
        assert_ne!(first.snapshot_sha256, changed.snapshot_sha256);
        let oversized = "x".repeat(256 * 1024);
        assert!(
            prepare_agent_pr(&config, &FeedbackScm(&oversized))
                .await
                .is_err()
        );
    }
    #[async_trait::async_trait]
    impl ScmProvider for AutoScm {
        async fn fetch_head_sha(&self) -> anyhow::Result<String> {
            Ok("head".into())
        }
        async fn fetch_base_sha(&self) -> anyhow::Result<String> {
            Ok("base".into())
        }
        async fn list_repository_paths_at_revision(
            &self,
            revision: &str,
        ) -> anyhow::Result<Vec<String>> {
            assert_eq!(revision, "base");
            Ok(vec!["src/a".into()])
        }
        async fn fetch_diff_with_limit(&self, _: usize) -> anyhow::Result<(String, bool)> {
            Ok((
                "diff --git a/src/a b/src/a\n@@ -1 +1 @@\n-old\n+new\n".into(),
                false,
            ))
        }
        async fn fetch_file_at_ref(&self, path: &str, revision: &str) -> anyhow::Result<String> {
            assert_eq!((path, revision), ("src/a", "base"));
            Ok(self.0.into())
        }
    }

    #[tokio::test]
    async fn agent_auto_context_obeys_opt_in_limits_and_invalidates_snapshot() {
        let mut config = AppConfig::from_local_env().unwrap();
        config.review.max_diff_bytes = 1000;
        config.review.chunk_bytes = 1000;
        let disabled = prepare_agent_pr(&config, &AutoScm("xéz")).await.unwrap();
        assert!(disabled.repository_context.unwrap().files.is_empty());
        config.context.auto.enabled = true;
        config.context.auto.max_bytes = 2;
        config.context.auto.per_file_bytes = 2;
        let first = prepare_agent_pr(&config, &AutoScm("xéz")).await.unwrap();
        let store = first.repository_context.as_ref().unwrap();
        assert_eq!(store.files[0].content, "x");
        assert_eq!(store.truncated, ["src/a"]);
        let changed = prepare_agent_pr(&config, &AutoScm("yéz")).await.unwrap();
        assert_ne!(first.snapshot_sha256, changed.snapshot_sha256);
    }

    struct AutoFailureScm {
        present: bool,
        tree_fails: bool,
    }

    #[async_trait::async_trait]
    impl ScmProvider for AutoFailureScm {
        async fn fetch_head_sha(&self) -> anyhow::Result<String> {
            Ok("head".into())
        }
        async fn fetch_base_sha(&self) -> anyhow::Result<String> {
            Ok("base".into())
        }
        async fn fetch_diff_with_limit(&self, _: usize) -> anyhow::Result<(String, bool)> {
            Ok((
                "diff --git a/src/a b/src/a\n@@ -1 +1 @@\n-old\n+new\n".into(),
                false,
            ))
        }
        async fn list_repository_paths_at_revision(&self, _: &str) -> anyhow::Result<Vec<String>> {
            anyhow::ensure!(!self.tree_fails, "fixture tree failure");
            Ok(if self.present {
                vec!["src/a".into()]
            } else {
                vec![]
            })
        }
        async fn fetch_file_at_ref(&self, _: &str, _: &str) -> anyhow::Result<String> {
            anyhow::bail!("private fixture failure")
        }
    }

    #[tokio::test]
    async fn auto_context_distinguishes_missing_base_file_from_read_or_tree_failure() {
        let mut config = AppConfig::from_local_env().unwrap();
        config.review.max_diff_bytes = 1000;
        config.review.chunk_bytes = 1000;
        config.context.auto.enabled = true;
        let missing = prepare_agent_pr(
            &config,
            &AutoFailureScm {
                present: false,
                tree_fails: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(missing.repository_context.unwrap().skipped, ["src/a"]);
        let error = prepare_agent_pr(
            &config,
            &AutoFailureScm {
                present: true,
                tree_fails: false,
            },
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("failed to fetch automatic base context"));
        assert!(!error.contains("private fixture failure"));
        assert!(
            prepare_agent_pr(
                &config,
                &AutoFailureScm {
                    present: false,
                    tree_fails: true
                }
            )
            .await
            .is_err()
        );
    }
    #[async_trait::async_trait]
    impl ScmProvider for ContextScm {
        async fn fetch_head_sha(&self) -> anyhow::Result<String> {
            Ok("head".into())
        }
        async fn fetch_base_sha(&self) -> anyhow::Result<String> {
            Ok("base".into())
        }
        async fn fetch_diff_with_limit(&self, _: usize) -> anyhow::Result<(String, bool)> {
            Ok((
                "diff --git a/a b/a\n@@ -1 +1 @@\n-old\n+new\n".into(),
                false,
            ))
        }
        async fn list_repository_paths_at_revision(
            &self,
            revision: &str,
        ) -> anyhow::Result<Vec<String>> {
            assert_eq!(revision, "base");
            Ok(vec!["rules.md".into()])
        }
        async fn fetch_file_at_ref(&self, path: &str, revision: &str) -> anyhow::Result<String> {
            assert_eq!((path, revision), ("rules.md", "base"));
            Ok(self.0.into())
        }
    }

    #[tokio::test]
    async fn agent_pr_context_is_bounded_and_bound_to_snapshot() {
        let mut config = AppConfig::from_local_env().unwrap();
        config.review.max_diff_bytes = 1000;
        config.review.chunk_bytes = 1000;
        config.context.additional = vec!["rules.md".into()];
        config.context.max_bytes = 4;
        let first = prepare_agent_pr(&config, &ContextScm("abcdef"))
            .await
            .unwrap();
        let context = first.repository_context.as_ref().unwrap();
        assert_eq!(context.files[0].content, "abcd");
        assert_eq!(context.truncated, ["rules.md"]);
        let changed = prepare_agent_pr(&config, &ContextScm("wxyzef"))
            .await
            .unwrap();
        assert_ne!(first.snapshot_sha256, changed.snapshot_sha256);
    }

    struct FakePr {
        calls: AtomicUsize,
        changing: bool,
    }

    #[async_trait::async_trait]
    impl ScmProvider for FakePr {
        async fn fetch_head_sha(&self) -> anyhow::Result<String> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(if self.changing && n > 0 {
                "other"
            } else {
                "head"
            }
            .into())
        }
        async fn fetch_diff_with_limit(&self, _: usize) -> anyhow::Result<(String, bool)> {
            Ok((
                "diff --git a/a b/a\n@@ -1 +1 @@\n-old\n+new\n".into(),
                false,
            ))
        }
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn hosted_preparation_binds_head_and_enforces_limits() {
        let mut config = AppConfig::from_local_env().unwrap();
        config.review.max_diff_bytes = 1000;
        config.review.chunk_bytes = 1000;
        let scm = FakePr {
            calls: AtomicUsize::new(0),
            changing: false,
        };
        let prepared = prepare_pr(&config, &scm).await.unwrap();
        assert_eq!(prepared.revision, "head");
        assert_eq!(prepared.files[0].path, "a");
        assert_eq!(prepared.chunks.len(), 1);
        let mut other_host = config.clone();
        other_host.source_control.api_url = "https://other.example.invalid".into();
        let other_snapshot = prepare_pr(
            &other_host,
            &FakePr {
                calls: AtomicUsize::new(0),
                changing: false,
            },
        )
        .await
        .unwrap();
        assert_ne!(prepared.snapshot_sha256, other_snapshot.snapshot_sha256);
        let mut changed_preferences = config.clone();
        changed_preferences.review.language = "en-US".into();
        let preference_snapshot = prepare_pr(
            &changed_preferences,
            &FakePr {
                calls: AtomicUsize::new(0),
                changing: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(preference_snapshot.review_preferences["language"], "en-US");
        assert_ne!(
            prepared.snapshot_sha256,
            preference_snapshot.snapshot_sha256
        );
        let mut result = cururu_core::ReviewResult {
            model: "agent".into(),
            files_reviewed: 1,
            summary: String::new(),
            findings: vec![cururu_core::ReviewFinding {
                severity: "high".into(),
                path: "a".into(),
                line: Some(1),
                title: "Issue".into(),
                message: "Evidence".into(),
                suggestion: String::new(),
                confidence: 0.8,
                suggested_change: None,
                source: None,
                rule: None,
            }],
        };
        assert!(validate_findings(&prepared, &result).is_ok());
        let assembled = assemble_review(
            &prepared,
            &prepared.snapshot_sha256,
            vec![ChunkReview {
                chunk_index: 0,
                review: result.clone(),
            }],
        )
        .unwrap();
        assert_eq!(assembled.findings.len(), 1);
        let hosted_candidates = crate::agent::collect_candidates(
            "fixture".into(),
            prepared.files.len(),
            vec![cururu_engine::ChunkResult {
                review: result.clone(),
                usage: None,
            }],
            &config.review.policy,
            vec![],
        );
        let hosted = crate::agent::apply_policy(hosted_candidates, &config.review.policy);
        assert_eq!(
            serde_json::to_value(&assembled.findings).unwrap(),
            serde_json::to_value(&hosted.findings).unwrap()
        );
        let mut strict = config.clone();
        strict.review.policy.minimum_confidence = 0.95;
        let strict_input = prepare_pr(
            &strict,
            &FakePr {
                calls: AtomicUsize::new(0),
                changing: false,
            },
        )
        .await
        .unwrap();
        assert_ne!(prepared.snapshot_sha256, strict_input.snapshot_sha256);
        assert!(
            assemble_review(
                &strict_input,
                &prepared.snapshot_sha256,
                vec![ChunkReview {
                    chunk_index: 0,
                    review: result.clone()
                }]
            )
            .is_err()
        );
        let filtered = assemble_review(
            &strict_input,
            &strict_input.snapshot_sha256,
            vec![ChunkReview {
                chunk_index: 0,
                review: result.clone(),
            }],
        )
        .unwrap();
        assert!(filtered.findings.is_empty());
        let strict_hosted = crate::agent::apply_policy(
            crate::agent::collect_candidates(
                "fixture".into(),
                strict_input.files.len(),
                vec![cururu_engine::ChunkResult {
                    review: result.clone(),
                    usage: None,
                }],
                &strict.review.policy,
                vec![],
            ),
            &strict.review.policy,
        );
        assert!(strict_hosted.findings.is_empty());
        assert!(
            assemble_review(
                &prepared,
                "stale",
                vec![ChunkReview {
                    chunk_index: 0,
                    review: result.clone()
                }]
            )
            .is_err()
        );
        assert!(assemble_review(&prepared, &prepared.snapshot_sha256, vec![]).is_err());
        assert!(
            assemble_review(
                &prepared,
                &prepared.snapshot_sha256,
                vec![ChunkReview {
                    chunk_index: 1,
                    review: result.clone()
                }]
            )
            .is_err()
        );
        result.findings[0].line = Some(99);
        assert!(validate_findings(&prepared, &result).is_err());
        result.findings[0].line = None;
        result.findings[0].path = "unrelated".into();
        assert!(validate_findings(&prepared, &result).is_err());
        let changed = FakePr {
            calls: AtomicUsize::new(0),
            changing: true,
        };
        assert!(prepare_pr(&config, &changed).await.is_err());
        config.review.max_diff_bytes = 10;
        assert!(
            prepare_pr(
                &config,
                &FakePr {
                    calls: AtomicUsize::new(0),
                    changing: false
                }
            )
            .await
            .unwrap_err()
            .downcast_ref::<review::DiffTotalLimit>()
            .is_some()
        );
    }

    #[tokio::test]
    async fn local_preparation_loads_configured_context_from_head() {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            let status = Command::new("git")
                .current_dir(dir.path())
                .args(args)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(status.success());
        };
        run(&["init", "-q"]);
        std::fs::write(dir.path().join("AGENTS.md"), "Use checked arithmetic.\n").unwrap();
        std::fs::write(dir.path().join("a.rs"), "old\n").unwrap();
        run(&["add", "."]);
        run(&[
            "-c",
            "user.name=Cururu Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "fixture",
        ]);
        std::fs::write(dir.path().join("a.rs"), "new\n").unwrap();
        std::fs::write(dir.path().join("AGENTS.md"), "uncommitted change\n").unwrap();
        let mut config = AppConfig::from_local_env().unwrap();
        config.review.max_diff_bytes = 10_000;
        config.review.chunk_bytes = 10_000;
        let without = prepare_local_with_context(&config, dir.path(), None)
            .await
            .unwrap();
        assert!(without.repository_context.is_none());
        config.context.conventions = vec!["AGENTS.md".into()];
        let with = prepare_local_with_context(&config, dir.path(), None)
            .await
            .unwrap();
        let context = serde_json::to_string(&with.repository_context).unwrap();
        // Context comes from HEAD, not from the working tree.
        assert!(context.contains("Use checked arithmetic."), "{context}");
        assert!(!context.contains("uncommitted change"));
        assert_ne!(with.snapshot_sha256, without.snapshot_sha256);
    }

    #[tokio::test]
    async fn local_range_context_comes_from_the_base_tip_not_the_merge_base() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .current_dir(dir.path())
                .args(args)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(output.status.success(), "git {args:?} failed");
            output
        };
        let commit = |message: &str| {
            git(&["add", "."]);
            git(&[
                "-c",
                "user.name=Cururu Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-qm",
                message,
            ]);
            String::from_utf8(git(&["rev-parse", "HEAD"]).stdout)
                .unwrap()
                .trim()
                .to_string()
        };
        git(&["init", "-q"]);
        std::fs::write(dir.path().join("AGENTS.md"), "old rules\n").unwrap();
        std::fs::write(dir.path().join("a.rs"), "old\n").unwrap();
        let merge_base = commit("base");
        std::fs::write(dir.path().join("a.rs"), "new\n").unwrap();
        let head = commit("feature change");
        // The target branch moves on after the divergence: its tip holds
        // instructions the feature branch never had.
        std::fs::write(dir.path().join("AGENTS.md"), "new rules\n").unwrap();
        let base = commit("target update");
        let range = LocalRange {
            base,
            merge_base,
            head,
        };
        let mut config = AppConfig::from_local_env().unwrap();
        config.review.max_diff_bytes = 10_000;
        config.review.chunk_bytes = 10_000;
        config.context.conventions = vec!["AGENTS.md".into()];
        let prepared = prepare_local_with_context(&config, dir.path(), Some(&range))
            .await
            .unwrap();
        let context = serde_json::to_string(&prepared.repository_context).unwrap();
        assert!(context.contains("new rules"), "{context}");
        assert!(!context.contains("old rules"), "{context}");
    }

    #[test]
    fn only_findings_failing_exclusively_on_the_anchor_are_dropped() {
        let config = AppConfig::from_local_env().unwrap();
        let prepared = prepare(
            &config,
            "diff --git a/a b/a\n@@ -1 +1 @@\n-old\n+new\n",
            "head".into(),
            "local",
        )
        .unwrap();
        let finding = |severity: &str, line: Option<u32>| cururu_core::ReviewFinding {
            severity: severity.into(),
            path: "a".into(),
            line,
            title: "issue".into(),
            message: "evidence".into(),
            suggestion: String::new(),
            confidence: 0.9,
            suggested_change: None,
            source: None,
            rule: None,
        };
        let mut review = cururu_core::ReviewResult {
            model: "fixture".into(),
            files_reviewed: 1,
            summary: String::new(),
            findings: vec![
                finding("high", Some(99)),
                finding("bogus", Some(99)),
                finding("high", Some(1)),
            ],
        };
        let dropped = drop_findings_outside_diff(&prepared, &mut review);
        assert_eq!(dropped, 1);
        assert_eq!(review.findings.len(), 2);
        let error = format!(
            "{:#}",
            validate_chunk_findings(&prepared, &prepared.chunks[0], &review).unwrap_err()
        );
        assert!(error.contains("severity"), "{error}");
    }

    struct CodebaseScm;

    #[async_trait::async_trait]
    impl ScmProvider for CodebaseScm {
        async fn fetch_head_sha(&self) -> anyhow::Result<String> {
            Ok("head".into())
        }
        async fn fetch_base_sha(&self) -> anyhow::Result<String> {
            Ok("head".into())
        }
        async fn fetch_diff_with_limit(&self, _: usize) -> anyhow::Result<(String, bool)> {
            anyhow::bail!("a codebase review has no change-request diff")
        }
        async fn list_repository_paths_at_revision(&self, _: &str) -> anyhow::Result<Vec<String>> {
            Ok(vec!["a.txt".into(), "empty.txt".into(), "odd\nname".into()])
        }
        async fn fetch_file_at_ref(&self, path: &str, _: &str) -> anyhow::Result<String> {
            Ok(if path == "a.txt" {
                "text\n".into()
            } else {
                String::new()
            })
        }
    }

    #[tokio::test]
    async fn codebase_snapshot_includes_paths_left_out_by_collection() {
        let mut config = AppConfig::from_local_env().unwrap();
        config.review.max_diff_bytes = 10_000;
        config.review.chunk_bytes = 10_000;
        let revision = "a".repeat(40);
        let first = prepare_codebase(&config, &CodebaseScm, revision.clone(), &[])
            .await
            .unwrap();
        assert_eq!(first.ignored_paths, Vec::<String>::new());
        assert_eq!(first.unreviewable_paths, ["odd\nname"]);
        // Ignoring an empty file changes the reported scope even though the
        // file produces no diff, so the snapshot must change too.
        let mut ignore = globset::GlobSetBuilder::new();
        ignore.add(globset::Glob::new("empty.txt").unwrap());
        config.review.ignore = ignore.build().unwrap();
        let second = prepare_codebase(&config, &CodebaseScm, revision, &[])
            .await
            .unwrap();
        assert_eq!(second.ignored_paths, ["empty.txt"]);
        assert_eq!(second.unreviewable_paths, ["odd\nname"]);
        assert_ne!(first.snapshot_sha256, second.snapshot_sha256);
    }

    struct RetryAgent {
        calls: AtomicUsize,
        usage: cururu_engine::ReviewUsage,
    }

    #[async_trait::async_trait]
    impl cururu_engine::ReviewAgent for RetryAgent {
        async fn review_chunk(
            &self,
            chunk: &cururu_core::DiffChunk,
        ) -> anyhow::Result<cururu_engine::ChunkResult> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(cururu_engine::ChunkResult {
                review: cururu_core::ReviewResult {
                    model: "fixture".into(),
                    files_reviewed: if call == 0 { 0 } else { chunk.files.len() },
                    summary: String::new(),
                    findings: Vec::new(),
                },
                usage: Some(self.usage.clone()),
            })
        }
    }

    #[tokio::test]
    async fn chunk_retry_adds_both_attempts_usage() {
        let config = AppConfig::from_local_env().unwrap();
        let prepared = prepare(
            &config,
            "diff --git a/a b/a\n@@ -1 +1 @@\n-old\n+new\n",
            "head".into(),
            "local",
        )
        .unwrap();
        let agent = RetryAgent {
            calls: AtomicUsize::new(0),
            usage: cururu_engine::ReviewUsage {
                prompt_tokens: 7,
                completion_tokens: 5,
                total_tokens: 12,
                cached_tokens: 1,
                reasoning_tokens: 2,
                cost: Some(0.25),
            },
        };
        let checked = review_chunks_checked(&agent, &prepared, &prepared.chunks, &[])
            .await
            .unwrap();
        assert_eq!(agent.calls.load(Ordering::SeqCst), 2);
        let usage = checked[0].result.usage.as_ref().unwrap();
        assert_eq!(usage.prompt_tokens, 14);
        assert_eq!(usage.completion_tokens, 10);
        assert_eq!(usage.total_tokens, 24);
        assert_eq!(usage.cached_tokens, 2);
        assert_eq!(usage.reasoning_tokens, 4);
        assert_eq!(usage.cost, Some(0.5));
    }

    struct CutOffAgent {
        calls: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl cururu_engine::ReviewAgent for CutOffAgent {
        async fn review_chunk(
            &self,
            chunk: &cururu_core::DiffChunk,
        ) -> anyhow::Result<cururu_engine::ChunkResult> {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(cururu_engine::InvalidReviewOutput {
                    finish_reason: "length".into(),
                }
                .into());
            }
            Ok(cururu_engine::ChunkResult {
                review: cururu_core::ReviewResult {
                    model: "fixture".into(),
                    files_reviewed: chunk.files.len(),
                    summary: String::new(),
                    findings: Vec::new(),
                },
                usage: Some(cururu_engine::ReviewUsage {
                    prompt_tokens: 7,
                    completion_tokens: 5,
                    total_tokens: 12,
                    cached_tokens: 0,
                    reasoning_tokens: 0,
                    cost: Some(0.25),
                }),
            })
        }
    }

    #[tokio::test]
    async fn cut_off_retry_reports_usage_as_incomplete() {
        let config = AppConfig::from_local_env().unwrap();
        let prepared = prepare(
            &config,
            "diff --git a/a b/a\n@@ -1 +1 @@\n-old\n+new\n",
            "head".into(),
            "local",
        )
        .unwrap();
        let agent = CutOffAgent {
            calls: AtomicUsize::new(0),
        };
        let checked = review_chunks_checked(&agent, &prepared, &prepared.chunks, &[])
            .await
            .unwrap();
        assert_eq!(agent.calls.load(Ordering::SeqCst), 2);
        // The cut-off attempt was billed too, so the retry alone is not the
        // chunk's total.
        assert!(checked[0].result.usage.is_none());
    }

    #[test]
    fn cross_reference_reserve_does_not_cut_a_line_that_fits_the_chunk() {
        let mut config = AppConfig::from_local_env().unwrap();
        config.review.chunk_bytes = 1000;
        config.review.max_diff_bytes = 100_000;
        let long_line = "x".repeat(900);
        let files = [
            ChangedFile {
                path: "big.json".into(),
                patch: format!(
                    "diff --git a/big.json b/big.json\n@@ -1 +1 @@\n-old\n+{long_line}\n"
                ),
                right_lines: vec![1],
            },
            ChangedFile {
                path: "small.rs".into(),
                patch: "diff --git a/small.rs b/small.rs\n@@ -1 +1 @@\n-old\n+new\n".into(),
                right_lines: vec![1],
            },
        ];
        let reduced = 1000 - cururu_core::cross_reference_reserve(1000);
        assert!(
            files.iter().map(|file| file.patch.len() + 1).sum::<usize>() > 1000,
            "the reserve only applies to a multi-chunk change"
        );
        assert!(files[0].patch.len() > reduced && files[0].patch.len() <= 1000);
        let (chunks, truncated) = build_chunks(&config, &files);
        assert!(truncated.is_empty(), "{truncated:?}");
        let text: String = chunks.iter().map(|chunk| chunk.text.as_str()).collect();
        assert!(text.contains(&long_line), "the line was cut");
    }

    #[test]
    fn local_context_is_pinned_to_the_prepared_revision() {
        let config = AppConfig::from_local_env().unwrap();
        let prepared = prepare(
            &config,
            "diff --git a/a b/a\n@@ -1 +1 @@\n-old\n+new\n",
            "0123456789abcdef0123456789abcdef01234567".into(),
            "local",
        )
        .unwrap();
        assert_eq!(
            context_revision(&prepared, None),
            "0123456789abcdef0123456789abcdef01234567"
        );
        let range = LocalRange {
            base: "b".repeat(40),
            merge_base: "m".repeat(40),
            head: "h".repeat(40),
        };
        assert_eq!(context_revision(&prepared, Some(&range)), range.base);
    }

    #[test]
    fn local_preparation_reads_tracked_changes_not_untracked_files() {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            let status = Command::new("git")
                .current_dir(dir.path())
                .args(args)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(status.success());
        };
        run(&["init", "-q"]);
        std::fs::write(dir.path().join("a.txt"), "old\n").unwrap();
        run(&["add", "a.txt"]);
        run(&[
            "-c",
            "user.name=Cururu Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "fixture",
        ]);
        std::fs::write(dir.path().join("a.txt"), "staged\n").unwrap();
        run(&["add", "a.txt"]);
        std::fs::write(dir.path().join("a.txt"), "unstaged\n").unwrap();
        std::fs::write(dir.path().join("untracked.txt"), "private\n").unwrap();
        let mut config = AppConfig::from_local_env().unwrap();
        config.review.max_diff_bytes = 1000;
        config.review.chunk_bytes = 1000;
        let result = prepare_local(&config, dir.path(), None).unwrap();
        assert_eq!(result.files.len(), 1);
        assert!(result.files[0].patch.contains("+unstaged"));
        assert!(!result.files[0].patch.contains("private"));
        assert_eq!(result.diff_sha256.len(), 64);
        config.review.max_diff_bytes = 5;
        assert!(prepare_local(&config, dir.path(), None).is_err());
        assert!(
            prepare(
                &config,
                "diff --git \"a/a\" \"b/a\"\n",
                "head".into(),
                "local"
            )
            .is_err()
        );
    }
}

#[cfg(test)]
mod incremental_chunk_tests {
    use super::*;

    fn file(path: &str, added: &str) -> ChangedFile {
        ChangedFile {
            path: path.into(),
            patch: format!(
                "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1 +1,2 @@\n context\n+{added}\n"
            ),
            right_lines: vec![1, 2],
        }
    }

    #[test]
    fn incremental_chunks_say_where_unchanged_files_use_changed_names() {
        let config = AppConfig::from_local_env().unwrap();
        let changed = [file(
            "src/total.rs",
            "fn compute_total(items: &[u32]) -> u32 {",
        )];
        let unchanged = [file("src/report.rs", "let sum = compute_total(&items);")];
        let (chunks, cut) = build_incremental_chunks(&config, &changed, &unchanged);
        assert_eq!(cut, Vec::<String>::new());
        assert_eq!(chunks.len(), 1, "unchanged files are never sent");
        assert_eq!(chunks[0].files, ["src/total.rs"]);
        assert!(!chunks[0].text.contains("diff --git a/src/report.rs"));
        assert!(
            chunks[0].text.contains("`compute_total`: src/report.rs:2"),
            "{}",
            chunks[0].text
        );
        let (chunks, cut) = build_incremental_chunks(&config, &[], &unchanged);
        assert!(
            chunks.is_empty() && cut.is_empty(),
            "a carry-over builds no chunks"
        );
    }
}

#[cfg(test)]
mod model_tests {
    use super::*;

    fn prepared_with_two_chunks() -> PreparedReview {
        let config = AppConfig::from_local_env().unwrap();
        let diff = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-old\n+new\n\
diff --git a/b.rs b/b.rs\n--- a/b.rs\n+++ b/b.rs\n@@ -1 +1 @@\n-old\n+new\n";
        let mut prepared = prepare(&config, diff, "head".into(), "local").unwrap();
        assert_eq!(prepared.chunks.len(), 1);
        let mut second = prepared.chunks[0].clone();
        second.index = 1;
        second.files = vec!["b.rs".into()];
        prepared.chunks[0].files = vec!["a.rs".into()];
        prepared.chunks.push(second);
        prepared
    }

    fn review(model: &str, path: &str) -> cururu_core::ReviewResult {
        cururu_core::ReviewResult {
            model: model.into(),
            files_reviewed: 1,
            summary: "ok".into(),
            findings: vec![cururu_core::ReviewFinding {
                severity: "high".into(),
                path: path.into(),
                line: Some(1),
                title: "issue".into(),
                message: "evidence".into(),
                suggestion: "guidance".into(),
                confidence: 0.99,
                suggested_change: None,
                source: None,
                rule: None,
            }],
        }
    }

    #[test]
    fn a_single_chunk_keeps_the_reported_model() {
        let config = AppConfig::from_local_env().unwrap();
        let prepared = prepare(
            &config,
            "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-old\n+new\n",
            "head".into(),
            "local",
        )
        .unwrap();
        assert_eq!(prepared.chunks.len(), 1);
        let result = assemble_review(
            &prepared,
            &prepared.snapshot_sha256,
            vec![ChunkReview {
                chunk_index: 0,
                review: review("provider/only-one", "a.rs"),
            }],
        )
        .unwrap();
        assert_eq!(result.model, "provider/only-one");
        assert!(!result.summary.contains("Model per chunk"));
    }

    #[test]
    fn one_chunk_keeps_the_reported_model() {
        let prepared = prepared_with_two_chunks();
        let result = assemble_review(
            &prepared,
            &prepared.snapshot_sha256,
            vec![
                ChunkReview {
                    chunk_index: 0,
                    review: review("opencode-go/deepseek-v4.1-flash", "a.rs"),
                },
                ChunkReview {
                    chunk_index: 1,
                    review: review("opencode-go/deepseek-v4.1-flash", "b.rs"),
                },
            ],
        )
        .unwrap();
        assert_eq!(result.model, "opencode-go/deepseek-v4.1-flash");
        assert!(!result.summary.contains("Model per chunk"));
    }

    #[test]
    fn distinct_chunk_models_report_mixed_with_per_chunk_detail() {
        let prepared = prepared_with_two_chunks();
        let result = assemble_review(
            &prepared,
            &prepared.snapshot_sha256,
            vec![
                ChunkReview {
                    chunk_index: 0,
                    review: review("provider/one", "a.rs"),
                },
                ChunkReview {
                    chunk_index: 1,
                    review: review("provider/two", "b.rs"),
                },
            ],
        )
        .unwrap();
        assert_eq!(result.model, "mixed");
        assert!(
            result
                .summary
                .contains("chunk 0: provider/one; chunk 1: provider/two"),
            "{}",
            result.summary
        );
        assert_eq!(result.findings.len(), 2);
    }

    #[test]
    fn a_missing_model_falls_back_to_external_agent() {
        let prepared = prepared_with_two_chunks();
        let result = assemble_review(
            &prepared,
            &prepared.snapshot_sha256,
            vec![
                ChunkReview {
                    chunk_index: 0,
                    review: review("  ", "a.rs"),
                },
                ChunkReview {
                    chunk_index: 1,
                    review: review("", "b.rs"),
                },
            ],
        )
        .unwrap();
        assert_eq!(result.model, "external-agent");
    }
}

#[cfg(test)]
mod conflict_tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) -> std::process::Output {
        std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .unwrap()
    }

    fn git_ok(dir: &Path, args: &[&str]) {
        let output = git(dir, args);
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn init_repo(dir: &Path) {
        git_ok(dir, &["init", "-q"]);
        git_ok(dir, &["config", "user.email", "test@example.invalid"]);
        git_ok(dir, &["config", "user.name", "Cururu Test"]);
    }

    #[test]
    fn unmerged_index_fails_with_the_conflicting_paths() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        std::fs::write(dir.path().join("a.txt"), "base\n").unwrap();
        git_ok(dir.path(), &["add", "a.txt"]);
        git_ok(dir.path(), &["commit", "-qm", "base"]);
        std::fs::write(dir.path().join("a.txt"), "stashed\n").unwrap();
        git_ok(dir.path(), &["stash", "push", "-qm", "wip"]);
        std::fs::write(dir.path().join("a.txt"), "committed\n").unwrap();
        git_ok(dir.path(), &["commit", "-qam", "committed"]);
        let pop = git(dir.path(), &["stash", "pop"]);
        assert!(!pop.status.success(), "stash pop should conflict");
        std::fs::write(
            dir.path().join("a.txt"),
            "<<<<<<< Updated upstream\ncommitted\n=======\nstashed\n>>>>>>> Stashed changes\n",
        )
        .unwrap();
        let config = AppConfig::from_local_env().unwrap();
        let error = prepare_local(&config, dir.path(), None)
            .unwrap_err()
            .to_string();
        assert!(error.contains("conflitos de merge"), "{error}");
        assert!(error.contains("a.txt"), "{error}");
        assert!(error.contains("git add"), "{error}");
    }

    #[test]
    fn committed_conflict_markers_warn_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        std::fs::write(dir.path().join("a.txt"), "base\n").unwrap();
        git_ok(dir.path(), &["add", "a.txt"]);
        git_ok(dir.path(), &["commit", "-qm", "base"]);
        std::fs::write(
            dir.path().join("a.txt"),
            "<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> other\n",
        )
        .unwrap();
        git_ok(dir.path(), &["commit", "-qam", "markers"]);
        let config = AppConfig::from_local_env().unwrap();
        let range = resolve_local_range(dir.path(), "HEAD^", Some("HEAD")).unwrap();
        let prepared = prepare_local(&config, dir.path(), Some(&range)).unwrap();
        assert_eq!(prepared.files.len(), 1);
        assert!(
            prepared
                .warnings
                .iter()
                .any(|warning| warning.contains("a.txt")
                    && warning.contains("marcadores de conflito")),
            "{:?}",
            prepared.warnings
        );
        // The snapshot binds the warning: reassembling from a fresh prepare
        // keeps the same hash.
        let fresh = prepare_local(&config, dir.path(), Some(&range)).unwrap();
        assert_eq!(fresh.snapshot_sha256, prepared.snapshot_sha256);
        let review = cururu_core::ReviewResult {
            model: "fixture".into(),
            files_reviewed: 1,
            summary: "ok".into(),
            findings: vec![],
        };
        assemble_review(
            &prepared,
            &prepared.snapshot_sha256,
            vec![ChunkReview {
                chunk_index: 0,
                review,
            }],
        )
        .unwrap();
    }
}
