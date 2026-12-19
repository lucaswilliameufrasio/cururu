use async_trait::async_trait;
use serde::Deserialize;

pub use cururu_core::{
    FindingAnnotation, PriorReviewComment, PriorReviewFeedback, ReviewCommentDraft,
};

#[derive(Debug, Deserialize)]
pub struct ScmIdentity {
    pub login: String,
    #[serde(rename = "type")]
    pub kind: String,
}

/// One committed tree entry a review can consider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepositoryEntry {
    pub path: String,
    /// The blob object id, when the adapter reports one.
    pub id: Option<String>,
    pub kind: RepositoryEntryKind,
    /// Exact content size in bytes, when the adapter reports it.
    pub size: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepositoryEntryKind {
    /// A regular file whose content can be read as text.
    Blob,
    /// A gitlink: a submodule commit, not a file.
    Gitlink,
}

/// Result of reading one repository blob within a byte budget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlobContent {
    Text(String),
    /// The blob does not fit the remaining budget; it is reported, not read.
    TooLarge,
    /// The blob is not UTF-8 text.
    NotText,
}

#[derive(Debug, Deserialize)]
pub struct ReviewComment {
    pub id: u64,
    #[serde(default)]
    pub in_reply_to_id: Option<u64>,
    pub body: Option<String>,
    pub user: Option<ScmIdentity>,
    pub path: String,
    pub line: Option<u32>,
    #[allow(dead_code)]
    pub subject_type: Option<String>,
    /// The diff hunk the comment was written on.
    #[serde(default)]
    pub diff_hunk: Option<String>,
    /// The commented line when the comment was written.
    #[serde(default)]
    pub original_line: Option<u32>,
}

