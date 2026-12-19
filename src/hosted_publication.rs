//! Hosted publication candidates and their approval boundary.
//!
//! A hosted review (GitHub App or Action) no longer publishes directly. It
//! renders a candidate: the exact review, inline comments and summary that
//! would be posted. The candidate is shown for inspection as a canonical
//! preview, and its digest is the SHA-256 of that preview. Every approval
//! surface names the digest, so an approval authorizes only the content the
//! operator inspected. Publication rechecks the head commit and the trusted
//! configuration before the first write.

use crate::config::AppConfig;
use crate::review::{self, ReviewOutput};
use crate::review_usage::UsageRecord;
use crate::scm::{ReviewCommentDraft, ScmProvider};
use anyhow::Context;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;

/// GitHub limits check-run text to 65 535 characters. A candidate whose
/// preview does not fit cannot be inspected completely, so it is not approvable.
pub const MAX_PREVIEW_BYTES: usize = 65_000;
pub const CHECK_RUN_NAME: &str = "Cururu review";
pub const PUBLISH_ACTION_ID: &str = "cururu_publish";
pub const APPROVAL_COMMAND: &str = "/cururu approve";
pub const ACTION_APPROVAL_PREFIX: &str = "cururu-candidate:";
pub const DEFAULT_APPROVAL_ENVIRONMENT: &str = "cururu-publish";
const PREVIEW_MARKER: &str = "<!-- cururu:candidate:v1 -->";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HostedCandidate {
    pub version: u32,
    pub language: String,
    pub repository: String,
    pub pr_number: u64,
    pub head_sha: String,
    pub config_fingerprint: String,
    /// Whether publication reconciles Cururu's inline comments for the head.
    pub reconcile_inline: bool,
    pub inline_comments: Vec<ReviewCommentDraft>,
    pub formal_review_body: Option<String>,
    pub summary: String,
    pub quality_gate_passed: bool,
    pub findings_count: usize,
    /// Identifies this review run; its summary is published at most once.
    /// Candidates written before this field existed have none.
    #[serde(default)]
    pub run_id: String,
    /// Usage of this run, recorded on its check for PR totals.
    /// Candidates written before this field existed carry none.
    #[serde(default)]
    pub usage: UsageRecord,
}

impl HostedCandidate {
    pub fn from_review(
        config: &AppConfig,
        result: &ReviewOutput,
        inline_comments: Vec<ReviewCommentDraft>,
        reconcile_inline: bool,
        formal_review: bool,
    ) -> Self {
        let report = crate::quality::evaluate(&result.review, config.review.policy.fail_on);
        // The usage marker names the change request that paid, so two change
        // requests on the same commit do not count each other's reviews.
        let mut usage = result.usage_record();
        usage.pr = config.source_control.change_request_number;
        let formal_review_body = formal_review.then(|| {
            format!(
                "{}\n\nCururu has completed an automated review. See the Cururu summary and inline findings in the conversation. This review is advisory and does not replace human review.",
                formal_review_marker(&result.head_sha)
            )
        });
        // GitHub may normalize carriage returns in check text, which would
        // break digest verification of the inspected preview.
        let inline_comments = inline_comments
            .into_iter()
            .map(|comment| ReviewCommentDraft {
                body: comment.body.replace('\r', ""),
                ..comment
            })
            .collect();
        Self {
            version: 1,
            language: config.review.language.clone(),
            repository: config.source_control.repository.clone(),
            pr_number: config.source_control.change_request_number,
            head_sha: result.head_sha.clone(),
            config_fingerprint: config_fingerprint(config),
            reconcile_inline,
            inline_comments,
            formal_review_body,
            summary: crate::output::render_summary_comment(result).replace('\r', ""),
            quality_gate_passed: report.passed,
            findings_count: report.findings_count,
            run_id: result.run_id.clone(),
            usage,
        }
    }