/// Source-control capabilities required by Cururu's core. Concrete adapters
/// translate native change-request APIs and events into these domain values.
#[async_trait]
pub trait ScmProvider: Send + Sync {
    async fn fetch_head_sha(&self) -> anyhow::Result<String>;
    async fn fetch_diff_with_limit(&self, max_bytes: usize) -> anyhow::Result<(String, bool)>;
    async fn fetch_base_sha(&self) -> anyhow::Result<String> {
        anyhow::bail!("SCM adapter does not support base revisions")
    }
    async fn fetch_file_at_ref(&self, _path: &str, _revision: &str) -> anyhow::Result<String> {
        anyhow::bail!("SCM adapter does not support repository file access")
    }
    async fn list_repository_paths_at_revision(
        &self,
        revision: &str,
    ) -> anyhow::Result<Vec<String>> {
        let _ = revision;
        anyhow::bail!("SCM adapter does not support repository tree access")
    }
    /// Every committed entry at `revision` a review can consider, including
    /// gitlinks. Adapters that only list file paths report blobs without an
    /// object id.
    async fn list_repository_entries_at_revision(
        &self,
        revision: &str,
    ) -> anyhow::Result<Vec<RepositoryEntry>> {
        Ok(self
            .list_repository_paths_at_revision(revision)
            .await?
            .into_iter()
            .map(|path| RepositoryEntry {
                path,
                id: None,
                kind: RepositoryEntryKind::Blob,
                size: None,
            })
            .collect())
    }
    /// Read one committed blob without loading more than `max_bytes`.
    async fn fetch_repository_blob(
        &self,
        entry: &RepositoryEntry,
        revision: &str,
        max_bytes: usize,
    ) -> anyhow::Result<BlobContent> {
        let content = self.fetch_file_at_ref(&entry.path, revision).await?;
        Ok(if content.len() > max_bytes {
            BlobContent::TooLarge
        } else {
            BlobContent::Text(content)
        })
    }
    async fn fetch_prior_review_feedback(
        &self,
        options: &crate::prior_feedback::FeedbackOptions,
    ) -> anyhow::Result<Vec<PriorReviewFeedback>> {
        let _ = options;
        Ok(Vec::new())
    }
    async fn list_finding_annotations(
        &self,
        _revision: &str,
        _source_names: &[String],
    ) -> anyhow::Result<Vec<FindingAnnotation>> {
        Ok(Vec::new())
    }
    async fn list_review_comments(&self) -> anyhow::Result<Vec<ReviewComment>> {
        anyhow::bail!("SCM adapter does not support review-comment history")
    }
    async fn reconcile_review_comments(
        &self,
        _revision: &str,
        _desired: &[ReviewCommentDraft],
    ) -> anyhow::Result<()> {
        anyhow::bail!("SCM adapter does not support inline review comments")
    }
    async fn has_summary_for_revision(&self, _revision: &str) -> anyhow::Result<bool> {
        Ok(false)
    }
    /// The files the latest published Cururu review fully covered, for an
    /// incremental review; None when there is no recorded state.
    async fn latest_reviewed_files(
        &self,
    ) -> anyhow::Result<Option<crate::incremental::ReviewedFiles>> {
        Ok(None)
    }
    async fn upsert_summary_comment(&self, _body: &str) -> anyhow::Result<()> {
        anyhow::bail!("SCM adapter does not support summary comments")
    }
    async fn upsert_limit_notice(&self, _body: &str) -> anyhow::Result<()> {
        anyhow::bail!("SCM adapter does not support diff limit notices")
    }
    async fn create_issue_comment(&self, _body: &str) -> anyhow::Result<()> {
        anyhow::bail!("SCM adapter does not support issue comments")
    }
    async fn create_confirmed_comment_once(&self, _body: &str) -> anyhow::Result<()> {
        anyhow::bail!("SCM adapter does not support confirmed comments")
    }
    async fn reply_review_comment(&self, _comment_id: u64, _body: &str) -> anyhow::Result<()> {
        anyhow::bail!("SCM adapter does not support discussion replies")
    }
    async fn user_can_review(&self, _login: &str) -> anyhow::Result<bool> {
        anyhow::bail!("SCM adapter does not support collaborator authorization")
    }
    async fn request_cururu_as_reviewer(&self, _login: &str) -> anyhow::Result<bool> {
        Ok(false)
    }
    async fn formal_review_exists(&self, _marker: &str, _login: &str) -> anyhow::Result<bool> {
        Ok(false)
    }
    async fn create_pending_formal_review(
        &self,
        _revision: &str,
        _body: &str,
    ) -> anyhow::Result<u64> {
        anyhow::bail!("SCM adapter does not support formal reviews")
    }
    async fn delete_pending_formal_review(&self, _review_id: u64) -> anyhow::Result<()> {
        anyhow::bail!("SCM adapter does not support formal review cleanup")
    }
    async fn submit_formal_review(&self, _review_id: u64) -> anyhow::Result<()> {
        anyhow::bail!("SCM adapter does not support formal reviews")
    }
    async fn fetch_config_toml(&self, _revision: &str) -> anyhow::Result<Option<String>> {
        Ok(None)
    }
    async fn fetch_repository_file_at_ref(
        &self,
        _repository: &str,
        _path: &str,
        _revision: &str,
    ) -> anyhow::Result<String> {
        anyhow::bail!("SCM adapter does not support shared configuration files")
    }
    /// Resolve a branch, tag, or commit in another repository to its commit.
    async fn resolve_repository_ref(
        &self,
        _repository: &str,
        _reference: &str,
    ) -> anyhow::Result<String> {
        anyhow::bail!("SCM adapter does not support shared configuration references")
    }
    fn is_cururu_review_comment(&self, _comment: &ReviewComment, _login: Option<&str>) -> bool {
        false
    }
    /// Show a publication candidate for inspection without commenting on the
    /// change request. Returns the provider's check identifier.
    async fn create_candidate_check(&self, _check: &CandidateCheck<'_>) -> anyhow::Result<u64> {
        anyhow::bail!("SCM adapter does not support publication candidate checks")
    }
    /// Usage recorded by earlier Cururu review runs on this change request.
    async fn review_usage_history(&self) -> anyhow::Result<crate::review_usage::UsageHistory> {
        Ok(crate::review_usage::UsageHistory::default())
    }
    /// Persist one review run where a force-push cannot erase it. The GitHub
    /// Action posts a hidden marker comment; the App keeps its own store.
    async fn record_review_usage(
        &self,
        _record: &crate::review_usage::UsageRecord,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    /// Publish one review run's summary as its own comment, at most once.
    async fn publish_review_summary(&self, body: &str, _run_id: &str) -> anyhow::Result<()> {
        self.upsert_summary_comment(body).await
    }
    /// Approve the change request at `head`.
    async fn approve_change_request(
        &self,
        _head: &str,
        _body: &str,
    ) -> anyhow::Result<ApprovalOutcome> {
        Ok(ApprovalOutcome::NotPermitted(
            "this SCM adapter does not support approvals".into(),
        ))
    }
    /// Dismiss Cururu's own auto-approvals given for another head.
    async fn dismiss_stale_auto_approvals(&self, _head: &str) -> anyhow::Result<usize> {
        Ok(0)
    }
    /// Dismiss every Cururu auto-approval, including the current head's.
    async fn revoke_auto_approvals(&self) -> anyhow::Result<usize> {
        Ok(0)
    }
    /// Update or create the single "needs human review" notice.
    async fn upsert_auto_approval_notice(&self, _body: &str) -> anyhow::Result<()> {
        anyhow::bail!("SCM adapter does not support auto-approval notices")
    }
    /// Report a completed status check.
    async fn create_status_check(
        &self,
        _name: &str,
        _head: &str,
        _conclusion: &str,
        _title: &str,
        _summary: &str,
    ) -> anyhow::Result<()> {
        anyhow::bail!("SCM adapter does not support status checks")
    }
    /// Close a candidate check, removing its approval action.
    async fn finish_candidate_check(
        &self,
        _check_id: u64,
        _conclusion: &str,
        _title: &str,
        _summary: &str,
    ) -> anyhow::Result<()> {
        anyhow::bail!("SCM adapter does not support publication candidate checks")
    }
}

/// Result of asking the SCM to approve a change request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalOutcome {
    Approved,
    /// The SCM refused, for example missing permission or a repository setting.
    NotPermitted(String),
}