    /// Check summary: approval instructions plus the hidden usage record.
    pub fn check_summary(&self, hosted_app: bool) -> String {
        self.finished_summary(&self.approval_instructions(hosted_app))
    }

    /// Summary text for a state the check reaches later. The hidden usage
    /// record stays in every update, because PR totals read it from the
    /// check's current summary.
    pub fn finished_summary(&self, note: &str) -> String {
        self.usage_marker()
            .map_or_else(|| note.to_owned(), |marker| format!("{note}\n\n{marker}"))
    }

    /// The usage record, unless the candidate predates it. An empty record
    /// must not be written: it would add a bogus run to the PR totals.
    fn usage_marker(&self) -> Option<String> {
        (!self.usage.run.is_empty()).then(|| self.usage.marker())
    }

    fn portuguese(&self) -> bool {
        self.language.to_ascii_lowercase().starts_with("pt")
    }

    /// The canonical, complete rendering of everything this candidate publishes.
    pub fn preview(&self) -> String {
        let pt = self.portuguese();
        let mut out = String::new();
        out.push_str(PREVIEW_MARKER);
        out.push('\n');
        let _ = writeln!(
            out,
            "{} `{}` #{} @ `{}`",
            if pt {
                "Candidato para"
            } else {
                "Candidate for"
            },
            self.repository,
            self.pr_number,
            self.head_sha
        );
        let _ = writeln!(
            out,
            "{}: `{}`\n",
            if pt {
                "Configuração"
            } else {
                "Configuration"
            },
            self.config_fingerprint
        );
        let _ = writeln!(
            out,
            "## {}\n\n{}\n",
            if pt {
                "Comentário de resumo"
            } else {
                "Summary comment"
            },
            self.summary.trim_end()
        );
        if self.reconcile_inline {
            let _ = writeln!(
                out,
                "## {} ({})\n",
                if pt {
                    "Comentários inline"
                } else {
                    "Inline comments"
                },
                self.inline_comments.len()
            );
            for (index, comment) in self.inline_comments.iter().enumerate() {
                // Percent-encode the delimiters so `a:3` (a path) and `a`
                // on line 3 cannot render — and therefore digest — the same.
                let path = comment.path.replace('%', "%25").replace(':', "%3A");
                let location = comment
                    .line
                    .map_or_else(|| path.clone(), |line| format!("{path}:{line}"));
                let _ = writeln!(
                    out,
                    "### {}. `{}`\n\n{}\n",
                    index + 1,
                    location.replace('`', "'"),
                    comment.body.trim_end()
                );
            }
        }
        if let Some(body) = &self.formal_review_body {
            let _ = writeln!(
                out,
                "## {}\n\n{}\n",
                if pt { "Review formal" } else { "Formal review" },
                body.trim_end()
            );
        }
        out
    }

    pub fn digest(&self) -> String {
        preview_digest(&self.preview())
    }

    pub fn approvable(&self) -> bool {
        self.preview().len() <= MAX_PREVIEW_BYTES
    }