/// An inspection surface for a hosted publication candidate.
pub struct CandidateCheck<'a> {
    pub head_sha: &'a str,
    pub external_id: &'a str,
    pub title: &'a str,
    pub summary: &'a str,
    /// The canonical preview; its SHA-256 is the candidate digest.
    pub text: &'a str,
    /// Offer an in-check approval action (GitHub App only).
    pub approval_action: bool,
    /// `neutral` for a candidate; `success` once a review was published.
    pub conclusion: &'a str,
}

#[cfg(test)]
mod tests {
    use super::{FindingAnnotation, ScmProvider};
    use async_trait::async_trait;

    struct MinimalScm;

    #[async_trait]
    impl ScmProvider for MinimalScm {
        async fn fetch_head_sha(&self) -> anyhow::Result<String> {
            Ok("revision".into())
        }

        async fn fetch_diff_with_limit(&self, _max_bytes: usize) -> anyhow::Result<(String, bool)> {
            Ok((String::new(), false))
        }
    }

    #[test]
    fn annotation_domain_type_contains_no_provider_specific_field_names() {
        let annotation = FindingAnnotation {
            path: "src/lib.rs".into(),
            line: Some(7),
            severity: "high".into(),
            title: Some("safe-title".into()),
            message: "diagnostic".into(),
            details: None,
            check_failed: false,
        };
        assert_eq!(annotation.line, Some(7));
        assert_eq!(annotation.severity, "high");
    }

    #[tokio::test]
    async fn basic_adapter_can_omit_optional_capabilities() {
        let adapter = MinimalScm;
        assert_eq!(
            adapter
                .fetch_prior_review_feedback(&crate::prior_feedback::FeedbackOptions::new(
                    crate::config::PriorFeedbackResolved::default(),
                ))
                .await
                .unwrap()
                .len(),
            0
        );
        assert_eq!(
            adapter
                .list_finding_annotations("revision", &[])
                .await
                .unwrap()
                .len(),
            0
        );
        assert!(
            adapter
                .upsert_summary_comment("summary")
                .await
                .unwrap_err()
                .to_string()
                .contains("does not support summary comments")
        );
    }
}