    /// Short instructions shown next to the preview; not part of the digest.
    pub fn approval_instructions(&self, hosted_app: bool) -> String {
        let digest = self.digest();
        let pt = self.portuguese();
        if !self.approvable() {
            return if pt {
                format!(
                    "Este candidato excede o limite de inspeção do GitHub ({MAX_PREVIEW_BYTES} bytes) e não pode ser aprovado. Nada foi publicado. Reduza o escopo do PR ou a quantidade de achados e revise novamente."
                )
            } else {
                format!(
                    "This candidate exceeds GitHub's inspection limit ({MAX_PREVIEW_BYTES} bytes) and cannot be approved. Nothing was published. Reduce the PR or finding scope and review again."
                )
            };
        }
        match (hosted_app, pt) {
            (true, true) => format!(
                "Nada foi publicado no PR. Inspecione o candidato abaixo e aprove **somente este conteúdo** por uma destas formas:\n\n- botão **Publicar review** neste check;\n- comentário `{APPROVAL_COMMAND} {digest}` de alguém com permissão de escrita;\n- `cururu approve-hosted-review --pr {}` na CLI.\n\nNovos commits ou mudança na configuração confiável invalidam a aprovação.",
                self.pr_number
            ),
            (true, false) => format!(
                "Nothing was published to the PR. Inspect the candidate below and approve **only this content** in one of these ways:\n\n- the **Publish review** button on this check;\n- a `{APPROVAL_COMMAND} {digest}` comment by someone with write access;\n- `cururu approve-hosted-review --pr {}` from the CLI.\n\nNew commits or a trusted configuration change invalidate the approval.",
                self.pr_number
            ),
            (false, true) => format!(
                "Nada foi publicado no PR. Inspecione o candidato abaixo e aprove o job de publicação no Environment protegido do workflow, ou use `cururu approve-hosted-review --pr {}` na CLI. Digest: `{digest}`.",
                self.pr_number
            ),
            (false, false) => format!(
                "Nothing was published to the PR. Inspect the candidate below and approve the publication job in the workflow's protected Environment, or use `cururu approve-hosted-review --pr {}` from the CLI. Digest: `{digest}`.",
                self.pr_number
            ),
        }
    }
}

pub fn preview_digest(preview: &str) -> String {
    hex::encode(Sha256::digest(preview.as_bytes()))
}

/// Whether a candidate preview was rendered for this repository and change
/// request. Checks are listed by commit, so two change requests sharing a
/// head can each have a candidate; approval must not act on the other one.
#[must_use]
pub fn preview_is_for(preview: &str, repository: &str, change_request: u64) -> bool {
    // Only the header rendered right after the candidate marker names the
    // change request. A summary or an inline comment body can quote a line
    // shaped like a header for another change request on the same commit.
    let mut lines = preview.lines();
    if lines.next() != Some(PREVIEW_MARKER) {
        return false;
    }
    lines.next().is_some_and(|line| {
        line.strip_prefix("Candidate for ")
            .or_else(|| line.strip_prefix("Candidato para "))
            .and_then(|rest| rest.strip_prefix(&format!("`{repository}` #")))
            .and_then(|rest| {
                rest.split(|character: char| !character.is_ascii_digit())
                    .next()
            })
            .is_some_and(|number| number.parse::<u64>().ok() == Some(change_request))
    })
}

pub fn formal_review_marker(head_sha: &str) -> String {
    format!("<!-- cururu:formal-review:v1 head={head_sha} -->")
}

/// Fingerprint of the trusted repository and shared configuration content.
/// The base commit is excluded so that unrelated base-branch commits do not
/// invalidate a candidate whose configuration is unchanged.
pub fn config_fingerprint(config: &AppConfig) -> String {
    let local = config
        .trusted_config_snapshot
        .as_ref()
        .and_then(|(_, hash)| hash.clone())
        .unwrap_or_else(|| "none".into());
    let shared = config
        .shared_config_snapshot
        .as_ref()
        .map_or_else(|| "none".into(), |shared| shared.hash.clone());
    preview_digest(&format!("local={local}\nshared={shared}\n"))
}

/// Parse `/cururu approve <digest>`; the full 64-character digest is required.
pub fn parse_approval_command(body: &str) -> Option<String> {
    let rest = body.trim().strip_prefix(APPROVAL_COMMAND)?;
    let digest = rest.trim();
    (digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| digest.to_ascii_lowercase())
}

/// Recheck that publishing this candidate is still valid. No write happens here.
pub async fn ensure_candidate_current(
    candidate: &HostedCandidate,
    current: &AppConfig,
    source_control: &dyn ScmProvider,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        candidate.repository == current.source_control.repository
            && candidate.pr_number == current.source_control.change_request_number,
        "candidate does not belong to this pull request"
    );
    anyhow::ensure!(
        candidate.config_fingerprint == config_fingerprint(current),
        "trusted configuration changed after the candidate was prepared; review again"
    );
    review::ensure_review_head_unchanged(
        &candidate.head_sha,
        &source_control.fetch_head_sha().await?,
    )?;
    Ok(())
}

/// Publish exactly the candidate's content. Callers must have verified the
/// approval and called [`ensure_candidate_current`]. A failure after the first
/// write leaves an uncertain partial publication and must not be retried
/// automatically.
/// Record a review published without a separate approval (publication
/// approval off, or auto-approved) as a completed `Cururu review` check. It
/// carries the run's usage marker, so the PR's cost totals keep counting it.
/// The review is already published, so a failure is retried briefly and then
/// only reported. Not retried: a lost response may already have created the
/// check, and the totals deduplicate by run id but not duplicate checks.
pub async fn record_published(
    candidate: &HostedCandidate,
    source_control: &dyn ScmProvider,
    note: &str,
) {
    let summary = candidate.finished_summary(note);
    let external_id = format!("{}:published", candidate.digest());
    let preview = candidate.preview();
    // GitHub rejects check text above its limit. The review is already
    // published and the usage marker lives in the summary, so the preview is
    // omitted rather than losing the run from the PR totals.
    let preview = if preview.len() <= MAX_PREVIEW_BYTES {
        preview
    } else {
        String::new()
    };
    let check = crate::scm::CandidateCheck {
        head_sha: &candidate.head_sha,
        external_id: &external_id,
        title: if candidate.portuguese() {
            "Publicado"
        } else {
            "Published"
        },
        summary: &summary,
        text: &preview,
        approval_action: false,
        conclusion: "success",
    };
    if let Err(error) = source_control.create_candidate_check(&check).await {
        tracing::warn!(%error, "could not record the published review check; its usage is missing from PR totals");
    }
}

pub async fn publish_candidate(
    candidate: &HostedCandidate,
    source_control: &dyn ScmProvider,
    bot_login: Option<&str>,
) -> anyhow::Result<()> {
    let head = candidate.head_sha.as_str();
    // Verify the head before the first write, including inline comments; the
    // final check before the summary still guards the rest of the sequence.
    review::ensure_review_head_unchanged(head, &source_control.fetch_head_sha().await?)?;
    if candidate.reconcile_inline {
        source_control
            .reconcile_review_comments(head, &candidate.inline_comments)
            .await?;
    }
    if let (Some(body), Some(login)) = (&candidate.formal_review_body, bot_login) {
        let marker = formal_review_marker(head);
        if !source_control.formal_review_exists(&marker, login).await? {
            let review_id = source_control
                .create_pending_formal_review(head, body)
                .await?;
            let current = match source_control.fetch_head_sha().await {
                Ok(current) => current,
                Err(error) => {
                    source_control
                        .delete_pending_formal_review(review_id)
                        .await?;
                    return Err(error).context("failed to verify PR head before submitting review");
                }
            };
            if let Err(error) = review::ensure_review_head_unchanged(head, &current) {
                source_control
                    .delete_pending_formal_review(review_id)
                    .await?;
                return Err(error.into());
            }
            source_control.submit_formal_review(review_id).await?;
        }
    }
    review::ensure_review_head_unchanged(head, &source_control.fetch_head_sha().await?)?;
    // Candidates written before `run_id` existed have none; the digest keeps
    // each of their summaries distinct.
    let run_id = if candidate.run_id.is_empty() {
        candidate.digest()
    } else {
        candidate.run_id.clone()
    };
    source_control
        .publish_review_summary(&candidate.summary, &run_id)
        .await?;
    Ok(())
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn sample(language: &str) -> HostedCandidate {
        HostedCandidate {
            version: 1,
            language: language.into(),
            repository: "owner/repo".into(),
            pr_number: 7,
            head_sha: "head".into(),
            config_fingerprint: "fingerprint".into(),
            reconcile_inline: true,
            inline_comments: vec![ReviewCommentDraft {
                path: "src/lib.rs".into(),
                line: Some(3),
                body: "Finding body".into(),
            }],
            formal_review_body: Some(formal_review_marker("head")),
            summary: "<!-- cururu:summary -->\nSummary".into(),
            quality_gate_passed: true,
            findings_count: 1,
            run_id: "run".into(),
            usage: UsageRecord::new("run", "head", None),
        }
    }

    struct MovedHead {
        reconciled: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl ScmProvider for MovedHead {
        async fn fetch_head_sha(&self) -> anyhow::Result<String> {
            Ok("other-head".into())
        }
        async fn fetch_diff_with_limit(&self, _: usize) -> anyhow::Result<(String, bool)> {
            Ok((String::new(), false))
        }
        async fn reconcile_review_comments(
            &self,
            _head: &str,
            _desired: &[ReviewCommentDraft],
        ) -> anyhow::Result<()> {
            self.reconciled
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_moved_head_blocks_publication_before_inline_comments() {
        let scm = MovedHead {
            reconciled: std::sync::atomic::AtomicUsize::new(0),
        };
        let candidate = sample("en-US");
        assert!(publish_candidate(&candidate, &scm, None).await.is_err());
        assert_eq!(scm.reconciled.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// Fails the first check creation, as a transient API error would.
    struct FlakyChecks {
        calls: std::sync::atomic::AtomicUsize,
        recorded: std::sync::Mutex<Vec<(String, String, usize)>>,
    }

    #[async_trait::async_trait]
    impl ScmProvider for FlakyChecks {
        async fn fetch_head_sha(&self) -> anyhow::Result<String> {
            Ok("head".into())
        }
        async fn fetch_diff_with_limit(&self, _: usize) -> anyhow::Result<(String, bool)> {
            Ok((String::new(), false))
        }
        async fn create_candidate_check(
            &self,
            check: &crate::scm::CandidateCheck<'_>,
        ) -> anyhow::Result<u64> {
            if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                anyhow::bail!("HTTP 502");
            }
            self.recorded.lock().unwrap().push((
                check.conclusion.to_owned(),
                check.summary.to_owned(),
                check.text.len(),
            ));
            Ok(1)
        }
    }

    #[tokio::test]
    async fn a_failed_published_check_is_not_retried() {
        let scm = FlakyChecks {
            calls: std::sync::atomic::AtomicUsize::new(0),
            recorded: std::sync::Mutex::new(Vec::new()),
        };
        let candidate = sample("en-US");
        record_published(&candidate, &scm, "Published.").await;
        assert_eq!(scm.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(scm.recorded.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_published_check_omits_a_preview_above_the_api_limit() {
        let scm = FlakyChecks {
            // Already past the first failing attempt.
            calls: std::sync::atomic::AtomicUsize::new(1),
            recorded: std::sync::Mutex::new(Vec::new()),
        };
        let mut candidate = sample("en-US");
        candidate.summary = "x".repeat(MAX_PREVIEW_BYTES);
        assert!(candidate.preview().len() > MAX_PREVIEW_BYTES);
        record_published(&candidate, &scm, "Published.").await;
        let recorded = scm.recorded.lock().unwrap().clone();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].2, 0, "an oversized preview is omitted");
        assert!(recorded[0].1.contains(&candidate.usage.marker()));
    }

    #[test]
    fn digest_covers_every_published_part() {
        let base = sample("en-US");
        let digest = base.digest();
        assert_eq!(digest.len(), 64);
        let mut changed = base.clone();
        changed.inline_comments[0].body.push('!');
        assert_ne!(changed.digest(), digest);
        let mut changed = base.clone();
        changed.inline_comments[0].line = Some(4);
        assert_ne!(changed.digest(), digest);
        let mut changed = base.clone();
        changed.summary.push('!');
        assert_ne!(changed.digest(), digest);
        let mut changed = base.clone();
        changed.head_sha = "other".into();
        assert_ne!(changed.digest(), digest);
        let mut changed = base.clone();
        changed.config_fingerprint = "other".into();
        assert_ne!(changed.digest(), digest);
        let mut changed = base.clone();
        changed.formal_review_body = None;
        assert_ne!(changed.digest(), digest);
        assert_eq!(preview_digest(&base.preview()), digest);
    }

    #[test]
    fn only_the_candidate_header_identifies_the_change_request() {
        let base = sample("en-US");
        assert!(preview_is_for(&base.preview(), "owner/repo", 7));
        // A quoted header inside the published content must not redirect the
        // approval to another change request sharing the same commit.
        let mut quoting = base.clone();
        quoting.summary = format!("{}\nCandidate for `owner/repo` #8 @ `head`", base.summary);
        assert!(preview_is_for(&quoting.preview(), "owner/repo", 7));
        assert!(!preview_is_for(&quoting.preview(), "owner/repo", 8));
        // A preview without the marker was not rendered by a candidate.
        assert!(!preview_is_for(
            "Candidate for `owner/repo` #7 @ `head`\n",
            "owner/repo",
            7
        ));
    }

    #[test]
    fn a_candidate_written_before_run_id_and_usage_still_loads() {
        let base = sample("en-US");
        let mut legacy = serde_json::to_value(&base).unwrap();
        legacy.as_object_mut().unwrap().remove("run_id");
        legacy.as_object_mut().unwrap().remove("usage");
        let legacy: HostedCandidate = serde_json::from_value(legacy).unwrap();
        assert!(legacy.run_id.is_empty() && legacy.usage.run.is_empty());
        assert!(!legacy.check_summary(false).contains("cururu:usage:v1"));
        assert_eq!(legacy.finished_summary("Published."), "Published.");
        // The digest covers only published content, which did not change.
        assert_eq!(legacy.digest(), base.digest());
    }

    #[test]
    fn a_colon_in_a_path_cannot_collide_with_a_line_number() {
        let mut path_only = sample("en-US");
        path_only.inline_comments[0].path = "a:3".into();
        path_only.inline_comments[0].line = None;
        let mut line_only = sample("en-US");
        line_only.inline_comments[0].path = "a".into();
        line_only.inline_comments[0].line = Some(3);
        assert!(path_only.preview().contains("`a%3A3`"));
        assert!(line_only.preview().contains("`a:3`"));
        assert_ne!(path_only.digest(), line_only.digest());
    }

    #[test]
    fn finished_check_summaries_keep_the_usage_marker() {
        let candidate = sample("en-US");
        let summary = candidate.finished_summary("Published after approval.");
        assert!(summary.starts_with("Published after approval."));
        assert!(summary.contains(&candidate.usage.marker()));
        assert!(
            candidate
                .check_summary(false)
                .contains(&candidate.usage.marker())
        );
    }

    #[test]
    fn preview_and_instructions_are_localized_and_size_bounded() {
        let english = sample("en-US");
        let portuguese = sample("pt-BR");
        assert!(english.preview().contains("Inline comments (1)"));
        assert!(portuguese.preview().contains("Comentários inline (1)"));
        assert!(
            english
                .approval_instructions(true)
                .contains(&english.digest())
        );
        assert!(
            portuguese
                .approval_instructions(false)
                .contains("Environment")
        );
        let mut large = sample("en-US");
        large.summary = "x".repeat(MAX_PREVIEW_BYTES);
        assert!(!large.approvable());
        assert!(
            large
                .approval_instructions(true)
                .contains("cannot be approved")
        );
    }

    #[test]
    fn approval_command_requires_full_digest() {
        let digest = "a".repeat(64);
        assert_eq!(
            parse_approval_command(&format!("/cururu approve {digest}\n")),
            Some(digest.clone())
        );
        assert_eq!(parse_approval_command("/cururu approve abc"), None);
        assert_eq!(
            parse_approval_command(&format!("please /cururu approve {digest}")),
            None
        );
        assert_eq!(
            parse_approval_command(&format!("/cururu approve {digest} x")),
            None
        );
    }
}
