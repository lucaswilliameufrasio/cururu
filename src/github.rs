use crate::config::{GitHubConfig, PriorFeedbackResolved, ScmConfig};
use crate::output;
use crate::repository::{RepositoryIdentity, validate_github_adapter};
use crate::retry::retry_with_backoff;
use crate::scm::{
    BlobContent, FindingAnnotation, PriorReviewComment, PriorReviewFeedback, RepositoryEntry,
    RepositoryEntryKind, ReviewComment, ReviewCommentDraft, ScmIdentity, ScmProvider,
};
use anyhow::Context;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;
use std::time::Duration;

mod approval;
mod auto_approval;
mod limits;
pub use approval::{CandidateCheckRun, RunApproval};
pub use limits::PullSample;

fn url_encode(value: &str) -> String {
    value
        .replace('%', "%25")
        .replace('/', "%2F")
        .replace('?', "%3F")
        .replace('#', "%23")
        .replace('&', "%26")
        .replace('+', "%2B")
        .replace(' ', "%20")
}

/// Percent-encode every byte of one URL path segment except RFC 3986
/// unreserved characters, so any Git ref component (`#`, `%`, `+`, `@`,
/// non-ASCII) reaches the API unchanged.
fn encode_path_segment(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            encoded.push('%');
            encoded.push(char::from(HEX[usize::from(byte >> 4)]));
            encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    encoded
}

#[derive(Debug, Clone)]
pub struct GitHubClient {
    client: reqwest::Client,
    cfg: GitHubConfig,
}

#[derive(Debug, Deserialize)]
struct PullRequest {
    #[allow(dead_code)]
    head: PullRef,
    base: PullRef,
    #[serde(default)]
    user: Option<ScmIdentity>,
}

#[derive(Debug, Deserialize)]
struct PullRequestFilePatch {
    filename: String,
    #[serde(default)]
    previous_filename: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    patch: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PullRef {
    sha: String,
    #[serde(rename = "ref")]
    name: String,
}

#[derive(Debug, Deserialize)]
struct GitRef {
    object: GitRefObject,
}

#[derive(Debug, Deserialize)]
struct GitRefObject {
    sha: String,
}

#[derive(Debug, Deserialize)]
struct GitHubTree {
    tree: Vec<GitHubTreeEntry>,
    truncated: bool,
}

#[derive(Debug, Deserialize)]
struct GitHubTreeEntry {
    path: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    sha: String,
    #[serde(default)]
    size: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct CollaboratorPermission {
    permission: String,
}

#[derive(Debug, Deserialize)]
struct PullRequestReview {
    body: Option<String>,
    user: Option<ScmIdentity>,
}

#[derive(Debug, Deserialize)]
struct AuthenticatedUser {
    login: String,
}

#[derive(Debug, Deserialize)]
struct IssueComment {
    id: u64,
    body: Option<String>,
    user: Option<ScmIdentity>,
}

#[derive(Debug, Serialize)]
struct CreateIssueComment<'a> {
    body: &'a str,
}

#[derive(Debug, Serialize)]
struct ReviewCommentBody<'a> {
    body: &'a str,
}

#[derive(Debug, Serialize)]
struct CreateReviewComment<'a> {
    body: &'a str,
    commit_id: &'a str,
    path: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    subject_type: Option<&'a str>,
}

#[derive(Debug, Serialize)]
struct PullRequestReviewBody<'a> {
    body: &'a str,
    commit_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    event: Option<&'a str>,
}

#[derive(Debug, Deserialize)]
struct CreatedPullRequestReview {
    id: u64,
}

#[derive(Debug, Serialize)]
struct SubmitPullRequestReview<'a> {
    event: &'a str,
}

#[derive(Debug, Serialize)]
struct RequestReviewers<'a> {
    reviewers: [&'a str; 1],
}

#[derive(Debug, Deserialize)]
struct GitHubCheckAnnotation {
    pub path: String,
    #[serde(rename = "start_line")]
    pub start_line: Option<u32>,
    #[serde(rename = "end_line")]
    pub end_line: Option<u32>,
    #[serde(rename = "annotation_level")]
    pub annotation_level: String,
    pub message: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(rename = "raw_details")]
    #[serde(default)]
    pub raw_details: Option<String>,
}

/// A Cururu finding thread with replies, before its resolution is known.
struct AnsweredThread {
    thread: crate::prior_feedback::InlineThread,
    /// Replies written by people, oldest first.
    human_replies: Vec<PriorReviewComment>,
}

/// A review thread's state from GraphQL.
#[derive(Debug, Clone, Copy)]
struct ReviewThreadState {
    resolved: bool,
    outdated: bool,
}

#[derive(Debug, Deserialize)]
struct CheckRunList {
    check_runs: Vec<CheckRun>,
}

#[derive(Debug, Deserialize)]
struct CheckRun {
    id: u64,
    name: String,
    #[serde(default)]
    conclusion: Option<String>,
}

/// Cururu's own checks carry its review and triage, not analyzer evidence.
/// Another PR on the same commit updates them while this review waits for the
/// model, so reading them would fail the review as "evidence changed".
fn is_cururu_check(name: &str) -> bool {
    name == crate::hosted_publication::CHECK_RUN_NAME
        || name == crate::auto_approval::TRIAGE_CHECK_NAME
}

impl GitHubClient {
    pub fn from_scm_config(config: &ScmConfig) -> anyhow::Result<Self> {
        anyhow::ensure!(
            config.provider.eq_ignore_ascii_case("github"),
            "the configured source-control provider is not implemented by this adapter"
        );
        let identity = RepositoryIdentity::parse(&config.repository)?;
        validate_github_adapter(&identity, &config.provider)?;
        let (owner, repo) = identity.owner_and_repository()?;
        let adapter_config = GitHubConfig {
            token: config.token.clone(),
            repository: format!("{owner}/{repo}"),
            owner: owner.to_string(),
            repo: repo.to_string(),
            pr_number: config.change_request_number,
            api_url: config.api_url.clone(),
            server_url: config.web_url.clone(),
        };
        Self::new(&adapter_config)
    }

    pub fn new(cfg: &GitHubConfig) -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            .user_agent("cururu/0.1")
            .build()?;
        Ok(Self {
            client,
            cfg: cfg.clone(),
        })
    }

    pub async fn fetch_pr_diff_with_limit(
        &self,
        max_bytes: usize,
    ) -> anyhow::Result<(String, bool)> {
        if max_bytes == 0 {
            return Ok((String::new(), false));
        }
        let url = format!(
            "{}/repos/{}/{}/pulls/{}",
            self.cfg.api_url, self.cfg.owner, self.cfg.repo, self.cfg.pr_number
        );
        let mut response = retry_with_backoff(
            || async {
                self.client
                    .get(&url)
                    .timeout(Duration::from_secs(15))
                    .header("Accept", "application/vnd.github.diff")
                    .header("X-GitHub-Api-Version", "2026-03-10")
                    .bearer_auth(&self.cfg.token)
                    .send()
                    .await
                    .map_err(|_| {
                        anyhow::anyhow!("transport error while fetching pull request diff")
                    })
            },
            3,
        )
        .await?;

        if response.status() == reqwest::StatusCode::NOT_ACCEPTABLE {
            return self.fetch_pr_diff_from_files(max_bytes).await;
        }

        if !response.status().is_success() {
            let status = response.status();
            let body = read_response_prefix(&mut response, 4096).await;
            let body = String::from_utf8_lossy(&body);
            let detail = self.safe_provider_detail(&body);
            anyhow::bail!(
                "pull request diff request failed (HTTP {status}){}",
                if detail.is_empty() {
                    String::new()
                } else {
                    format!(": {detail}")
                }
            );
        }

        let read_limit = max_bytes.saturating_add(1);
        let mut diff = Vec::with_capacity(read_limit.min(64 * 1024));
        while diff.len() < read_limit {
            let Some(chunk) = response
                .chunk()
                .await
                .map_err(|_| anyhow::anyhow!("failed while streaming pull request diff"))?
            else {
                break;
            };
            let copy_len = (read_limit - diff.len()).min(chunk.len());
            diff.extend_from_slice(&chunk[..copy_len]);
            if copy_len < chunk.len() {
                break;
            }
        }
        let truncated = diff.len() > max_bytes;
        diff.truncate(max_bytes);
        Ok((String::from_utf8_lossy(&diff).into_owned(), truncated))
    }

    async fn fetch_pr_diff_from_files(&self, max_bytes: usize) -> anyhow::Result<(String, bool)> {
        const PAGE_SIZE: usize = 100;
        const MAX_FILES: usize = 3_000;
        let mut result = String::new();
        let mut page = 1usize;
        let mut file_count = 0usize;
        let mut missing_patches = 0usize;
        let mut truncated = false;

        loop {
            let url = format!(
                "{}/repos/{}/{}/pulls/{}/files?per_page={PAGE_SIZE}&page={page}",
                self.cfg.api_url, self.cfg.owner, self.cfg.repo, self.cfg.pr_number
            );
            let mut response = retry_with_backoff(
                || async {
                    self.client
                        .get(&url)
                        .timeout(Duration::from_secs(30))
                        .header("Accept", "application/vnd.github+json")
                        .header("X-GitHub-Api-Version", "2026-03-10")
                        .bearer_auth(&self.cfg.token)
                        .send()
                        .await
                        .map_err(|_| {
                            anyhow::anyhow!("transport error while fetching changed-file patches")
                        })
                },
                3,
            )
            .await?;

            if !response.status().is_success() {
                let status = response.status();
                let body = read_response_prefix(&mut response, 4096).await;
                let body = String::from_utf8_lossy(&body);
                let detail = self.safe_provider_detail(&body);
                anyhow::bail!(
                    "changed-file patch request failed (HTTP {status}){}",
                    if detail.is_empty() {
                        String::new()
                    } else {
                        format!(": {detail}")
                    }
                );
            }

            let files: Vec<PullRequestFilePatch> = response
                .json()
                .await
                .map_err(|_| anyhow::anyhow!("invalid changed-file patch response"))?;
            let page_len = files.len();
            for file in files {
                file_count += 1;
                if file_count > MAX_FILES {
                    anyhow::bail!("changed-file patch fallback exceeded the supported file count");
                }
                let Some(patch) = file.patch else {
                    missing_patches += 1;
                    continue;
                };
                let old_path = file.previous_filename.as_deref().unwrap_or(&file.filename);
                let mut file_diff = format!("diff --git a/{old_path} b/{}\n", file.filename);
                match file.status.as_deref() {
                    Some("added") => file_diff.push_str("--- /dev/null\n"),
                    _ => {
                        let _ = writeln!(file_diff, "--- a/{old_path}");
                    }
                }
                match file.status.as_deref() {
                    Some("removed") => file_diff.push_str("+++ /dev/null\n"),
                    _ => {
                        let _ = writeln!(file_diff, "+++ b/{}", file.filename);
                    }
                }
                file_diff.push_str(&patch);
                if !file_diff.ends_with('\n') {
                    file_diff.push('\n');
                }
                if result.len().saturating_add(file_diff.len()) > max_bytes {
                    truncated = true;
                    break;
                }
                result.push_str(&file_diff);
            }

            if truncated || page_len < PAGE_SIZE {
                break;
            }
            page += 1;
        }

        if missing_patches > 0 {
            anyhow::bail!(
                "the host omitted patches for {missing_patches} changed file(s); refusing to publish an incomplete review"
            );
        }
        Ok((result, truncated))
    }

    fn safe_provider_detail(&self, body: &str) -> String {
        let mut detail = serde_json::from_str::<serde_json::Value>(body)
            .ok()
            .and_then(|value| {
                value
                    .get("message")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| body.to_string());
        let mut values = vec![
            self.cfg.token.as_str(),
            self.cfg.repository.as_str(),
            self.cfg.owner.as_str(),
            self.cfg.repo.as_str(),
            self.cfg.api_url.as_str(),
            self.cfg.server_url.as_str(),
        ];
        let encoded_repository = url_encode(&self.cfg.repository);
        values.push(&encoded_repository);
        let pull_number = self.cfg.pr_number.to_string();
        values.push(&pull_number);
        values.sort_by_key(|value| std::cmp::Reverse(value.len()));
        for value in values.into_iter().filter(|value| !value.is_empty()) {
            if let Ok(pattern) = regex::RegexBuilder::new(&regex::escape(value))
                .case_insensitive(true)
                .build()
            {
                detail = pattern.replace_all(&detail, "[redacted]").into_owned();
            }
        }
        detail.chars().take(500).collect()
    }

    pub async fn fetch_base_sha(&self) -> anyhow::Result<String> {
        let pr_url = format!(
            "{}/repos/{}/{}/pulls/{}",
            self.cfg.api_url, self.cfg.owner, self.cfg.repo, self.cfg.pr_number
        );
        let pr: PullRequest = retry_with_backoff(
            || async {
                self.client
                    .get(&pr_url)
                    .timeout(Duration::from_secs(15))
                    .header("Accept", "application/vnd.github+json")
                    .header("X-GitHub-Api-Version", "2026-03-10")
                    .bearer_auth(&self.cfg.token)
                    .send()
                    .await?
                    .error_for_status()?
                    .json::<PullRequest>()
                    .await
                    .context("failed to fetch PR info")
            },
            3,
        )
        .await?;

        // Resolve the base branch head so .cururu.toml is read from the current
        // base branch state, not the possibly-stale merge base recorded on the PR.
        let ref_url = format!(
            "{}/repos/{}/{}/git/ref/heads/{}",
            self.cfg.api_url,
            self.cfg.owner,
            self.cfg.repo,
            url_encode(&pr.base.name)
        );
        let head_sha = retry_with_backoff(
            || async {
                self.client
                    .get(&ref_url)
                    .timeout(Duration::from_secs(15))
                    .header("Accept", "application/vnd.github+json")
                    .header("X-GitHub-Api-Version", "2026-03-10")
                    .bearer_auth(&self.cfg.token)
                    .send()
                    .await?
                    .error_for_status()?
                    .json::<GitRef>()
                    .await
                    .context("failed to fetch base branch ref")
                    .map(|r| r.object.sha)
            },
            3,
        )
        .await?;

        Ok(head_sha)
    }

    pub async fn fetch_config_toml(&self, base_sha: &str) -> anyhow::Result<Option<String>> {
        let url = format!(
            "{}/repos/{}/{}/contents/.cururu.toml?ref={}",
            self.cfg.api_url, self.cfg.owner, self.cfg.repo, base_sha
        );
        let result = self
            .client
            .get(&url)
            .timeout(Duration::from_secs(15))
            .header("Accept", "application/vnd.github.raw")
            .header("X-GitHub-Api-Version", "2026-03-10")
            .bearer_auth(&self.cfg.token)
            .send()
            .await?;

        if result.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }

        Ok(Some(
            result
                .error_for_status()
                .context("failed to fetch .cururu.toml")?
                .text()
                .await
                .context("failed to read .cururu.toml")?,
        ))
    }

    pub async fn fetch_file_at_ref(&self, path: &str, sha: &str) -> anyhow::Result<String> {
        let url = format!(
            "{}/repos/{}/{}/contents/{}?ref={}",
            self.cfg.api_url,
            self.cfg.owner,
            self.cfg.repo,
            url_encode(path),
            url_encode(sha)
        );
        self.client
            .get(&url)
            .timeout(Duration::from_secs(15))
            .header("Accept", "application/vnd.github.raw")
            .header("X-GitHub-Api-Version", "2026-03-10")
            .bearer_auth(&self.cfg.token)
            .send()
            .await
            .context("failed to fetch file content")?
            .error_for_status()
            .context("file content API error")?
            .text()
            .await
            .context("failed to read file content")
    }

    /// Read one blob through the Git Blobs API without loading more than
    /// `max_bytes`. A size known from the tree skips the request entirely.
    pub async fn fetch_repository_blob(
        &self,
        entry: &RepositoryEntry,
        revision: &str,
        max_bytes: usize,
    ) -> anyhow::Result<BlobContent> {
        let max = u64::try_from(max_bytes).unwrap_or(u64::MAX);
        if entry.size.is_some_and(|size| size > max) {
            return Ok(BlobContent::TooLarge);
        }
        let Some(id) = entry.id.as_deref().filter(|id| !id.is_empty()) else {
            let content = self.fetch_file_at_ref(&entry.path, revision).await?;
            return Ok(if content.len() > max_bytes {
                BlobContent::TooLarge
            } else {
                BlobContent::Text(content)
            });
        };
        let url = format!(
            "{}/repos/{}/{}/git/blobs/{}",
            self.cfg.api_url, self.cfg.owner, self.cfg.repo, id
        );
        let mut response = self
            .client
            .get(&url)
            .timeout(Duration::from_secs(30))
            .header("Accept", "application/vnd.github.raw")
            .header("X-GitHub-Api-Version", "2026-03-10")
            .bearer_auth(&self.cfg.token)
            .send()
            .await
            .context("failed to fetch blob content")?
            .error_for_status()
            .context("blob content API error")?;
        let limit = max_bytes.saturating_add(1);
        let mut body = Vec::with_capacity(limit.min(64 * 1024));
        while body.len() < limit {
            let Some(chunk) = response
                .chunk()
                .await
                .context("failed while streaming blob content")?
            else {
                break;
            };
            let take = (limit - body.len()).min(chunk.len());
            body.extend_from_slice(&chunk[..take]);
            if take < chunk.len() {
                break;
            }
        }
        if body.len() > max_bytes {
            return Ok(BlobContent::TooLarge);
        }
        Ok(BlobContent::Text(
            String::from_utf8_lossy(&body).into_owned(),
        ))
    }

    pub async fn fetch_repository_file_at_ref(
        &self,
        repository: &str,
        path: &str,
        sha: &str,
    ) -> anyhow::Result<String> {
        let (owner, repo) = repository
            .split_once('/')
            .context("repository must be owner/repository")?;
        let encoded_path = path
            .split('/')
            .map(url_encode)
            .collect::<Vec<_>>()
            .join("/");
        let url = format!(
            "{}/repos/{owner}/{repo}/contents/{encoded_path}?ref={}",
            self.cfg.api_url,
            url_encode(sha)
        );
        self.client
            .get(&url)
            .timeout(Duration::from_secs(15))
            .header("Accept", "application/vnd.github.raw")
            .header("X-GitHub-Api-Version", "2026-03-10")
            .bearer_auth(&self.cfg.token)
            .send()
            .await
            .context("failed to fetch shared config")?
            .error_for_status()
            .context("shared config API error; verify that the GitHub token can read the base repository")?
            .text()
            .await
            .context("failed to read shared config")
    }

    /// Resolve `reference` (commit SHA, branch, or tag) in `repository` to a
    /// full commit SHA. A full SHA is returned unchanged without a request.
    pub async fn resolve_repository_ref(
        &self,
        repository: &str,
        reference: &str,
    ) -> anyhow::Result<String> {
        if crate::config::is_full_commit_sha(reference) {
            return Ok(reference.to_ascii_lowercase());
        }
        let (owner, repo) = repository
            .split_once('/')
            .context("repository must be owner/repository")?;
        let encoded_reference = reference
            .split('/')
            .map(encode_path_segment)
            .collect::<Vec<_>>()
            .join("/");
        let url = format!(
            "{}/repos/{owner}/{repo}/commits/{encoded_reference}",
            self.cfg.api_url
        );
        let sha = retry_with_backoff(
            || async {
                self.client
                    .get(&url)
                    .timeout(Duration::from_secs(15))
                    .header("Accept", "application/vnd.github.sha")
                    .header("X-GitHub-Api-Version", "2026-03-10")
                    .bearer_auth(&self.cfg.token)
                    .send()
                    .await?
                    .error_for_status()
                    .context("shared config reference API error; verify that base_ref exists and the GitHub token can read the base repository")?
                    .text()
                    .await
                    .context("failed to read shared config reference")
            },
            3,
        )
        .await?;
        let sha = sha.trim().to_ascii_lowercase();
        anyhow::ensure!(
            crate::config::is_full_commit_sha(&sha),
            "shared config reference did not resolve to a commit SHA"
        );
        Ok(sha)
    }

    pub async fn list_repository_paths_at_revision(
        &self,
        sha: &str,
    ) -> anyhow::Result<Vec<String>> {
        Ok(self
            .list_repository_entries_at_revision(sha)
            .await?
            .into_iter()
            .filter(|entry| entry.kind == RepositoryEntryKind::Blob)
            .map(|entry| entry.path)
            .collect())
    }

    /// Every blob and gitlink in the tree at `sha`; blobs carry their object
    /// id and size so a bounded read needs no extra metadata request.
    pub async fn list_repository_entries_at_revision(
        &self,
        sha: &str,
    ) -> anyhow::Result<Vec<RepositoryEntry>> {
        let url = format!(
            "{}/repos/{}/{}/git/trees/{}?recursive=1",
            self.cfg.api_url, self.cfg.owner, self.cfg.repo, sha
        );
        let tree: GitHubTree = retry_with_backoff(
            || async {
                self.client
                    .get(&url)
                    .timeout(Duration::from_secs(30))
                    .header("Accept", "application/vnd.github+json")
                    .header("X-GitHub-Api-Version", "2026-03-10")
                    .bearer_auth(&self.cfg.token)
                    .send()
                    .await?
                    .error_for_status()?
                    .json()
                    .await
                    .context("failed to list repository tree")
            },
            3,
        )
        .await?;
        anyhow::ensure!(
            !tree.truncated,
            "source-control tree response was truncated; context matching cannot be complete"
        );
        Ok(tree
            .tree
            .into_iter()
            .filter_map(|entry| {
                let kind = match entry.kind.as_str() {
                    "blob" => RepositoryEntryKind::Blob,
                    "commit" => RepositoryEntryKind::Gitlink,
                    _ => return None,
                };
                Some(RepositoryEntry {
                    path: entry.path,
                    id: (!entry.sha.is_empty()).then_some(entry.sha),
                    kind,
                    size: entry.size,
                })
            })
            .collect())
    }

    pub async fn user_can_review(&self, login: &str) -> anyhow::Result<bool> {
        let url = format!(
            "{}/repos/{}/{}/collaborators/{}/permission",
            self.cfg.api_url,
            self.cfg.owner,
            self.cfg.repo,
            url_encode(login)
        );
        let permission: CollaboratorPermission = self
            .client
            .get(&url)
            .timeout(Duration::from_secs(15))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2026-03-10")
            .bearer_auth(&self.cfg.token)
            .send()
            .await
            .context("failed to check commenter permission")?
            .error_for_status()
            .context("failed to read commenter permission")?
            .json()
            .await
            .context("failed to parse commenter permission")?;
        Ok(matches!(
            permission.permission.as_str(),
            "admin" | "maintain" | "write"
        ))
    }

    /// Resolve the authenticated user's login, when the token permits it.
    ///
    /// GitHub Actions tokens (`GITHUB_TOKEN`) cannot call `GET /user` and return
    /// 403. In that case we fall back to `None` and identify Cururu's own
    /// comments by bot type combined with the exclusive Cururu marker, so we
    /// never touch another bot's comments.
    async fn current_login(&self) -> Option<String> {
        let url = format!("{}/user", self.cfg.api_url);
        let user = self
            .client
            .get(&url)
            .timeout(Duration::from_secs(15))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2026-03-10")
            .bearer_auth(&self.cfg.token)
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .json::<AuthenticatedUser>()
            .await
            .ok()?;
        Some(user.login)
    }

    /// Match a comment user against Cururu's own identity.
    ///
    /// Prefers the authenticated login when available; otherwise requires the
    /// bot login this process can identify (the GitHub App slug, or the
    /// Actions bot). Without one, fail closed instead of trusting any bot.
    fn user_is_cururu(user: Option<&ScmIdentity>, own_login: Option<&str>) -> bool {
        let fallbacks = fallback_bot_logins();
        let Some(user) = user else {
            return false;
        };
        if let Some(own) = own_login {
            return user.login.eq_ignore_ascii_case(own);
        }
        user.kind == "Bot"
            && fallbacks
                .iter()
                .any(|bot| user.login.eq_ignore_ascii_case(bot))
    }

    #[cfg(test)]
    fn user_is_cururu_with(
        user: Option<&ScmIdentity>,
        own_login: Option<&str>,
        fallback_bot: Option<&str>,
    ) -> bool {
        let Some(user) = user else {
            return false;
        };
        if let Some(own) = own_login {
            return user.login.eq_ignore_ascii_case(own);
        }
        let Some(bot) = fallback_bot.filter(|bot| !bot.is_empty()) else {
            return false;
        };
        user.kind == "Bot" && user.login.eq_ignore_ascii_case(bot)
    }

    pub(crate) fn comment_is_cururu(comment: &ReviewComment, own_login: Option<&str>) -> bool {
        Self::user_is_cururu(comment.user.as_ref(), own_login)
            && comment
                .body
                .as_deref()
                .is_some_and(|b| b.starts_with(output::finding_marker()))
    }

    fn issue_comment_is_cururu(comment: &IssueComment, own_login: Option<&str>) -> bool {
        Self::user_is_cururu(comment.user.as_ref(), own_login)
            && comment
                .body
                .as_deref()
                .is_some_and(|b| b.starts_with(output::marker()))
    }

    #[allow(dead_code)]
    pub async fn fetch_head_sha(&self) -> anyhow::Result<String> {
        let url = format!(
            "{}/repos/{}/{}/pulls/{}",
            self.cfg.api_url, self.cfg.owner, self.cfg.repo, self.cfg.pr_number
        );
        let pr: PullRequest = retry_with_backoff(
            || async {
                self.client
                    .get(&url)
                    .timeout(Duration::from_secs(15))
                    .header("Accept", "application/vnd.github+json")
                    .header("X-GitHub-Api-Version", "2026-03-10")
                    .bearer_auth(&self.cfg.token)
                    .send()
                    .await?
                    .error_for_status()?
                    .json::<PullRequest>()
                    .await
                    .context("failed to fetch PR head SHA")
            },
            3,
        )
        .await?;
        Ok(pr.head.sha)
    }

    /// Login of the pull request's author.
    async fn fetch_pr_author(&self) -> anyhow::Result<String> {
        let url = format!(
            "{}/repos/{}/{}/pulls/{}",
            self.cfg.api_url, self.cfg.owner, self.cfg.repo, self.cfg.pr_number
        );
        let pr: PullRequest = retry_with_backoff(
            || async {
                self.client
                    .get(&url)
                    .timeout(Duration::from_secs(15))
                    .header("Accept", "application/vnd.github+json")
                    .header("X-GitHub-Api-Version", "2026-03-10")
                    .bearer_auth(&self.cfg.token)
                    .send()
                    .await?
                    .error_for_status()?
                    .json::<PullRequest>()
                    .await
                    .context("failed to fetch PR author")
            },
            3,
        )
        .await?;
        pr.user
            .map(|user| user.login)
            .context("PR author missing from the API response")
    }

    /// List check-run annotations for a commit SHA, optionally filtered to the
    /// configured check run names. Used to ingest analyzer evidence that is
    /// reported through GitHub Check Runs instead of a SARIF artifact.
    pub async fn list_check_annotations(
        &self,
        head_sha: &str,
        names: &[String],
    ) -> anyhow::Result<Vec<FindingAnnotation>> {
        const PAGE_SIZE: usize = 100;
        const MAX_PAGES: usize = 100;
        let mut runs = Vec::new();
        let mut complete = false;
        for page in 1..=MAX_PAGES {
            let runs_url = format!(
                "{}/repos/{}/{}/commits/{}/check-runs?per_page={PAGE_SIZE}&page={page}",
                self.cfg.api_url, self.cfg.owner, self.cfg.repo, head_sha
            );
            let mut list: CheckRunList = retry_with_backoff(
                || async {
                    self.client
                        .get(&runs_url)
                        .timeout(Duration::from_secs(15))
                        .header("Accept", "application/vnd.github+json")
                        .header("X-GitHub-Api-Version", "2026-03-10")
                        .bearer_auth(&self.cfg.token)
                        .send()
                        .await?
                        .error_for_status()?
                        .json::<CheckRunList>()
                        .await
                        .context("failed to list check runs")
                },
                3,
            )
            .await?;
            let end_of_pages = list.check_runs.len() < PAGE_SIZE;
            runs.append(&mut list.check_runs);
            if end_of_pages {
                complete = true;
                break;
            }
        }
        anyhow::ensure!(
            complete,
            "check-run history exceeds the supported pagination limit"
        );

        let mut annotations = Vec::new();
        for run in runs {
            let requested = names.iter().any(|name| name == &run.name);
            if !names.is_empty() && !requested {
                continue;
            }
            if run.conclusion.as_deref() == Some("success") {
                continue;
            }
            // Cururu's own checks carry its review and triage, not analyzer
            // evidence. Another integration may use the same name, so a name
            // the caller asked for explicitly is honored.
            if !requested && is_cururu_check(&run.name) {
                continue;
            }
            let check_failed = run.conclusion.as_deref() == Some("failure");
            let mut complete = false;
            for page_number in 1..=MAX_PAGES {
                let ann_url = format!(
                    "{}/repos/{}/{}/check-runs/{}/annotations?per_page={PAGE_SIZE}&page={page_number}",
                    self.cfg.api_url, self.cfg.owner, self.cfg.repo, run.id
                );
                let page: Vec<GitHubCheckAnnotation> = retry_with_backoff(
                    || async {
                        self.client
                            .get(&ann_url)
                            .timeout(Duration::from_secs(15))
                            .header("Accept", "application/vnd.github+json")
                            .header("X-GitHub-Api-Version", "2026-03-10")
                            .bearer_auth(&self.cfg.token)
                            .send()
                            .await?
                            .error_for_status()?
                            .json::<Vec<GitHubCheckAnnotation>>()
                            .await
                            .context("failed to list check annotations")
                    },
                    3,
                )
                .await?;
                let last = page.len() < PAGE_SIZE;
                annotations.extend(page.into_iter().map(|annotation| FindingAnnotation {
                    path: annotation.path,
                    line: annotation.start_line.or(annotation.end_line),
                    severity: annotation.annotation_level,
                    title: annotation.title,
                    message: annotation.message,
                    details: annotation.raw_details,
                    check_failed,
                }));
                if last {
                    complete = true;
                    break;
                }
            }
            anyhow::ensure!(
                complete,
                "check-run annotations exceed the supported pagination limit"
            );
        }
        Ok(annotations)
    }

    pub async fn list_review_comments(&self) -> anyhow::Result<Vec<ReviewComment>> {
        const PAGE_SIZE: usize = 100;
        const MAX_PAGES: usize = 100;
        let mut comments = Vec::new();
        for page in 1..=MAX_PAGES {
            let url = format!(
                "{}/repos/{}/{}/pulls/{}/comments?per_page={PAGE_SIZE}&page={page}",
                self.cfg.api_url, self.cfg.owner, self.cfg.repo, self.cfg.pr_number
            );
            let mut page_comments: Vec<ReviewComment> = retry_with_backoff(
                || async {
                    self.client
                        .get(&url)
                        .timeout(Duration::from_secs(15))
                        .header("Accept", "application/vnd.github+json")
                        .header("X-GitHub-Api-Version", "2026-03-10")
                        .bearer_auth(&self.cfg.token)
                        .send()
                        .await?
                        .error_for_status()?
                        .json::<Vec<ReviewComment>>()
                        .await
                        .context("failed to list review comments")
                },
                3,
            )
            .await?;
            let is_last_page = page_comments.len() < PAGE_SIZE;
            comments.append(&mut page_comments);
            if is_last_page {
                return Ok(comments);
            }
        }
        anyhow::bail!("review comment history exceeds the supported pagination limit")
    }

    /// Collect human and Cururu replies to prior findings and cut them to the
    /// prior-feedback limits. A resolved thread enters as a recorded decision
    /// only when a person replied to it and `resolved_policy` allows it;
    /// other resolved threads are skipped. Historical comments are discussion
    /// data, not instructions to the reviewer. Size limits cut the input
    /// deterministically and never fail the review.
    pub async fn fetch_prior_review_feedback(
        &self,
        options: &crate::prior_feedback::FeedbackOptions,
    ) -> anyhow::Result<Vec<PriorReviewFeedback>> {
        use crate::prior_feedback::{FeedbackCuts, InlineThread, Resolution};

        let resolved_policy = options.resolved;
        let comments = self.list_review_comments().await?;
        let own_login = self.current_login().await;
        let mut cuts = FeedbackCuts::default();
        let candidates = Self::answered_threads(&comments, own_login.as_deref());
        // Only ask GraphQL for resolution when some thread could be sent.
        let states = if candidates.is_empty() {
            std::collections::HashMap::new()
        } else {
            match self.review_thread_states().await {
                Ok(states) => states,
                Err(error) => {
                    tracing::warn!(
                        %error,
                        "could not read review thread resolution; sending every thread as open"
                    );
                    std::collections::HashMap::new()
                }
            }
        };
        // With `with_reviewer_reply`, the PR author's replies do not count.
        // If the author cannot be read, no reply counts (fail closed).
        let excluded_author = if resolved_policy == PriorFeedbackResolved::WithReviewerReply
            && candidates.iter().any(|candidate| {
                !candidate.human_replies.is_empty()
                    && states
                        .get(&candidate.thread.root_id)
                        .is_some_and(|state| state.resolved)
            }) {
            match self.fetch_pr_author().await {
                Ok(author) => Some(author),
                Err(error) => {
                    tracing::warn!(
                        %error,
                        "could not read the PR author; resolved threads are not sent as decisions"
                    );
                    None
                }
            }
        } else {
            None
        };
        let mut threads: Vec<InlineThread> = Vec::with_capacity(candidates.len());
        for AnsweredThread {
            mut thread,
            mut human_replies,
        } in candidates
        {
            let Some(state) = states.get(&thread.root_id).filter(|state| state.resolved) else {
                threads.push(thread);
                continue;
            };
            if resolved_policy == PriorFeedbackResolved::WithReviewerReply {
                match &excluded_author {
                    Some(author) => {
                        human_replies.retain(|reply| !reply.author.eq_ignore_ascii_case(author));
                    }
                    None => human_replies.clear(),
                }
            }
            match resolved_policy {
                PriorFeedbackResolved::WithHumanReply
                | PriorFeedbackResolved::WithReviewerReply
                    if !human_replies.is_empty() =>
                {
                    thread.replies = Vec::new();
                    thread.resolution = Some(Resolution {
                        human_replies,
                        outdated: state.outdated,
                    });
                    threads.push(thread);
                }
                _ => cuts.resolved_threads += 1,
            }
        }

        let conversation = self
            .fetch_issue_comment_feedback(own_login.as_deref())
            .await?;
        let (feedback, cuts) =
            crate::prior_feedback::bound_feedback(threads, conversation, cuts, options);
        if cuts.resolved_threads > 0
            || cuts.resolved_kept > 0
            || cuts.resolved_summarized > 0
            || cuts.dropped_resolved_threads > 0
        {
            // Root comment ids only: paths and titles come from the diff and
            // the model and stay out of operational logs.
            tracing::info!(
                resolved_kept = cuts.resolved_kept,
                resolved_summarized = cuts.resolved_summarized,
                resolved_dropped = cuts.dropped_resolved_threads,
                resolved_skipped = cuts.resolved_threads,
                summarized_thread_ids = ?cuts.summarized_ids,
                dropped_thread_ids = ?cuts.dropped_resolved_ids,
                "resolved review threads in prior feedback"
            );
        }
        if cuts.any() {
            // Logged to stderr: stdout carries machine-readable output in
            // some commands (for example `api-review`).
            tracing::warn!("{}", cuts.summary());
        }
        crate::prior_feedback::validate_bounds(&feedback, options.summary_bytes)?;
        Ok(feedback)
    }

    /// Cururu findings with at least one reply from a person or from Cururu
    /// itself (other bots are ignored), with the replies people wrote.
    fn answered_threads(
        comments: &[ReviewComment],
        own_login: Option<&str>,
    ) -> Vec<AnsweredThread> {
        use crate::prior_feedback::InlineThread;

        comments
            .iter()
            .filter(|comment| {
                comment.in_reply_to_id.is_none() && Self::comment_is_cururu(comment, own_login)
            })
            .filter_map(|root| {
                let root_body = root.body.as_deref()?.trim();
                let root_login = &root.user.as_ref()?.login;
                // (id, reply, written by a person)
                let mut replies: Vec<_> = comments
                    .iter()
                    .filter(|reply| reply.in_reply_to_id == Some(root.id))
                    .filter_map(|reply| {
                        let user = reply.user.as_ref()?;
                        // A bot posting under the root's login is Cururu
                        // itself. A person replying from the account that
                        // published the finding (Cururu running with a user
                        // token) is still a person.
                        let is_bot = user.kind == "Bot";
                        let is_cururu = is_bot && user.login.eq_ignore_ascii_case(root_login);
                        (!is_bot || is_cururu).then(|| {
                            (
                                reply.id,
                                PriorReviewComment {
                                    author: user.login.clone(),
                                    body: reply.body.as_deref().unwrap_or_default().to_owned(),
                                },
                                !is_bot && !is_cururu,
                            )
                        })
                    })
                    .collect();
                if replies.is_empty() {
                    return None;
                }
                replies.sort_by_key(|(id, _, _)| *id);
                let human_replies = replies
                    .iter()
                    .filter(|(_, _, human)| *human)
                    .map(|(_, reply, _)| reply.clone())
                    .collect();
                let line = root
                    .line
                    .map_or_else(|| "file".to_string(), |n| format!("line {n}"));
                Some(AnsweredThread {
                    thread: InlineThread {
                        root_id: root.id,
                        path: root.path.clone(),
                        line: root.line,
                        anchor: root.diff_hunk.as_deref().and_then(|hunk| {
                            crate::prior_feedback::anchor_from_hunk(hunk, root.original_line)
                        }),
                        location: format!("{} ({line})", root.path),
                        root: PriorReviewComment {
                            author: root_login.clone(),
                            body: root_body.to_owned(),
                        },
                        replies: replies.into_iter().map(|(_, reply, _)| reply).collect(),
                        resolution: None,
                    },
                    human_replies,
                })
            })
            .collect()
    }

    /// Resolution and outdated state of each review thread, by root comment
    /// id, from GraphQL: the REST review comments API reports neither.
    async fn review_thread_states(
        &self,
    ) -> anyhow::Result<std::collections::HashMap<u64, ReviewThreadState>> {
        const MAX_PAGES: usize = 10;
        const QUERY: &str = "query($owner: String!, $repo: String!, $number: Int!, $cursor: String) { repository(owner: $owner, name: $repo) { pullRequest(number: $number) { reviewThreads(first: 100, after: $cursor) { pageInfo { hasNextPage endCursor } nodes { isResolved isOutdated comments(first: 1) { nodes { databaseId } } } } } } }";
        let url = graphql_url(&self.cfg.api_url);
        let mut states = std::collections::HashMap::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let body = serde_json::json!({
                "query": QUERY,
                "variables": {
                    "owner": self.cfg.owner,
                    "repo": self.cfg.repo,
                    "number": self.cfg.pr_number,
                    "cursor": cursor,
                },
            });
            let response: serde_json::Value = self
                .client
                .post(&url)
                .timeout(Duration::from_secs(15))
                .bearer_auth(&self.cfg.token)
                .json(&body)
                .send()
                .await
                .context("failed to query review threads")?
                .error_for_status()
                .context("review threads GraphQL API error")?
                .json()
                .await
                .context("failed to parse review threads response")?;
            anyhow::ensure!(
                response
                    .get("errors")
                    .is_none_or(serde_json::Value::is_null),
                "review threads GraphQL query returned errors"
            );
            let threads = response
                .pointer("/data/repository/pullRequest/reviewThreads")
                .context("review threads missing from GraphQL response")?;
            for node in threads
                .get("nodes")
                .and_then(serde_json::Value::as_array)
                .context("review thread nodes missing from GraphQL response")?
            {
                let flag =
                    |name: &str| node.get(name).and_then(serde_json::Value::as_bool) == Some(true);
                if let Some(id) = node
                    .pointer("/comments/nodes/0/databaseId")
                    .and_then(serde_json::Value::as_u64)
                {
                    states.insert(
                        id,
                        ReviewThreadState {
                            resolved: flag("isResolved"),
                            outdated: flag("isOutdated"),
                        },
                    );
                }
            }
            let page = threads.get("pageInfo");
            if page
                .and_then(|page| page.get("hasNextPage"))
                .and_then(serde_json::Value::as_bool)
                != Some(true)
            {
                return Ok(states);
            }
            cursor = page
                .and_then(|page| page.get("endCursor"))
                .and_then(serde_json::Value::as_str)
                .map(String::from);
            anyhow::ensure!(cursor.is_some(), "review threads page cursor missing");
        }
        anyhow::bail!("review threads exceed the supported pagination limit")
    }

    async fn fetch_issue_comment_feedback(
        &self,
        own_login: Option<&str>,
    ) -> anyhow::Result<Option<PriorReviewFeedback>> {
        let comments = self.list_issue_comments().await?;
        // Each run posts its own summary: start after the most recent one, so
        // earlier summaries never pull later ones in as discussion.
        let Some(summary) = comments
            .iter()
            .filter(|comment| Self::issue_comment_is_cururu(comment, own_login))
            .max_by_key(|comment| comment.id)
        else {
            return Ok(None);
        };
        let summary_login = summary.user.as_ref().map(|user| user.login.as_str());
        let mut replies: Vec<_> = comments
            .iter()
            .filter(|comment| comment.id > summary.id)
            // A summary posted concurrently is Cururu output, not discussion.
            .filter(|comment| !Self::issue_comment_is_cururu(comment, own_login))
            // Hidden usage bookkeeping is not something a person wrote.
            .filter(|comment| {
                !comment
                    .body
                    .as_deref()
                    .is_some_and(crate::review_usage::is_usage_only)
            })
            .filter_map(|comment| {
                let user = comment.user.as_ref()?;
                let is_cururu =
                    summary_login.is_some_and(|login| user.login.eq_ignore_ascii_case(login));
                (user.kind != "Bot" || is_cururu).then(|| {
                    (
                        comment.id,
                        PriorReviewComment {
                            author: user.login.clone(),
                            body: comment.body.as_deref().unwrap_or_default().to_owned(),
                        },
                    )
                })
            })
            .collect();
        // Count and length limits are applied by `prior_feedback::bound_feedback`,
        // which keeps the latest comments instead of failing.
        replies.sort_by_key(|(id, _)| *id);
        let replies: Vec<_> = replies.into_iter().map(|(_, comment)| comment).collect();
        if replies.is_empty() {
            return Ok(None);
        }
        Ok(Some(PriorReviewFeedback {
            location: "PR conversation after the previous Cururu summary".into(),
            comments: replies,
            resolved: false,
            summarized: false,
            decided: None,
        }))
    }

    async fn list_issue_comments(&self) -> anyhow::Result<Vec<IssueComment>> {
        const PAGE_SIZE: usize = 100;
        const MAX_PAGES: usize = 100;
        let mut comments = Vec::new();
        for page in 1..=MAX_PAGES {
            let url = format!(
                "{}/repos/{}/{}/issues/{}/comments?per_page={PAGE_SIZE}&direction=desc&page={page}",
                self.cfg.api_url, self.cfg.owner, self.cfg.repo, self.cfg.pr_number
            );
            let mut result: Vec<IssueComment> = retry_with_backoff(
                || async {
                    self.client
                        .get(&url)
                        .timeout(Duration::from_secs(15))
                        .header("Accept", "application/vnd.github+json")
                        .header("X-GitHub-Api-Version", "2026-03-10")
                        .bearer_auth(&self.cfg.token)
                        .send()
                        .await?
                        .error_for_status()?
                        .json::<Vec<IssueComment>>()
                        .await
                        .context("failed to list PR discussion comments")
                },
                3,
            )
            .await?;
            let last = result.len() < PAGE_SIZE;
            comments.append(&mut result);
            if last {
                return Ok(comments);
            }
        }
        anyhow::bail!("PR discussion history exceeds the supported pagination limit")
    }

    pub async fn create_review_comment(
        &self,
        head_sha: &str,
        path: &str,
        line: Option<u32>,
        body: &str,
    ) -> anyhow::Result<()> {
        let url = format!(
            "{}/repos/{}/{}/pulls/{}/comments",
            self.cfg.api_url, self.cfg.owner, self.cfg.repo, self.cfg.pr_number
        );
        let (line, subject_type) = line.map_or((None, Some("file")), |l| (Some(l), None));
        let payload = CreateReviewComment {
            body,
            commit_id: head_sha,
            path,
            line,
            subject_type,
        };
        // Not retried: a lost response may already have created the comment.
        let mut resp = self
            .client
            .post(&url)
            .timeout(Duration::from_secs(15))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2026-03-10")
            .bearer_auth(&self.cfg.token)
            .json(&payload)
            .send()
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "review comment submission outcome is unknown; check the PR before retrying"
                )
            })?;
        let status = resp.status();
        if !status.is_success() {
            let body = read_response_prefix(&mut resp, 4096).await;
            let detail = self.safe_provider_detail(&String::from_utf8_lossy(&body));
            anyhow::bail!(
                "failed to create review comment ({status}){}",
                if detail.is_empty() {
                    String::new()
                } else {
                    format!(": {detail}")
                }
            );
        }
        Ok(())
    }

    pub async fn create_pending_formal_review(
        &self,
        head_sha: &str,
        body: &str,
    ) -> anyhow::Result<u64> {
        let url = format!(
            "{}/repos/{}/{}/pulls/{}/reviews",
            self.cfg.api_url, self.cfg.owner, self.cfg.repo, self.cfg.pr_number
        );
        let review: CreatedPullRequestReview = self
            .client
            .post(&url)
            .timeout(Duration::from_secs(15))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2026-03-10")
            .bearer_auth(&self.cfg.token)
            .json(&PullRequestReviewBody {
                body,
                commit_id: head_sha,
                event: None,
            })
            .send()
            .await
            .context("failed to create pending Cururu review")?
            .error_for_status()
            .context("GitHub rejected the pending pull request review")?
            .json()
            .await
            .context("invalid pending pull request review response")?;
        Ok(review.id)
    }

    pub async fn submit_formal_review(&self, review_id: u64) -> anyhow::Result<()> {
        let url = format!(
            "{}/repos/{}/{}/pulls/{}/reviews/{review_id}/events",
            self.cfg.api_url, self.cfg.owner, self.cfg.repo, self.cfg.pr_number
        );
        let result: anyhow::Result<()> = async {
            self.client
                .post(&url)
                .timeout(Duration::from_secs(15))
                .header("Accept", "application/vnd.github+json")
                .header("X-GitHub-Api-Version", "2026-03-10")
                .bearer_auth(&self.cfg.token)
                .json(&SubmitPullRequestReview { event: "COMMENT" })
                .send()
                .await
                .context("failed to submit pending Cururu review")?
                .error_for_status()
                .context("GitHub rejected the formal pull request review")?;
            Ok(())
        }
        .await;
        if let Err(error) = result {
            if let Err(cleanup_error) = self.delete_pending_formal_review(review_id).await {
                return Err(error.context(format!(
                    "failed to clean up pending review after submission error: {cleanup_error:#}"
                )));
            }
            return Err(error);
        }
        Ok(())
    }

    pub async fn delete_pending_formal_review(&self, review_id: u64) -> anyhow::Result<()> {
        let url = format!(
            "{}/repos/{}/{}/pulls/{}/reviews/{review_id}",
            self.cfg.api_url, self.cfg.owner, self.cfg.repo, self.cfg.pr_number
        );
        self.client
            .delete(&url)
            .timeout(Duration::from_secs(15))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2026-03-10")
            .bearer_auth(&self.cfg.token)
            .send()
            .await
            .context("failed to discard pending Cururu review")?
            .error_for_status()
            .context("GitHub rejected pending review deletion")?;
        Ok(())
    }

    pub async fn formal_review_exists(
        &self,
        marker: &str,
        bot_login: &str,
    ) -> anyhow::Result<bool> {
        const PAGE_SIZE: usize = 100;
        const MAX_PAGES: usize = 100;
        for page in 1..=MAX_PAGES {
            let url = format!(
                "{}/repos/{}/{}/pulls/{}/reviews?per_page={PAGE_SIZE}&page={page}",
                self.cfg.api_url, self.cfg.owner, self.cfg.repo, self.cfg.pr_number
            );
            let reviews: Vec<PullRequestReview> = self
                .client
                .get(&url)
                .timeout(Duration::from_secs(15))
                .header("Accept", "application/vnd.github+json")
                .header("X-GitHub-Api-Version", "2026-03-10")
                .bearer_auth(&self.cfg.token)
                .send()
                .await
                .context("failed to list pull request reviews")?
                .error_for_status()
                .context("GitHub rejected pull request review listing")?
                .json()
                .await
                .context("invalid pull request review list")?;
            if reviews.iter().any(|review| {
                review
                    .body
                    .as_deref()
                    .is_some_and(|body| output::contains_marker_line(body, marker))
                    && review
                        .user
                        .as_ref()
                        .is_some_and(|user| user.login.eq_ignore_ascii_case(bot_login))
            }) {
                return Ok(true);
            }
            if reviews.len() < PAGE_SIZE {
                return Ok(false);
            }
        }
        anyhow::bail!("pull request reviews exceed the supported pagination limit")
    }

    /// Attempt to request the Cururu App bot as a reviewer. GitHub documents
    /// this endpoint for user and team logins; an App bot may be rejected with
    /// 422, which is reported as `false` so the formal review can still be posted.
    pub async fn request_app_reviewer(&self, login: &str) -> anyhow::Result<bool> {
        let url = format!(
            "{}/repos/{}/{}/pulls/{}/requested_reviewers",
            self.cfg.api_url, self.cfg.owner, self.cfg.repo, self.cfg.pr_number
        );
        let response = self
            .client
            .post(&url)
            .timeout(Duration::from_secs(15))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2026-03-10")
            .bearer_auth(&self.cfg.token)
            .json(&RequestReviewers { reviewers: [login] })
            .send()
            .await
            .context("failed to request Cururu as reviewer")?;
        if response.status() == reqwest::StatusCode::UNPROCESSABLE_ENTITY {
            return Ok(false);
        }
        response
            .error_for_status()
            .context("GitHub rejected the Cururu reviewer request")?;
        Ok(true)
    }

    pub async fn reply_review_comment(&self, id: u64, body: &str) -> anyhow::Result<()> {
        let url = format!(
            "{}/repos/{}/{}/pulls/{}/comments/{id}/replies",
            self.cfg.api_url, self.cfg.owner, self.cfg.repo, self.cfg.pr_number
        );
        self.client
            .post(&url)
            .timeout(Duration::from_secs(15))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2026-03-10")
            .bearer_auth(&self.cfg.token)
            .json(&ReviewCommentBody { body })
            .send()
            .await
            .context("failed to reply to pull request review comment")?
            .error_for_status()
            .context("GitHub rejected review-comment reply")?;
        Ok(())
    }

    /// Publish new inline findings while preserving all previously published
    /// comments as review history. Duplicate findings are identified by path
    /// and normalized body, independent of their current diff line.
    pub async fn reconcile_review_comments(
        &self,
        head_sha: &str,
        desired: &[ReviewCommentDraft],
    ) -> anyhow::Result<()> {
        let existing = self.list_review_comments().await?;
        let own_login = self.current_login().await;
        let cururu_existing: Vec<ReviewComment> = existing
            .into_iter()
            .filter(|c| Self::comment_is_cururu(c, own_login.as_deref()))
            .collect();

        // Map desired comments by (path, line) so multiple findings on the
        // same line merge into one comment.
        let desired_map = merge_desired_by_anchor(desired);

        let existing_findings: std::collections::HashSet<(String, String)> = cururu_existing
            .iter()
            .filter_map(|comment| {
                comment
                    .body
                    .as_deref()
                    .map(|body| (comment.path.clone(), normalize_finding_content(body)))
            })
            .collect();

        for (key, body) in &desired_map {
            if !existing_findings.contains(&(key.0.clone(), normalize_finding_content(body))) {
                self.create_review_comment(head_sha, &key.0, key.1, body)
                    .await?;
            }
        }

        Ok(())
    }

    pub async fn upsert_summary_comment(&self, body: &str) -> anyhow::Result<()> {
        if let Some(id) = self.find_existing_summary_comment().await? {
            self.update_issue_comment(id, body).await
        } else {
            self.create_issue_comment(body).await
        }
    }

    pub async fn upsert_limit_notice(&self, body: &str) -> anyhow::Result<()> {
        self.upsert_marked_comment(output::LIMIT_MARKER, body).await
    }

    /// Update Cururu's comment carrying `marker`, or create it.
    pub(crate) async fn upsert_marked_comment(
        &self,
        marker: &str,
        body: &str,
    ) -> anyhow::Result<()> {
        let own_login = self.current_login().await;
        for page in 1..=100 {
            let url = format!(
                "{}/repos/{}/{}/issues/{}/comments?per_page=100&page={page}",
                self.cfg.api_url, self.cfg.owner, self.cfg.repo, self.cfg.pr_number
            );
            let comments: Vec<IssueComment> = self
                .client
                .get(&url)
                .timeout(Duration::from_secs(15))
                .header("Accept", "application/vnd.github+json")
                .header("X-GitHub-Api-Version", "2026-03-10")
                .bearer_auth(&self.cfg.token)
                .send()
                .await?
                .error_for_status()?
                .json()
                .await
                .context("failed to list PR comments")?;
            let count = comments.len();
            for comment in comments {
                if Self::user_is_cururu(comment.user.as_ref(), own_login.as_deref())
                    && comment
                        .body
                        .as_deref()
                        .is_some_and(|value| value.lines().any(|line| line.starts_with(marker)))
                {
                    return self.update_issue_comment(comment.id, body).await;
                }
            }
            if count < 100 {
                return self.create_issue_comment(body).await;
            }
        }
        anyhow::bail!("too many PR comments to safely locate the Cururu notice")
    }

    pub async fn summary_has_head(&self, head_sha: &str) -> anyhow::Result<bool> {
        let comments = self.list_issue_comments().await?;
        let own_login = self.current_login().await;
        let state = format!("<!-- cururu:state:v1 head={head_sha} -->");
        let legacy = format!("{}{state}", output::marker());
        Ok(comments.iter().any(|comment| {
            Self::issue_comment_is_cururu(comment, own_login.as_deref())
                && comment
                    .body
                    .as_deref()
                    .is_some_and(|body| summary_header_matches(body, &state, &legacy))
        }))
    }

    /// The state recorded by the newest Cururu summary, if it has one. Only
    /// Cururu's own summaries count, and model text in them cannot write a
    /// marker (summaries neutralize `<!--`). A newer own summary without a
    /// marker makes the state unknown: returning an older state would skip
    /// files the newer review covered.
    pub async fn latest_reviewed_files(
        &self,
    ) -> anyhow::Result<Option<crate::incremental::ReviewedFiles>> {
        let comments = self.list_issue_comments().await?;
        let own_login = self.current_login().await;
        Ok(comments
            .iter()
            .filter(|comment| Self::issue_comment_is_cururu(comment, own_login.as_deref()))
            .max_by_key(|comment| comment.id)
            .and_then(|comment| crate::incremental::parse_marker(comment.body.as_deref()?)))
    }

    /// Post a new summary comment for this review run unless it already exists.
    /// Earlier summaries are kept as review history. Not retried: a lost
    /// response may already have created the comment.
    pub async fn publish_review_summary(&self, body: &str, run_id: &str) -> anyhow::Result<()> {
        let marker = output::run_marker(run_id);
        let own_login = self.current_login().await;
        let exists = self.list_issue_comments().await?.iter().any(|comment| {
            Self::issue_comment_is_cururu(comment, own_login.as_deref())
                && comment
                    .body
                    .as_deref()
                    .is_some_and(|body| output::contains_marker_line(body, &marker))
        });
        if exists {
            return Ok(());
        }
        self.create_confirmed_comment_once(body).await
    }

    async fn find_existing_summary_comment(&self) -> anyhow::Result<Option<u64>> {
        let url = format!(
            "{}/repos/{}/{}/issues/{}/comments?per_page=100",
            self.cfg.api_url, self.cfg.owner, self.cfg.repo, self.cfg.pr_number
        );
        let comments = retry_with_backoff(
            || async {
                self.client
                    .get(&url)
                    .timeout(Duration::from_secs(15))
                    .header("Accept", "application/vnd.github+json")
                    .header("X-GitHub-Api-Version", "2026-03-10")
                    .bearer_auth(&self.cfg.token)
                    .send()
                    .await?
                    .error_for_status()?
                    .json::<Vec<IssueComment>>()
                    .await
                    .context("failed to list PR comments")
            },
            3,
        )
        .await?;
        let own_login = self.current_login().await;

        Ok(comments
            .into_iter()
            .find(|c| Self::issue_comment_is_cururu(c, own_login.as_deref()))
            .map(|c| c.id))
    }

    /// The commit at the head of the repository's default branch.
    pub async fn default_branch_head(&self) -> anyhow::Result<String> {
        #[derive(Deserialize)]
        struct Repository {
            default_branch: String,
        }
        let get = |url: String| async move {
            self.client
                .get(&url)
                .timeout(Duration::from_secs(15))
                .header("Accept", "application/vnd.github+json")
                .header("X-GitHub-Api-Version", "2026-03-10")
                .bearer_auth(&self.cfg.token)
                .send()
                .await?
                .error_for_status()
                .map_err(anyhow::Error::from)
        };
        let repository: Repository = get(format!(
            "{}/repos/{}/{}",
            self.cfg.api_url, self.cfg.owner, self.cfg.repo
        ))
        .await?
        .json()
        .await
        .context("failed to read the repository")?;
        let reference: GitRef = get(format!(
            "{}/repos/{}/{}/git/ref/heads/{}",
            self.cfg.api_url,
            self.cfg.owner,
            self.cfg.repo,
            url_encode(&repository.default_branch)
        ))
        .await?
        .json()
        .await
        .context("failed to read the default branch")?;
        Ok(reference.object.sha)
    }

    /// Open an issue and return its URL. Not retried: a lost response after
    /// GitHub created the issue would otherwise open a duplicate.
    pub async fn create_issue(&self, title: &str, body: &str) -> anyhow::Result<String> {
        #[derive(Serialize)]
        struct CreateIssue<'a> {
            title: &'a str,
            body: &'a str,
        }
        #[derive(Deserialize)]
        struct CreatedIssue {
            html_url: String,
        }
        let url = format!(
            "{}/repos/{}/{}/issues",
            self.cfg.api_url, self.cfg.owner, self.cfg.repo
        );
        let response = self
            .client
            .post(&url)
            .timeout(Duration::from_secs(30))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2026-03-10")
            .bearer_auth(&self.cfg.token)
            .json(&CreateIssue { title, body })
            .send()
            .await
            .context("failed to send create issue request")?;
        let status = response.status();
        anyhow::ensure!(
            status.is_success(),
            "failed to create the GitHub issue ({status}); the workflow needs `issues: write`"
        );
        Ok(response
            .json::<CreatedIssue>()
            .await
            .context("failed to read the created issue")?
            .html_url)
    }

    pub async fn create_issue_comment(&self, body: &str) -> anyhow::Result<()> {
        let url = format!(
            "{}/repos/{}/{}/issues/{}/comments",
            self.cfg.api_url, self.cfg.owner, self.cfg.repo, self.cfg.pr_number
        );
        // Not retried: a lost response may already have created the comment.
        let mut resp = self
            .client
            .post(&url)
            .timeout(Duration::from_secs(15))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2026-03-10")
            .bearer_auth(&self.cfg.token)
            .json(&CreateIssueComment { body })
            .send()
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "comment submission outcome is unknown; check the PR before retrying"
                )
            })?;
        let status = resp.status();
        if !status.is_success() {
            let body = read_response_prefix(&mut resp, 4096).await;
            let detail = self.safe_provider_detail(&String::from_utf8_lossy(&body));
            anyhow::bail!(
                "failed to create GitHub PR summary comment ({status}){}",
                if detail.is_empty() {
                    String::new()
                } else {
                    format!(": {detail}")
                }
            );
        }
        Ok(())
    }

    /// Never retry: a lost response can mean the comment was already created.
    pub async fn create_confirmed_comment_once(&self, body: &str) -> anyhow::Result<()> {
        let url = format!(
            "{}/repos/{}/{}/issues/{}/comments",
            self.cfg.api_url, self.cfg.owner, self.cfg.repo, self.cfg.pr_number
        );
        let response = self
            .client
            .post(url)
            .timeout(Duration::from_secs(15))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2026-03-10")
            .bearer_auth(&self.cfg.token)
            .json(&CreateIssueComment { body })
            .send()
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "comment submission outcome is unknown; check the PR before retrying"
                )
            })?;
        anyhow::ensure!(
            response.status().is_success(),
            "comment submission failed (HTTP {}); check the PR before retrying",
            response.status().as_u16()
        );
        Ok(())
    }

    async fn update_issue_comment(&self, id: u64, body: &str) -> anyhow::Result<()> {
        let url = format!(
            "{}/repos/{}/{}/issues/comments/{id}",
            self.cfg.api_url, self.cfg.owner, self.cfg.repo
        );
        retry_with_backoff(
            || async {
                self.client
                    .patch(&url)
                    .timeout(Duration::from_secs(15))
                    .header("Accept", "application/vnd.github+json")
                    .header("X-GitHub-Api-Version", "2026-03-10")
                    .bearer_auth(&self.cfg.token)
                    .json(&CreateIssueComment { body })
                    .send()
                    .await
                    .context("failed to send update comment request")?
                    .error_for_status()
                    .context("failed to update GitHub PR summary comment")?;
                Ok(())
            },
            3,
        )
        .await
    }
}

#[async_trait]
impl ScmProvider for GitHubClient {
    async fn approve_change_request(
        &self,
        head: &str,
        body: &str,
    ) -> anyhow::Result<crate::scm::ApprovalOutcome> {
        Self::approve_change_request(self, head, body).await
    }
    async fn dismiss_stale_auto_approvals(&self, head: &str) -> anyhow::Result<usize> {
        Self::dismiss_stale_auto_approvals(self, head).await
    }
    async fn revoke_auto_approvals(&self) -> anyhow::Result<usize> {
        Self::revoke_auto_approvals(self).await
    }
    async fn upsert_auto_approval_notice(&self, body: &str) -> anyhow::Result<()> {
        Self::upsert_auto_approval_notice(self, body).await
    }
    async fn create_status_check(
        &self,
        name: &str,
        head: &str,
        conclusion: &str,
        title: &str,
        summary: &str,
    ) -> anyhow::Result<()> {
        Self::create_status_check(self, name, head, conclusion, title, summary).await
    }
    async fn review_usage_history(&self) -> anyhow::Result<crate::review_usage::UsageHistory> {
        Self::review_usage_history(self).await
    }

    async fn record_review_usage(
        &self,
        record: &crate::review_usage::UsageRecord,
    ) -> anyhow::Result<()> {
        Self::record_review_usage(self, record).await
    }
    async fn publish_review_summary(&self, body: &str, run_id: &str) -> anyhow::Result<()> {
        Self::publish_review_summary(self, body, run_id).await
    }
    async fn create_candidate_check(
        &self,
        check: &crate::scm::CandidateCheck<'_>,
    ) -> anyhow::Result<u64> {
        self.create_candidate_check_run(check).await
    }
    async fn finish_candidate_check(
        &self,
        check_id: u64,
        conclusion: &str,
        title: &str,
        summary: &str,
    ) -> anyhow::Result<()> {
        self.finish_candidate_check_run(check_id, conclusion, title, summary)
            .await
    }
    async fn fetch_head_sha(&self) -> anyhow::Result<String> {
        Self::fetch_head_sha(self).await
    }

    async fn fetch_diff_with_limit(&self, max_bytes: usize) -> anyhow::Result<(String, bool)> {
        Self::fetch_pr_diff_with_limit(self, max_bytes).await
    }

    async fn fetch_base_sha(&self) -> anyhow::Result<String> {
        Self::fetch_base_sha(self).await
    }

    async fn fetch_file_at_ref(&self, path: &str, revision: &str) -> anyhow::Result<String> {
        Self::fetch_file_at_ref(self, path, revision).await
    }

    async fn list_repository_paths_at_revision(
        &self,
        revision: &str,
    ) -> anyhow::Result<Vec<String>> {
        Self::list_repository_paths_at_revision(self, revision).await
    }

    async fn list_repository_entries_at_revision(
        &self,
        revision: &str,
    ) -> anyhow::Result<Vec<RepositoryEntry>> {
        Self::list_repository_entries_at_revision(self, revision).await
    }

    async fn fetch_repository_blob(
        &self,
        entry: &RepositoryEntry,
        revision: &str,
        max_bytes: usize,
    ) -> anyhow::Result<BlobContent> {
        Self::fetch_repository_blob(self, entry, revision, max_bytes).await
    }

    async fn fetch_prior_review_feedback(
        &self,
        options: &crate::prior_feedback::FeedbackOptions,
    ) -> anyhow::Result<Vec<PriorReviewFeedback>> {
        Self::fetch_prior_review_feedback(self, options).await
    }

    async fn list_finding_annotations(
        &self,
        revision: &str,
        source_names: &[String],
    ) -> anyhow::Result<Vec<FindingAnnotation>> {
        Self::list_check_annotations(self, revision, source_names).await
    }

    async fn list_review_comments(&self) -> anyhow::Result<Vec<ReviewComment>> {
        Self::list_review_comments(self).await
    }

    async fn reconcile_review_comments(
        &self,
        revision: &str,
        desired: &[ReviewCommentDraft],
    ) -> anyhow::Result<()> {
        Self::reconcile_review_comments(self, revision, desired).await
    }

    async fn has_summary_for_revision(&self, revision: &str) -> anyhow::Result<bool> {
        Self::summary_has_head(self, revision).await
    }

    async fn latest_reviewed_files(
        &self,
    ) -> anyhow::Result<Option<crate::incremental::ReviewedFiles>> {
        Self::latest_reviewed_files(self).await
    }

    async fn upsert_summary_comment(&self, body: &str) -> anyhow::Result<()> {
        Self::upsert_summary_comment(self, body).await
    }

    async fn upsert_limit_notice(&self, body: &str) -> anyhow::Result<()> {
        Self::upsert_limit_notice(self, body).await
    }

    async fn create_issue_comment(&self, body: &str) -> anyhow::Result<()> {
        Self::create_issue_comment(self, body).await
    }

    async fn create_confirmed_comment_once(&self, body: &str) -> anyhow::Result<()> {
        Self::create_confirmed_comment_once(self, body).await
    }

    async fn reply_review_comment(&self, comment_id: u64, body: &str) -> anyhow::Result<()> {
        Self::reply_review_comment(self, comment_id, body).await
    }

    async fn user_can_review(&self, login: &str) -> anyhow::Result<bool> {
        Self::user_can_review(self, login).await
    }

    async fn request_cururu_as_reviewer(&self, login: &str) -> anyhow::Result<bool> {
        Self::request_app_reviewer(self, login).await
    }

    async fn formal_review_exists(&self, marker: &str, login: &str) -> anyhow::Result<bool> {
        Self::formal_review_exists(self, marker, login).await
    }

    async fn create_pending_formal_review(
        &self,
        revision: &str,
        body: &str,
    ) -> anyhow::Result<u64> {
        Self::create_pending_formal_review(self, revision, body).await
    }

    async fn delete_pending_formal_review(&self, review_id: u64) -> anyhow::Result<()> {
        Self::delete_pending_formal_review(self, review_id).await
    }

    async fn submit_formal_review(&self, review_id: u64) -> anyhow::Result<()> {
        Self::submit_formal_review(self, review_id).await
    }

    async fn fetch_config_toml(&self, revision: &str) -> anyhow::Result<Option<String>> {
        Self::fetch_config_toml(self, revision).await
    }

    async fn fetch_repository_file_at_ref(
        &self,
        repository: &str,
        path: &str,
        revision: &str,
    ) -> anyhow::Result<String> {
        Self::fetch_repository_file_at_ref(self, repository, path, revision).await
    }

    async fn resolve_repository_ref(
        &self,
        repository: &str,
        reference: &str,
    ) -> anyhow::Result<String> {
        Self::resolve_repository_ref(self, repository, reference).await
    }

    fn is_cururu_review_comment(&self, comment: &ReviewComment, login: Option<&str>) -> bool {
        Self::comment_is_cururu(comment, login)
    }
}

/// Whether a summary body has `state_marker` where Cururu writes it: on the
/// second line after the summary marker, or concatenated on the first line in
/// summaries published before the marker got its own line.
fn summary_header_matches(body: &str, state_marker: &str, legacy_first_line: &str) -> bool {
    let mut lines = body.lines();
    let Some(first) = lines.next().map(str::trim_end) else {
        return false;
    };
    if first == output::marker() {
        return lines
            .next()
            .is_some_and(|line| line.trim_end() == state_marker);
    }
    first == legacy_first_line
}

/// Bot login this process can safely attribute to Cururu when `GET /user`
/// is unavailable (GitHub App installation tokens and Actions tokens).
fn fallback_bot_logins() -> Vec<String> {
    if let Ok(login) = std::env::var("CURURU_BOT_LOGIN") {
        let login = login.trim();
        if !login.is_empty()
            && login.len() <= 100
            && login
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_[]".contains(c))
        {
            return vec![login.to_owned()];
        }
    }
    if let Ok(slug) = std::env::var("GITHUB_APP_SLUG") {
        let slug = slug.trim().to_ascii_lowercase();
        if !slug.is_empty()
            && slug
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return vec![format!("{slug}[bot]")];
        }
    }
    if std::env::var("GITHUB_ACTIONS").is_ok_and(|value| value.eq_ignore_ascii_case("true")) {
        // The stock Action uses GITHUB_TOKEN; some users supply an App token
        // without GITHUB_APP_SLUG, whose default Cururu slug is `cururu`.
        return vec!["github-actions[bot]".into(), "cururu[bot]".into()];
    }
    // Local/CLI runs default to the Cururu App's login rather than trusting
    // any bot carrying a marker.
    vec!["cururu[bot]".into()]
}

async fn read_response_prefix(response: &mut reqwest::Response, max_bytes: usize) -> Vec<u8> {
    let mut body = Vec::with_capacity(max_bytes.min(1024));
    while body.len() < max_bytes {
        let Ok(Some(chunk)) = response.chunk().await else {
            break;
        };
        let remaining = max_bytes - body.len();
        body.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
    }
    body
}

/// GraphQL endpoint for a REST API base: `https://api.github.com` ->
/// `https://api.github.com/graphql`; GitHub Enterprise Server
/// `https://host/api/v3` -> `https://host/api/graphql`.
fn graphql_url(api_url: &str) -> String {
    let base = api_url.trim_end_matches('/');
    base.strip_suffix("/api/v3").map_or_else(
        || format!("{base}/graphql"),
        |host| format!("{host}/api/graphql"),
    )
}

fn normalize_finding_content(body: &str) -> String {
    body.replace(output::finding_marker(), "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

/// Group desired comments by (path, line) so findings on the same anchor merge
/// into a single comment body.
fn merge_desired_by_anchor(
    desired: &[ReviewCommentDraft],
) -> std::collections::HashMap<(String, Option<u32>), String> {
    let mut map: std::collections::HashMap<(String, Option<u32>), String> =
        std::collections::HashMap::new();
    for draft in desired {
        let entry = map.entry((draft.path.clone(), draft.line)).or_default();
        if !entry.is_empty() {
            entry.push_str("\n\n---\n\n");
        }
        entry.push_str(&draft.body);
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{body_json, body_partial_json, header, method, path, query_param},
    };

    #[test]
    fn check_run_list_requires_the_collection_field() {
        assert!(serde_json::from_str::<CheckRunList>(r#"{"check_runs":[]}"#).is_ok());
        assert!(serde_json::from_str::<CheckRunList>("{}").is_err());
        assert!(serde_json::from_str::<CheckRunList>(r#"{"check_runs":null}"#).is_err());
    }

    #[tokio::test]
    async fn shared_base_branch_resolves_to_its_commit() {
        let sha = "89abcdef0123456789abcdef0123456789abcdef";
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/standards/commits/release/v1"))
            .and(header("Accept", "application/vnd.github.sha"))
            .respond_with(ResponseTemplate::new(200).set_body_string(format!("{sha}\n")))
            .expect(1)
            .mount(&server)
            .await;
        let client = GitHubClient::new(&GitHubConfig {
            token: "fixture".into(),
            repository: "owner/repo".into(),
            owner: "owner".into(),
            repo: "repo".into(),
            pr_number: 1,
            api_url: server.uri(),
            server_url: "https://example.invalid".into(),
        })
        .unwrap();
        assert_eq!(
            client
                .resolve_repository_ref("acme/standards", "release/v1")
                .await
                .unwrap(),
            sha
        );
        // Characters Git allows in branch names reach the API percent-encoded.
        Mock::given(method("GET"))
            .and(path(
                "/repos/acme/standards/commits/feature%23123/a%C3%A7%C3%A3o%2Bx%25y",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_string(sha))
            .expect(1)
            .mount(&server)
            .await;
        assert_eq!(
            client
                .resolve_repository_ref("acme/standards", "feature#123/ação+x%y")
                .await
                .unwrap(),
            sha
        );
        // A full SHA is already pinned: no request is made for it.
        let pinned = "0123456789ABCDEF0123456789abcdef01234567";
        assert_eq!(
            client
                .resolve_repository_ref("acme/standards", pinned)
                .await
                .unwrap(),
            pinned.to_ascii_lowercase()
        );
    }

    #[tokio::test]
    async fn shared_base_reference_must_resolve_to_a_sha() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/standards/commits/main"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<html>not a sha</html>"))
            .mount(&server)
            .await;
        let client = GitHubClient::new(&GitHubConfig {
            token: "fixture".into(),
            repository: "owner/repo".into(),
            owner: "owner".into(),
            repo: "repo".into(),
            pr_number: 1,
            api_url: server.uri(),
            server_url: "https://example.invalid".into(),
        })
        .unwrap();
        assert!(
            client
                .resolve_repository_ref("acme/standards", "main")
                .await
                .unwrap_err()
                .to_string()
                .contains("did not resolve to a commit SHA")
        );
    }

    #[tokio::test]
    async fn repository_entries_carry_blob_ids_and_blob_reads_stay_within_budget() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/git/trees/rev"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "truncated": false,
                "tree": [
                    {"path": "big.txt", "type": "blob", "sha": "b1", "size": 40},
                    {"path": "small.txt", "type": "blob", "sha": "b2", "size": 4},
                    {"path": "vendor/sub", "type": "commit", "sha": "c1"}
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/git/blobs/b2"))
            .and(header("Accept", "application/vnd.github.raw"))
            .respond_with(ResponseTemplate::new(200).set_body_string("text"))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/git/blobs/b3"))
            .respond_with(ResponseTemplate::new(200).set_body_string("more than four bytes"))
            .expect(1)
            .mount(&server)
            .await;
        let client = GitHubClient::new(&GitHubConfig {
            token: "fixture".into(),
            repository: "owner/repo".into(),
            owner: "owner".into(),
            repo: "repo".into(),
            pr_number: 1,
            api_url: server.uri(),
            server_url: "https://example.invalid".into(),
        })
        .unwrap();
        let entries = client
            .list_repository_entries_at_revision("rev")
            .await
            .unwrap();
        assert_eq!(
            entries,
            [
                RepositoryEntry {
                    path: "big.txt".into(),
                    id: Some("b1".into()),
                    kind: RepositoryEntryKind::Blob,
                    size: Some(40),
                },
                RepositoryEntry {
                    path: "small.txt".into(),
                    id: Some("b2".into()),
                    kind: RepositoryEntryKind::Blob,
                    size: Some(4),
                },
                RepositoryEntry {
                    path: "vendor/sub".into(),
                    id: Some("c1".into()),
                    kind: RepositoryEntryKind::Gitlink,
                    size: None,
                },
            ]
        );
        // The tree size is enough to rule out a read.
        assert_eq!(
            client
                .fetch_repository_blob(&entries[0], "rev", 10)
                .await
                .unwrap(),
            BlobContent::TooLarge
        );
        assert_eq!(
            client
                .fetch_repository_blob(&entries[1], "rev", 10)
                .await
                .unwrap(),
            BlobContent::Text("text".into())
        );
        // Without a reported size the read itself stays bounded.
        let unknown = RepositoryEntry {
            path: "unknown.txt".into(),
            id: Some("b3".into()),
            kind: RepositoryEntryKind::Blob,
            size: None,
        };
        assert_eq!(
            client
                .fetch_repository_blob(&unknown, "rev", 4)
                .await
                .unwrap(),
            BlobContent::TooLarge
        );
    }

    #[tokio::test]
    async fn truncated_base_tree_is_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/git/trees/base"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"truncated":true,"tree":[]})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = GitHubClient::new(&GitHubConfig {
            token: "fixture".into(),
            repository: "owner/repo".into(),
            owner: "owner".into(),
            repo: "repo".into(),
            pr_number: 1,
            api_url: server.uri(),
            server_url: "https://example.invalid".into(),
        })
        .unwrap();
        assert!(
            client
                .list_repository_paths_at_revision("base")
                .await
                .unwrap_err()
                .to_string()
                .contains("truncated")
        );
    }

    #[tokio::test]
    async fn pr_conversation_is_collected_whole_and_cut_later() {
        for (count, chars) in [(10, 1), (11, 1), (1, 2000), (1, 2001)] {
            let server = MockServer::start().await;
            let mut comments = vec![
                serde_json::json!({"id":1,"body":output::marker(),"user":{"login":"cururu[bot]","type":"Bot"}}),
            ];
            for index in 0..count {
                comments.push(serde_json::json!({"id":index + 2,"body":"é".repeat(chars),"user":{"login":"human","type":"User"}}));
            }
            Mock::given(method("GET"))
                .and(path("/repos/owner/repo/issues/1/comments"))
                .respond_with(ResponseTemplate::new(200).set_body_json(comments))
                .expect(1)
                .mount(&server)
                .await;
            let client = GitHubClient::new(&GitHubConfig {
                token: "fixture".into(),
                repository: "owner/repo".into(),
                owner: "owner".into(),
                repo: "repo".into(),
                pr_number: 1,
                api_url: server.uri(),
                server_url: "https://example.invalid".into(),
            })
            .unwrap();
            let result = client
                .fetch_issue_comment_feedback(Some("cururu[bot]"))
                .await;
            // Count and length limits are applied by prior_feedback::bound_feedback.
            let feedback = result.unwrap().unwrap();
            assert_eq!(
                feedback.comments.len(),
                count,
                "count={count} chars={chars}"
            );
            assert_eq!(feedback.comments[0].body.chars().count(), chars);
        }
    }

    #[tokio::test]
    async fn pr_conversation_starts_after_the_latest_summary() {
        // Each v6 run posts its own summary; an older summary must not pull the
        // newer (long) summaries in as discussion and block the review.
        let server = MockServer::start().await;
        let long_summary = format!("{}{}", output::marker(), "x".repeat(8_000));
        let usage = crate::review_usage::UsageRecord::new("r", "h", None).marker();
        let comments = serde_json::json!([
            {"id":1,"body":long_summary,"user":{"login":"cururu[bot]","type":"Bot"}},
            {"id":2,"body":"old reply","user":{"login":"human","type":"User"}},
            {"id":3,"body":long_summary,"user":{"login":"cururu[bot]","type":"Bot"}},
            {"id":4,"body":usage,"user":{"login":"cururu[bot]","type":"Bot"}},
            {"id":5,"body":"/cururu review","user":{"login":"human","type":"User"}},
        ]);
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/issues/1/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(comments))
            .expect(1)
            .mount(&server)
            .await;
        let client = GitHubClient::new(&GitHubConfig {
            token: "fixture".into(),
            repository: "owner/repo".into(),
            owner: "owner".into(),
            repo: "repo".into(),
            pr_number: 1,
            api_url: server.uri(),
            server_url: "https://example.invalid".into(),
        })
        .unwrap();
        let feedback = client
            .fetch_issue_comment_feedback(Some("cururu[bot]"))
            .await
            .unwrap()
            .unwrap();
        let bodies: Vec<_> = feedback.comments.iter().map(|c| c.body.as_str()).collect();
        assert_eq!(bodies, ["/cururu review"]);
    }

    #[tokio::test]
    async fn a_later_cururu_notice_is_not_taken_for_the_summary() {
        let server = MockServer::start().await;
        let comments = serde_json::json!([
            {"id":1,"body":output::marker(),"user":{"login":"cururu[bot]","type":"Bot"}},
            {"id":2,"body":"human reply","user":{"login":"human","type":"User"}},
            {"id":3,"body":"<!-- cururu:diff-limit:v1 --> notice","user":{"login":"cururu[bot]","type":"Bot"}},
        ]);
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/issues/1/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(comments))
            .expect(1)
            .mount(&server)
            .await;
        let client = GitHubClient::new(&GitHubConfig {
            token: "fixture".into(),
            repository: "owner/repo".into(),
            owner: "owner".into(),
            repo: "repo".into(),
            pr_number: 1,
            api_url: server.uri(),
            server_url: "https://example.invalid".into(),
        })
        .unwrap();
        let feedback = client
            .fetch_issue_comment_feedback(Some("cururu[bot]"))
            .await
            .unwrap()
            .unwrap();
        let bodies: Vec<_> = feedback.comments.iter().map(|c| c.body.as_str()).collect();
        assert_eq!(
            bodies,
            ["human reply", "<!-- cururu:diff-limit:v1 --> notice"]
        );
    }

    fn feedback_client(server: &MockServer) -> GitHubClient {
        GitHubClient::new(&GitHubConfig {
            token: "fixture".into(),
            repository: "owner/repo".into(),
            owner: "owner".into(),
            repo: "repo".into(),
            pr_number: 1,
            api_url: server.uri(),
            server_url: "https://example.invalid".into(),
        })
        .unwrap()
    }

    /// Cururu threads with `replies` human replies each, root ids
    /// `1000 + thread * 100`, newest thread last.
    fn review_threads(threads: u64, replies: u64, body: &str) -> Vec<serde_json::Value> {
        let mut comments = Vec::new();
        for thread in 0..threads {
            let root_id = 1000 + thread * 100;
            comments.push(serde_json::json!({"id":root_id,"body":format!("<!-- cururu:finding --> finding {thread}"),"user":{"login":"cururu[bot]","type":"Bot"},"path":format!("src/{thread}.rs"),"line":1}));
            for reply in 0..replies {
                comments.push(serde_json::json!({"id":root_id + reply + 1,"in_reply_to_id":root_id,"body":format!("{reply}:{body}"),"user":{"login":"user","type":"User"},"path":format!("src/{thread}.rs"),"line":1}));
            }
        }
        comments
    }

    async fn mount_feedback(
        server: &MockServer,
        review_comments: Vec<serde_json::Value>,
        issue_comments: serde_json::Value,
    ) {
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/pulls/1/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(review_comments))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/issues/1/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(issue_comments))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn latest_reviewed_files_reads_only_the_newest_own_summary() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/user"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"login":"cururu[bot]","type":"Bot"})),
            )
            .mount(&server)
            .await;
        let state = |head: &str| crate::incremental::ReviewedFiles {
            head: head.into(),
            patches: [("a.rs".to_owned(), "1".repeat(32))].into(),
            uncovered: Vec::new(),
            verified: None,
            context: None,
            incremental_runs: 0,
            model: None,
        };
        let summary = |id: u64, head: &str, login: &str, kind: &str| {
            let marker = crate::incremental::render_marker(&state(head)).unwrap();
            serde_json::json!({"id":id,"body":format!("<!-- cururu:summary -->\n{marker}\nbody"),"user":{"login":login,"type":kind}})
        };
        mount_feedback(
            &server,
            Vec::new(),
            serde_json::json!([
                summary(30, "newest", "cururu[bot]", "Bot"),
                summary(10, "older", "cururu[bot]", "Bot"),
                // A person can paste a marker; it is not Cururu's state.
                summary(40, "forged", "someone", "User"),
            ]),
        )
        .await;
        let latest = feedback_client(&server)
            .latest_reviewed_files()
            .await
            .unwrap();
        assert_eq!(latest, Some(state("newest")));
    }

    #[tokio::test]
    async fn summary_has_head_accepts_the_new_line_and_legacy_concatenated_summary() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/user"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"login":"cururu[bot]","type":"Bot"})),
            )
            .mount(&server)
            .await;
        let comments = serde_json::json!([
            {"id":1,"body":"<!-- cururu:summary -->\n<!-- cururu:state:v1 head=new -->\nbody","user":{"login":"cururu[bot]","type":"Bot"}},
            {"id":2,"body":"<!-- cururu:summary --><!-- cururu:state:v1 head=legacy -->\nbody","user":{"login":"cururu[bot]","type":"Bot"}},
            {"id":3,"body":"<!-- cururu:summary -->\nbody\n<!-- cururu:state:v1 head=forged -->","user":{"login":"cururu[bot]","type":"Bot"}},
        ]);
        mount_feedback(&server, Vec::new(), comments).await;
        let client = feedback_client(&server);
        assert!(client.summary_has_head("new").await.unwrap());
        assert!(client.summary_has_head("legacy").await.unwrap());
        assert!(!client.summary_has_head("forged").await.unwrap());
    }

    #[tokio::test]
    async fn latest_reviewed_files_fails_closed_after_a_state_less_summary() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/user"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"login":"cururu[bot]","type":"Bot"})),
            )
            .mount(&server)
            .await;
        let state = crate::incremental::ReviewedFiles {
            head: "older".into(),
            patches: [("a.rs".to_owned(), "1".repeat(32))].into(),
            uncovered: Vec::new(),
            verified: None,
            context: None,
            incremental_runs: 0,
            model: None,
        };
        let marker = crate::incremental::render_marker(&state).unwrap();
        mount_feedback(
            &server,
            Vec::new(),
            serde_json::json!([
                {"id":10,"body":format!("<!-- cururu:summary -->\n{marker}\nbody"),
                 "user":{"login":"cururu[bot]","type":"Bot"}},
                // The newest own summary lost its marker (for example, the
                // state exceeded the marker size limit).
                {"id":50,"body":"<!-- cururu:summary -->\nno state",
                 "user":{"login":"cururu[bot]","type":"Bot"}},
            ]),
        )
        .await;
        let latest = feedback_client(&server)
            .latest_reviewed_files()
            .await
            .unwrap();
        assert_eq!(latest, None, "an older state must not be reused");
    }

    async fn mount_review_threads(server: &MockServer, resolved_roots: &[u64], open_roots: &[u64]) {
        let nodes: Vec<_> = resolved_roots
            .iter()
            .map(|id| (*id, true, false))
            .chain(open_roots.iter().map(|id| (*id, false, false)))
            .collect();
        mount_thread_states(server, &nodes).await;
    }

    /// GraphQL review threads as (root id, resolved, outdated).
    async fn mount_thread_states(server: &MockServer, states: &[(u64, bool, bool)]) {
        let nodes: Vec<_> = states
            .iter()
            .map(|(id, resolved, outdated)| serde_json::json!({"isResolved":resolved,"isOutdated":outdated,"comments":{"nodes":[{"databaseId":id}]}}))
            .collect();
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(header("Authorization", "Bearer fixture"))
            .and(body_partial_json(serde_json::json!({
                "variables":{"owner":"owner","repo":"repo","number":1,"cursor":null}
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data":{"repository":{"pullRequest":{"reviewThreads":{
                    "pageInfo":{"hasNextPage":false,"endCursor":null},
                    "nodes":nodes
                }}}}
            })))
            .expect(1)
            .mount(server)
            .await;
    }

    fn total_bytes(feedback: &[PriorReviewFeedback]) -> usize {
        feedback
            .iter()
            .map(crate::prior_feedback::feedback_bytes)
            .sum()
    }

    #[tokio::test]
    async fn resolved_threads_are_left_out_when_configured_none() {
        // The behavior before 6.3.0: no resolved thread reaches the model.
        let server = MockServer::start().await;
        let comments = review_threads(18, 1, &"x".repeat(800));
        let roots: Vec<u64> = (0..18).map(|thread| 1000 + thread * 100).collect();
        mount_feedback(&server, comments, serde_json::json!([])).await;
        mount_review_threads(&server, &roots, &[]).await;
        let feedback = feedback_client(&server)
            .fetch_prior_review_feedback(&crate::prior_feedback::FeedbackOptions::new(
                PriorFeedbackResolved::None,
            ))
            .await
            .unwrap();
        assert!(feedback.is_empty(), "{feedback:?}");
        server.verify().await;
    }

    #[tokio::test]
    async fn many_answered_resolved_threads_are_bounded_without_losing_any() {
        // 18 answered and resolved threads (~15 KB) once failed every review
        // with "prior feedback exceeds byte limit"; then the oldest were cut
        // and their decisions reopened. Now the newest fit in full and the
        // rest are summarized.
        let server = MockServer::start().await;
        let comments = review_threads(18, 1, &"x".repeat(800));
        let roots: Vec<u64> = (0..18).map(|thread| 1000 + thread * 100).collect();
        mount_feedback(&server, comments, serde_json::json!([])).await;
        mount_review_threads(&server, &roots, &[]).await;
        let feedback = feedback_client(&server)
            .fetch_prior_review_feedback(&crate::prior_feedback::FeedbackOptions::new(
                PriorFeedbackResolved::WithHumanReply,
            ))
            .await
            .unwrap();
        let (summaries, full): (Vec<_>, Vec<_>) =
            feedback.iter().cloned().partition(|entry| entry.summarized);
        assert!(total_bytes(&full) <= crate::prior_feedback::MAX_FEEDBACK_BYTES);
        assert!(total_bytes(&summaries) <= crate::prior_feedback::DEFAULT_SUMMARY_BYTES);
        assert_eq!(feedback.len(), 18);
        assert!(!summaries.is_empty() && full.len() < 18);
        assert!(feedback.iter().all(|entry| entry.resolved));
        assert_eq!(full.last().unwrap().location, "src/17.rs (line 1)");
        server.verify().await;
    }

    #[tokio::test]
    async fn only_resolved_threads_with_a_human_reply_enter_as_decisions() {
        let server = MockServer::start().await;
        let root = |id: u64, path: &str| serde_json::json!({"id":id,"body":"<!-- cururu:finding -->\n\n**MEDIUM**: Broad except hides errors\n\nDetails.","user":{"login":"cururu[bot]","type":"Bot"},"path":path,"line":4,"diff_hunk":"@@ -1,2 +1,4 @@\n a\n+b\n c\n+d"});
        let reply = |id: u64, root: u64, body: &str, login: &str, kind: &str| serde_json::json!({"id":id,"in_reply_to_id":root,"body":body,"user":{"login":login,"type":kind},"path":"x","line":4});
        let comments = vec![
            // 1: resolved; a full explanation, Cururu, then a short closing reply.
            root(1, "worker/loop.py"),
            reply(
                2,
                1,
                "No aplica: la cola reintenta el mensaje y lo envía a la DLQ tras 5 intentos.",
                "author",
                "User",
            ),
            reply(3, 1, "Understood.", "cururu[bot]", "Bot"),
            reply(4, 1, "Resolving.", "author", "User"),
            // 10: resolved, only Cururu replied.
            root(10, "a.py"),
            reply(11, 10, "Still applies.", "cururu[bot]", "Bot"),
            // 20: resolved, only another bot replied.
            root(20, "b.py"),
            reply(21, 20, "Automated note.", "dependabot[bot]", "Bot"),
            // 30: resolved with a human reply, code changed since.
            root(30, "c.py"),
            reply(31, 30, "Kept on purpose.", "author", "User"),
            // 40: open.
            root(40, "d.py"),
            reply(41, 40, "Will fix.", "author", "User"),
        ];
        mount_feedback(&server, comments, serde_json::json!([])).await;
        mount_thread_states(
            &server,
            &[
                (1, true, false),
                (10, true, false),
                (20, true, false),
                (30, true, true),
                (40, false, false),
            ],
        )
        .await;
        let feedback = feedback_client(&server)
            .fetch_prior_review_feedback(&crate::prior_feedback::FeedbackOptions::new(
                PriorFeedbackResolved::WithHumanReply,
            ))
            .await
            .unwrap();
        let locations: Vec<_> = feedback.iter().map(|e| e.location.as_str()).collect();
        assert_eq!(
            locations,
            ["worker/loop.py (line 4)", "c.py (line 4)", "d.py (line 4)"]
        );
        let decision = &feedback[0];
        assert!(decision.resolved);
        assert_eq!(
            decision.comments,
            vec![
                PriorReviewComment {
                    author: "cururu[bot]".into(),
                    body: "**MEDIUM**: Broad except hides errors".into(),
                },
                // Every human reply, so the explanation is not lost to the
                // closing one; Cururu's reply is left out.
                PriorReviewComment {
                    author: "author".into(),
                    body: "No aplica: la cola reintenta el mensaje y lo envía a la DLQ tras 5 intentos."
                        .into(),
                },
                PriorReviewComment {
                    author: "author".into(),
                    body: "Resolving.".into(),
                },
            ]
        );
        let decided = decision.decided.as_ref().unwrap();
        assert_eq!(decided.path, "worker/loop.py");
        assert_eq!(decided.title, "Broad except hides errors");
        assert_eq!(decided.line, Some(4));
        assert_eq!(
            decided.anchor,
            crate::prior_feedback::anchor_from_hunk("@@ -1,2 +1,4 @@\n a\n+b\n c\n+d", None)
        );
        assert_eq!(decided.anchor.as_ref().unwrap().lines, 4);
        assert!(!decided.code_changed);
        assert!(feedback[1].decided.as_ref().unwrap().code_changed);
        let open = &feedback[2];
        assert!(!open.resolved && open.decided.is_none());
        assert_eq!(open.comments.len(), 2);
        server.verify().await;
    }

    #[tokio::test]
    async fn with_reviewer_reply_ignores_the_pr_authors_replies() {
        for author_readable in [true, false] {
            let server = MockServer::start().await;
            let root = |id: u64| serde_json::json!({"id":id,"body":"<!-- cururu:finding -->\n\n**HIGH**: Finding","user":{"login":"cururu[bot]","type":"Bot"},"path":format!("src/{id}.rs"),"line":2,"diff_hunk":"@@ -1 +1,2 @@\n a\n+b"});
            let reply = |id: u64, root: u64, body: &str, login: &str| serde_json::json!({"id":id,"in_reply_to_id":root,"body":body,"user":{"login":login,"type":"User"},"path":"x","line":2});
            let comments = vec![
                // 1: only the PR author answered.
                root(1),
                reply(2, 1, "Kept on purpose.", "Author"),
                // 10: the author and a reviewer answered.
                root(10),
                reply(11, 10, "Kept on purpose.", "author"),
                reply(12, 10, "Agreed, the queue retries it.", "reviewer"),
            ];
            mount_feedback(&server, comments, serde_json::json!([])).await;
            mount_thread_states(&server, &[(1, true, false), (10, true, false)]).await;
            let pr = Mock::given(method("GET")).and(path("/repos/owner/repo/pulls/1"));
            let pr = if author_readable {
                pr.respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "head":{"sha":"h","ref":"h"},"base":{"sha":"b","ref":"main"},
                    "user":{"login":"author","type":"User"}
                })))
            } else {
                pr.respond_with(ResponseTemplate::new(404))
            };
            pr.mount(&server).await;
            let feedback = feedback_client(&server)
                .fetch_prior_review_feedback(&crate::prior_feedback::FeedbackOptions::new(
                    PriorFeedbackResolved::WithReviewerReply,
                ))
                .await
                .unwrap();
            if author_readable {
                assert_eq!(feedback.len(), 1, "{feedback:?}");
                assert_eq!(feedback[0].location, "src/10.rs (line 2)");
                let bodies: Vec<_> = feedback[0]
                    .comments
                    .iter()
                    .map(|c| c.body.as_str())
                    .collect();
                assert_eq!(
                    bodies,
                    ["**HIGH**: Finding", "Agreed, the queue retries it."]
                );
            } else {
                // Fail closed: without the author, no reply counts.
                assert!(feedback.is_empty(), "{feedback:?}");
            }
        }
    }

    #[tokio::test]
    async fn with_reviewer_reply_reads_the_author_only_for_an_eligible_decision() {
        let server = MockServer::start().await;
        // A resolved thread only Cururu answered cannot become a decision.
        let comments = vec![
            serde_json::json!({"id":1,"body":"<!-- cururu:finding -->\n\n**HIGH**: Finding","user":{"login":"cururu[bot]","type":"Bot"},"path":"a.rs","line":2}),
            serde_json::json!({"id":2,"in_reply_to_id":1,"body":"Still applies.","user":{"login":"cururu[bot]","type":"Bot"},"path":"a.rs","line":2}),
        ];
        mount_feedback(&server, comments, serde_json::json!([])).await;
        mount_thread_states(&server, &[(1, true, false)]).await;
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/pulls/1"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        let feedback = feedback_client(&server)
            .fetch_prior_review_feedback(&crate::prior_feedback::FeedbackOptions::new(
                PriorFeedbackResolved::WithReviewerReply,
            ))
            .await
            .unwrap();
        assert!(feedback.is_empty(), "{feedback:?}");
        server.verify().await;
    }

    #[tokio::test]
    async fn open_threads_fit_the_budget_keeping_the_newest_and_the_conversation() {
        let server = MockServer::start().await;
        let comments = review_threads(18, 1, &"y".repeat(800));
        let issue_comments = serde_json::json!([
            {"id":1,"body":output::marker(),"user":{"login":"cururu[bot]","type":"Bot"}},
            {"id":2,"body":"Please also cover the retry path.","user":{"login":"human","type":"User"}},
        ]);
        mount_feedback(&server, comments, issue_comments).await;
        let open: Vec<u64> = (0..18).map(|thread| 1000 + thread * 100).collect();
        mount_review_threads(&server, &[], &open).await;
        let feedback = feedback_client(&server)
            .fetch_prior_review_feedback(&crate::prior_feedback::FeedbackOptions::new(
                PriorFeedbackResolved::WithHumanReply,
            ))
            .await
            .unwrap();
        assert!(total_bytes(&feedback) <= crate::prior_feedback::MAX_FEEDBACK_BYTES);
        let conversation = feedback.last().unwrap();
        assert_eq!(
            conversation.comments[0].body,
            "Please also cover the retry path."
        );
        let threads = &feedback[..feedback.len() - 1];
        assert!(threads.len() < 18);
        // The newest thread is kept and threads stay oldest first.
        assert_eq!(threads.last().unwrap().location, "src/17.rs (line 1)");
        let first_kept = 18 - threads.len();
        assert_eq!(threads[0].location, format!("src/{first_kept}.rs (line 1)"));
    }

    #[tokio::test]
    async fn thread_reply_and_comment_limits_cut_instead_of_failing() {
        for (threads, replies, chars) in [(25, 1, 10), (1, 15, 10), (1, 1, 2_500)] {
            let server = MockServer::start().await;
            let body = "ã".repeat(chars);
            mount_feedback(
                &server,
                review_threads(threads, replies, &body),
                serde_json::json!([]),
            )
            .await;
            let feedback = feedback_client(&server)
                .fetch_prior_review_feedback(&crate::prior_feedback::FeedbackOptions::new(
                    PriorFeedbackResolved::WithHumanReply,
                ))
                .await
                .unwrap_or_else(|error| {
                    panic!("threads={threads} replies={replies} chars={chars}: {error}")
                });
            assert!(feedback.len() <= crate::prior_feedback::MAX_THREADS);
            for entry in &feedback {
                assert!(entry.comments.len() <= crate::prior_feedback::MAX_REPLIES_PER_THREAD + 1);
                for comment in &entry.comments {
                    assert!(
                        comment.body.chars().count() <= crate::prior_feedback::MAX_COMMENT_CHARS
                    );
                }
            }
            if chars > crate::prior_feedback::MAX_COMMENT_CHARS {
                assert!(
                    feedback[0].comments[1]
                        .body
                        .ends_with(crate::prior_feedback::TRUNCATION_MARK)
                );
            }
            if replies > crate::prior_feedback::MAX_REPLIES_PER_THREAD as u64 {
                // The latest replies are kept.
                assert!(feedback[0].comments.last().unwrap().body.starts_with("14:"));
                assert!(feedback[0].comments[1].body.starts_with("5:"));
            }
            if threads > crate::prior_feedback::MAX_THREADS as u64 {
                assert_eq!(feedback.len(), crate::prior_feedback::MAX_THREADS);
                assert_eq!(feedback.last().unwrap().location, "src/24.rs (line 1)");
            }
        }
    }

    #[tokio::test]
    async fn graphql_failure_keeps_every_thread_and_still_cuts() {
        let server = MockServer::start().await;
        mount_feedback(
            &server,
            review_threads(18, 1, &"z".repeat(800)),
            serde_json::json!([]),
        )
        .await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .respond_with(ResponseTemplate::new(502))
            .expect(1)
            .mount(&server)
            .await;
        let feedback = feedback_client(&server)
            .fetch_prior_review_feedback(&crate::prior_feedback::FeedbackOptions::new(
                PriorFeedbackResolved::WithHumanReply,
            ))
            .await
            .unwrap();
        // Without resolution data resolved threads are not filtered, so the
        // ~15 KB of threads is cut to the budget instead of failing.
        assert!(total_bytes(&feedback) <= crate::prior_feedback::MAX_FEEDBACK_BYTES);
        assert_eq!(feedback.last().unwrap().location, "src/17.rs (line 1)");
        server.verify().await;
    }

    #[tokio::test]
    async fn no_graphql_query_without_answered_cururu_threads() {
        let server = MockServer::start().await;
        // A Cururu finding without replies is not sent, so resolution is not needed.
        mount_feedback(
            &server,
            review_threads(3, 0, "unused"),
            serde_json::json!([]),
        )
        .await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        let feedback = feedback_client(&server)
            .fetch_prior_review_feedback(&crate::prior_feedback::FeedbackOptions::new(
                PriorFeedbackResolved::WithHumanReply,
            ))
            .await
            .unwrap();
        assert_eq!(feedback, Vec::new());
        server.verify().await;
    }

    #[test]
    fn graphql_endpoint_follows_the_rest_api_base() {
        assert_eq!(
            graphql_url("https://api.github.com"),
            "https://api.github.com/graphql"
        );
        assert_eq!(
            graphql_url("https://ghe.example/api/v3/"),
            "https://ghe.example/api/graphql"
        );
    }

    #[tokio::test]
    async fn check_runs_and_annotations_read_additional_pages() {
        let server = MockServer::start().await;
        let runs: Vec<_> = (0..100)
            .map(|id| serde_json::json!({"id":id,"name":"skip","conclusion":"success"}))
            .collect();
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/commits/head/check-runs"))
            .and(query_param("page", "1"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"check_runs":runs})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET")).and(path("/repos/owner/repo/commits/head/check-runs")).and(query_param("page", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"check_runs":[{"id":101,"name":"fixture","conclusion":"failure"}]}))).expect(1).mount(&server).await;
        let annotation = serde_json::json!({"path":"a","start_line":1,"annotation_level":"warning","message":"fixture"});
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/check-runs/101/annotations"))
            .and(query_param("page", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(vec![annotation.clone(); 100]))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/check-runs/101/annotations"))
            .and(query_param("page", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(vec![annotation]))
            .expect(1)
            .mount(&server)
            .await;
        let client = GitHubClient::new(&GitHubConfig {
            token: "fixture".into(),
            repository: "owner/repo".into(),
            owner: "owner".into(),
            repo: "repo".into(),
            pr_number: 1,
            api_url: server.uri(),
            server_url: "https://example.invalid".into(),
        })
        .unwrap();
        assert_eq!(
            client
                .list_check_annotations("head", &[])
                .await
                .unwrap()
                .len(),
            101
        );
    }

    #[tokio::test]
    async fn cururu_own_checks_are_not_read_as_analyzer_evidence() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/commits/head/check-runs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "check_runs": [
                    {"id": 1, "name": crate::hosted_publication::CHECK_RUN_NAME, "conclusion": "failure"},
                    {"id": 2, "name": crate::auto_approval::TRIAGE_CHECK_NAME, "conclusion": "neutral"},
                    {"id": 3, "name": "clippy", "conclusion": "failure"}
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/check-runs/3/annotations"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"path": "a", "start_line": 1, "annotation_level": "warning", "message": "lint"}
            ])))
            .expect(1)
            .mount(&server)
            .await;
        // Reading either Cururu check would hit an unmocked path and fail.
        let client = GitHubClient::new(&GitHubConfig {
            token: "fixture".into(),
            repository: "owner/repo".into(),
            owner: "owner".into(),
            repo: "repo".into(),
            pr_number: 1,
            api_url: server.uri(),
            server_url: "https://example.invalid".into(),
        })
        .unwrap();
        let annotations = client.list_check_annotations("head", &[]).await.unwrap();
        assert_eq!(annotations.len(), 1);
        assert_eq!(annotations[0].message, "lint");
        assert!(
            annotations[0].check_failed,
            "the failing check run is carried with its annotation"
        );
    }

    #[tokio::test]
    async fn an_explicitly_requested_check_name_is_not_skipped_as_cururu_own() {
        let server = MockServer::start().await;
        // Another integration may publish a check with Cururu's own name.
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/commits/head/check-runs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "check_runs": [
                    {"id": 1, "name": crate::hosted_publication::CHECK_RUN_NAME, "conclusion": "failure"}
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/check-runs/1/annotations"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"path": "a", "start_line": 1, "annotation_level": "failure", "message": "fixture"}
            ])))
            .expect(1)
            .mount(&server)
            .await;
        let client = GitHubClient::new(&GitHubConfig {
            token: "fixture".into(),
            repository: "owner/repo".into(),
            owner: "owner".into(),
            repo: "repo".into(),
            pr_number: 1,
            api_url: server.uri(),
            server_url: "https://example.invalid".into(),
        })
        .unwrap();
        let names = [crate::hosted_publication::CHECK_RUN_NAME.to_string()];
        let annotations = client.list_check_annotations("head", &names).await.unwrap();
        assert_eq!(annotations.len(), 1);
        assert_eq!(annotations[0].message, "fixture");
    }

    #[tokio::test]
    async fn issue_comment_pagination_propagates_later_page_failure() {
        let server = MockServer::start().await;
        let comments: Vec<_> = (0..100).map(|id| serde_json::json!({"id":id,"body":"fixture","user":{"login":"user","type":"User"}})).collect();
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/issues/1/comments"))
            .and(query_param("page", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(comments))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/issues/1/comments"))
            .and(query_param("page", "2"))
            .respond_with(ResponseTemplate::new(500))
            .expect(4)
            .mount(&server)
            .await;
        let client = GitHubClient::new(&GitHubConfig {
            token: "fixture".into(),
            repository: "owner/repo".into(),
            owner: "owner".into(),
            repo: "repo".into(),
            pr_number: 1,
            api_url: server.uri(),
            server_url: "https://example.invalid".into(),
        })
        .unwrap();
        assert!(client.list_issue_comments().await.is_err());
    }

    #[tokio::test]
    async fn issue_comment_pagination_limit_fails_instead_of_returning_partial_history() {
        let server = MockServer::start().await;
        let comments: Vec<_> = (0..100)
            .map(|id| serde_json::json!({"id":id,"body":"fixture","user":{"login":"user","type":"User"}}))
            .collect();
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/issues/1/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(comments))
            .expect(100)
            .mount(&server)
            .await;
        let client = GitHubClient::new(&GitHubConfig {
            token: "fixture".into(),
            repository: "owner/repo".into(),
            owner: "owner".into(),
            repo: "repo".into(),
            pr_number: 1,
            api_url: server.uri(),
            server_url: "https://example.invalid".into(),
        })
        .unwrap();
        assert!(
            client
                .list_issue_comments()
                .await
                .unwrap_err()
                .to_string()
                .contains("pagination limit")
        );
    }

    #[tokio::test]
    async fn summary_and_inline_comment_creation_fail_once_without_retrying() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/repos/owner/repo/issues/1/comments"))
            .respond_with(ResponseTemplate::new(500).set_body_string(format!(
                "{{\"message\":\"upstream failed for token {}\"}}",
                "fixture-token"
            )))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/repos/owner/repo/pulls/1/comments"))
            .respond_with(ResponseTemplate::new(502).set_body_string("bad gateway"))
            .expect(1)
            .mount(&server)
            .await;
        let client = GitHubClient::new(&GitHubConfig {
            token: "fixture-token".into(),
            repository: "owner/repo".into(),
            owner: "owner".into(),
            repo: "repo".into(),
            pr_number: 1,
            api_url: server.uri(),
            server_url: "https://github.com".into(),
        })
        .unwrap();
        let issue = client
            .create_issue_comment("body")
            .await
            .unwrap_err()
            .to_string();
        assert!(issue.contains("500"), "{issue}");
        assert!(!issue.contains("fixture-token"), "{issue}");
        let inline = client
            .create_review_comment("head", "a.rs", Some(1), "body")
            .await
            .unwrap_err()
            .to_string();
        assert!(inline.contains("502"), "{inline}");
        server.verify().await;
    }

    #[tokio::test]
    async fn confirmed_comment_failure_is_not_retried() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/repos/owner/repo/issues/1/comments"))
            .respond_with(ResponseTemplate::new(500).set_body_string("sensitive upstream detail"))
            .expect(1)
            .mount(&server)
            .await;
        let client = GitHubClient::new(&GitHubConfig {
            token: "token".into(),
            repository: "owner/repo".into(),
            owner: "owner".into(),
            repo: "repo".into(),
            pr_number: 1,
            api_url: server.uri(),
            server_url: "https://github.com".into(),
        })
        .unwrap();
        let error = client
            .create_confirmed_comment_once("test")
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("check the PR before retrying"));
        assert!(!error.contains("sensitive upstream detail"));
        server.verify().await;
    }

    #[tokio::test]
    async fn limit_notice_updates_only_its_own_comment() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/user"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"login": "cururu"})),
            )
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/issues/1/comments"))
            .and(query_param("page", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": 10, "body": "<!-- cururu:summary --> old review", "user": {"login":"cururu", "type":"User"}},
                {"id": 11, "body": "<!-- cururu:diff-limit:v1 --> old notice", "user": {"login":"cururu", "type":"User"}}
            ])))
            .expect(2).mount(&server).await;
        Mock::given(method("PATCH"))
            .and(path("/repos/owner/repo/issues/comments/11"))
            .and(body_json(serde_json::json!({"body":"new notice"})))
            .respond_with(ResponseTemplate::new(200))
            .expect(2)
            .mount(&server)
            .await;
        let client = GitHubClient::new(&GitHubConfig {
            token: "token".into(),
            repository: "owner/repo".into(),
            owner: "owner".into(),
            repo: "repo".into(),
            pr_number: 1,
            api_url: server.uri(),
            server_url: "https://github.com".into(),
        })
        .unwrap();
        client.upsert_limit_notice("new notice").await.unwrap();
        client.upsert_limit_notice("new notice").await.unwrap();
        server.verify().await;
    }

    #[tokio::test]
    async fn bounded_pr_diff_stops_reading_at_the_byte_limit() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/pulls/1"))
            .and(header("accept", "application/vnd.github.diff"))
            .respond_with(ResponseTemplate::new(200).set_body_string("0123456789".repeat(100)))
            .mount(&server)
            .await;
        let client = GitHubClient::new(&GitHubConfig {
            token: "token".into(),
            repository: "owner/repo".into(),
            owner: "owner".into(),
            repo: "repo".into(),
            pr_number: 1,
            api_url: server.uri(),
            server_url: "https://github.com".into(),
        })
        .unwrap();

        let (diff, truncated) = client.fetch_pr_diff_with_limit(32).await.unwrap();
        assert!(truncated);
        assert_eq!(diff, "0123456789".repeat(3) + "01");
    }

    #[tokio::test]
    async fn diff_http_errors_include_safe_detail_without_repository_identifiers() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/private-owner/private-repo/pulls/81"))
            .and(header("accept", "application/vnd.github.diff"))
            .respond_with(ResponseTemplate::new(406).set_body_json(serde_json::json!({
                "message": "Could not generate diff for private-owner/private-repo pull 81"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/private-owner/private-repo/pulls/81/files"))
            .respond_with(ResponseTemplate::new(406).set_body_json(serde_json::json!({
                "message": "Could not generate diff for private-owner/private-repo pull 81"
            })))
            .expect(1)
            .mount(&server)
            .await;
        let client = GitHubClient::new(&GitHubConfig {
            token: "secret-token".into(),
            repository: "private-owner/private-repo".into(),
            owner: "private-owner".into(),
            repo: "private-repo".into(),
            pr_number: 81,
            api_url: server.uri(),
            server_url: "https://github.com".into(),
        })
        .unwrap();

        let error = client
            .fetch_pr_diff_with_limit(4096)
            .await
            .unwrap_err()
            .to_string();

        assert!(error.contains("HTTP 406"));
        assert!(error.contains("Could not generate diff"));
        assert!(!error.contains("private-owner"));
        assert!(!error.contains("private-repo"));
        assert!(!error.contains("secret-token"));
        server.verify().await;
    }

    #[tokio::test]
    async fn falls_back_to_paginated_file_patches_when_host_rejects_full_diff() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/pulls/1"))
            .and(header("accept", "application/vnd.github.diff"))
            .respond_with(ResponseTemplate::new(406).set_body_json(serde_json::json!({
                "message": "Diff representation unavailable"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/pulls/1/files"))
            .and(query_param("per_page", "100"))
            .and(query_param("page", "1"))
            .and(header("accept", "application/vnd.github+json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {
                    "filename": "src/lib.rs",
                    "status": "modified",
                    "patch": "@@ -1 +1 @@\n-old()\n+new()"
                }
            ])))
            .expect(1)
            .mount(&server)
            .await;
        let client = GitHubClient::new(&GitHubConfig {
            token: "token".into(),
            repository: "owner/repo".into(),
            owner: "owner".into(),
            repo: "repo".into(),
            pr_number: 1,
            api_url: server.uri(),
            server_url: "https://github.com".into(),
        })
        .unwrap();

        let (diff, truncated) = client.fetch_pr_diff_with_limit(4096).await.unwrap();

        assert!(!truncated);
        assert!(diff.contains("diff --git a/src/lib.rs b/src/lib.rs"));
        assert!(diff.contains("@@ -1 +1 @@\n-old()\n+new()"));
        server.verify().await;
    }

    #[tokio::test]
    async fn refuses_file_patch_fallback_when_host_omits_any_patch() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/pulls/1"))
            .respond_with(ResponseTemplate::new(406))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/pulls/1/files"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"filename":"assets/image.bin","status":"modified"}
            ])))
            .mount(&server)
            .await;
        let client = GitHubClient::new(&GitHubConfig {
            token: "token".into(),
            repository: "owner/repo".into(),
            owner: "owner".into(),
            repo: "repo".into(),
            pr_number: 1,
            api_url: server.uri(),
            server_url: "https://github.com".into(),
        })
        .unwrap();

        let error = client
            .fetch_pr_diff_with_limit(4096)
            .await
            .unwrap_err()
            .to_string();

        assert!(error.contains("host omitted patches for 1 changed file"));
    }

    #[tokio::test]
    async fn empty_review_reconciliation_preserves_previous_cururu_inline_comments() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/pulls/1/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {
                    "id": 7,
                    "body": "<!-- cururu:finding --> Old inline finding.",
                    "user": {"login": "cururu[bot]", "type": "Bot"},
                    "path": "src/lib.rs",
                    "line": 12,
                    "subject_type": "line"
                }
            ])))
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/repos/owner/repo/pulls/comments/7"))
            .respond_with(ResponseTemplate::new(204))
            .expect(0)
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/repos/owner/repo/pulls/comments/7"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        let client = GitHubClient::new(&GitHubConfig {
            token: "token".into(),
            repository: "owner/repo".into(),
            owner: "owner".into(),
            repo: "repo".into(),
            pr_number: 1,
            api_url: server.uri(),
            server_url: "https://github.com".into(),
        })
        .unwrap();

        client
            .reconcile_review_comments("head-sha", &[])
            .await
            .unwrap();
        server.verify().await;
    }

    #[tokio::test]
    async fn review_reconciliation_does_not_repeat_same_finding_after_line_moves() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/pulls/1/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {
                    "id": 7,
                    "body": "<!-- cururu:finding -->\n\n**HIGH**: Unsafe input\n\nThe value reaches a shell.",
                    "user": {"login": "cururu[bot]", "type": "Bot"},
                    "path": "src/lib.rs",
                    "line": 12,
                    "subject_type": "line"
                }
            ])))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/repos/owner/repo/pulls/1/comments"))
            .respond_with(ResponseTemplate::new(201))
            .expect(0)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(204))
            .expect(0)
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;

        let client = GitHubClient::new(&GitHubConfig {
            token: "token".into(),
            repository: "owner/repo".into(),
            owner: "owner".into(),
            repo: "repo".into(),
            pr_number: 1,
            api_url: server.uri(),
            server_url: "https://github.com".into(),
        })
        .unwrap();

        client
            .reconcile_review_comments(
                "new-head",
                &[ReviewCommentDraft {
                    path: "src/lib.rs".into(),
                    line: Some(20),
                    body: "<!-- cururu:finding --> \n **high**:\n Unsafe Input   The value reaches a shell.".into(),
                }],
            )
            .await
            .unwrap();
        server.verify().await;
    }

    #[tokio::test]
    async fn review_finding_deduplication_checks_comment_pages_beyond_the_first() {
        let server = MockServer::start().await;
        let first_page: Vec<_> = (1..=100)
            .map(|id| {
                serde_json::json!({
                    "id": id,
                    "body": "human discussion",
                    "user": {"login": "reviewer", "type": "User"},
                    "path": "src/lib.rs",
                    "line": 1,
                    "subject_type": "line"
                })
            })
            .collect();
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/pulls/1/comments"))
            .and(query_param("page", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(first_page))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/pulls/1/comments"))
            .and(query_param("page", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {
                    "id": 101,
                    "body": "<!-- cururu:finding -->\n\n**HIGH**: Unsafe input\n\nThe value reaches a shell.",
                    "user": {"login": "cururu[bot]", "type": "Bot"},
                    "path": "src/lib.rs",
                    "line": 12,
                    "subject_type": "line"
                }
            ])))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/repos/owner/repo/pulls/1/comments"))
            .respond_with(ResponseTemplate::new(201))
            .expect(0)
            .mount(&server)
            .await;
        let client = GitHubClient::new(&GitHubConfig {
            token: "token".into(),
            repository: "owner/repo".into(),
            owner: "owner".into(),
            repo: "repo".into(),
            pr_number: 1,
            api_url: server.uri(),
            server_url: "https://github.com".into(),
        })
        .unwrap();

        client
            .reconcile_review_comments(
                "new-head",
                &[ReviewCommentDraft {
                    path: "src/lib.rs".into(),
                    line: Some(30),
                    body: "<!-- cururu:finding -->\n\n**HIGH**: Unsafe input\n\nThe value reaches a shell.".into(),
                }],
            )
            .await
            .unwrap();
        server.verify().await;
    }

    #[tokio::test]
    async fn changed_finding_is_added_without_editing_or_deleting_its_history() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/pulls/1/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {
                    "id": 7,
                    "body": "<!-- cururu:finding -->\n\n**HIGH**: Unsafe input\n\nOld explanation.",
                    "user": {"login": "cururu[bot]", "type": "Bot"},
                    "path": "src/lib.rs",
                    "line": 12,
                    "subject_type": "line"
                }
            ])))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/repos/owner/repo/pulls/1/comments"))
            .and(body_json(serde_json::json!({
                "body": "<!-- cururu:finding -->\n\n**HIGH**: Unsafe input\n\nNew explanation.",
                "commit_id": "new-head",
                "path": "src/lib.rs",
                "line": 12
            })))
            .respond_with(ResponseTemplate::new(201))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/repos/owner/repo/pulls/comments/7"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/repos/owner/repo/pulls/comments/7"))
            .respond_with(ResponseTemplate::new(204))
            .expect(0)
            .mount(&server)
            .await;

        let client = GitHubClient::new(&GitHubConfig {
            token: "token".into(),
            repository: "owner/repo".into(),
            owner: "owner".into(),
            repo: "repo".into(),
            pr_number: 1,
            api_url: server.uri(),
            server_url: "https://github.com".into(),
        })
        .unwrap();

        client
            .reconcile_review_comments(
                "new-head",
                &[ReviewCommentDraft {
                    path: "src/lib.rs".into(),
                    line: Some(12),
                    body: "<!-- cururu:finding -->\n\n**HIGH**: Unsafe input\n\nNew explanation."
                        .into(),
                }],
            )
            .await
            .unwrap();
        server.verify().await;
    }

    #[tokio::test]
    async fn fetches_shared_config_from_another_repository_with_token() {
        let server = MockServer::start().await;
        let commit = "0123456789abcdef0123456789abcdef01234567";
        Mock::given(method("GET"))
            .and(path(
                "/repos/acme/standards/contents/configs/cururu/base.toml",
            ))
            .and(query_param("ref", commit))
            .and(header("authorization", "Bearer installation-token"))
            .respond_with(ResponseTemplate::new(200).set_body_string("version = 1\n"))
            .mount(&server)
            .await;

        let client = GitHubClient::new(&GitHubConfig {
            token: "installation-token".into(),
            repository: "consumer/repo".into(),
            owner: "consumer".into(),
            repo: "repo".into(),
            pr_number: 1,
            api_url: server.uri(),
            server_url: "https://github.com".into(),
        })
        .unwrap();
        let body = client
            .fetch_repository_file_at_ref("acme/standards", "configs/cururu/base.toml", commit)
            .await
            .unwrap();
        assert_eq!(body, "version = 1\n");
    }

    #[tokio::test]
    async fn unsupported_app_bot_reviewer_request_falls_back_without_failing() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/repos/owner/repo/pulls/1/requested_reviewers"))
            .respond_with(ResponseTemplate::new(422))
            .mount(&server)
            .await;
        let client = GitHubClient::new(&GitHubConfig {
            token: "token".into(),
            repository: "owner/repo".into(),
            owner: "owner".into(),
            repo: "repo".into(),
            pr_number: 1,
            api_url: server.uri(),
            server_url: "https://github.com".into(),
        })
        .unwrap();
        assert!(!client.request_app_reviewer("cururu[bot]").await.unwrap());
    }

    #[tokio::test]
    async fn formal_review_records_bot_identity_marker() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/pulls/1/reviews"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"body":"<!-- cururu:formal-review:v1 head=abc -->", "user":{"login":"cururu[bot]","type":"Bot"}}
            ])))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/repos/owner/repo/pulls/1/reviews"))
            .and(body_json(serde_json::json!({
                "body": "Cururu review.",
                "commit_id": "abc"
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": 42})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/repos/owner/repo/pulls/1/reviews/42/events"))
            .and(body_json(serde_json::json!({"event": "COMMENT"})))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;
        let client = GitHubClient::new(&GitHubConfig {
            token: "token".into(),
            repository: "owner/repo".into(),
            owner: "owner".into(),
            repo: "repo".into(),
            pr_number: 1,
            api_url: server.uri(),
            server_url: "https://github.com".into(),
        })
        .unwrap();
        assert!(
            client
                .formal_review_exists("<!-- cururu:formal-review:v1 head=abc -->", "cururu[bot]")
                .await
                .unwrap()
        );
        let review_id = client
            .create_pending_formal_review("abc", "Cururu review.")
            .await
            .unwrap();
        client.submit_formal_review(review_id).await.unwrap();
    }

    #[tokio::test]
    async fn formal_review_exists_reads_later_pages() {
        let server = MockServer::start().await;
        let first_page: Vec<_> = (0..100)
            .map(|_| serde_json::json!({"body":"other", "user":{"login":"someone","type":"User"}}))
            .collect();
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/pulls/1/reviews"))
            .and(query_param("page", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!(first_page)))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/pulls/1/reviews"))
            .and(query_param("page", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"body":"<!-- cururu:formal-review:v1 head=abc -->\nCururu", "user":{"login":"cururu[bot]","type":"Bot"}}
            ])))
            .expect(1)
            .mount(&server)
            .await;
        let client = GitHubClient::new(&GitHubConfig {
            token: "token".into(),
            repository: "owner/repo".into(),
            owner: "owner".into(),
            repo: "repo".into(),
            pr_number: 1,
            api_url: server.uri(),
            server_url: "https://example.invalid".into(),
        })
        .unwrap();
        assert!(
            client
                .formal_review_exists("<!-- cururu:formal-review:v1 head=abc -->", "cururu[bot]")
                .await
                .unwrap()
        );
        server.verify().await;
    }

    #[tokio::test]
    async fn failed_formal_review_submission_discards_the_pending_review() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/repos/owner/repo/pulls/1/reviews/42/events"))
            .respond_with(ResponseTemplate::new(500))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/repos/owner/repo/pulls/1/reviews/42"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;
        let client = GitHubClient::new(&GitHubConfig {
            token: "token".into(),
            repository: "owner/repo".into(),
            owner: "owner".into(),
            repo: "repo".into(),
            pr_number: 1,
            api_url: server.uri(),
            server_url: "https://github.com".into(),
        })
        .unwrap();

        let error = client.submit_formal_review(42).await.unwrap_err();
        assert!(error.to_string().contains("GitHub rejected"));
        server.verify().await;
    }

    #[tokio::test]
    async fn prior_review_feedback_uses_github_thread_replies() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/pulls/1/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {
                    "id": 10,
                    "body": "<!-- cururu:finding --> Possible duplicate write.",
                    "user": {"login": "cururu[bot]", "type": "Bot"},
                    "path": "src/store.rs",
                    "line": 42,
                    "subject_type": "line"
                },
                {
                    "id": 11,
                    "in_reply_to_id": 10,
                    "body": "This operation is intentionally idempotent.",
                    "user": {"login": "maintainer", "type": "User"},
                    "path": "src/store.rs",
                    "line": 42,
                    "subject_type": "line"
                }
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/owner/repo/issues/1/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(Vec::<serde_json::Value>::new()))
            .mount(&server)
            .await;

        let client = GitHubClient::new(&GitHubConfig {
            token: "token".into(),
            repository: "owner/repo".into(),
            owner: "owner".into(),
            repo: "repo".into(),
            pr_number: 1,
            api_url: server.uri(),
            server_url: "https://github.com".into(),
        })
        .unwrap();

        let feedback = client
            .fetch_prior_review_feedback(&crate::prior_feedback::FeedbackOptions::new(
                PriorFeedbackResolved::WithHumanReply,
            ))
            .await
            .unwrap();
        let serialized = serde_json::to_string(&feedback).unwrap();
        assert!(serialized.contains("Possible duplicate write"));
        assert!(serialized.contains("intentionally idempotent"));
    }

    #[test]
    fn merge_desired_groups_same_anchor() {
        let drafts = vec![
            ReviewCommentDraft {
                path: "a.rs".into(),
                line: Some(1),
                body: "first".into(),
            },
            ReviewCommentDraft {
                path: "a.rs".into(),
                line: Some(1),
                body: "second".into(),
            },
            ReviewCommentDraft {
                path: "b.rs".into(),
                line: None,
                body: "file-level".into(),
            },
        ];
        let map = merge_desired_by_anchor(&drafts);
        assert_eq!(map.len(), 2);
        let merged = map.get(&("a.rs".to_string(), Some(1))).unwrap();
        assert!(merged.contains("first"));
        assert!(merged.contains("second"));
        assert!(merged.contains("---"));
        assert_eq!(map.get(&("b.rs".to_string(), None)).unwrap(), "file-level");
    }

    #[test]
    fn merge_desired_distinct_anchors_stay_separate() {
        let drafts = vec![
            ReviewCommentDraft {
                path: "a.rs".into(),
                line: Some(1),
                body: "x".into(),
            },
            ReviewCommentDraft {
                path: "a.rs".into(),
                line: Some(2),
                body: "y".into(),
            },
        ];
        let map = merge_desired_by_anchor(&drafts);
        assert_eq!(map.len(), 2);
    }

    fn comment(body: &str, login: &str, kind: &str) -> ReviewComment {
        ReviewComment {
            id: 1,
            in_reply_to_id: None,
            body: Some(body.into()),
            user: Some(ScmIdentity {
                login: login.into(),
                kind: kind.into(),
            }),
            path: "a.rs".into(),
            line: None,
            subject_type: None,
            diff_hunk: None,
            original_line: None,
        }
    }

    fn finding_comment(login: &str, kind: &str) -> ReviewComment {
        comment(&format!("{} body", output::finding_marker()), login, kind)
    }

    #[test]
    fn cururu_comment_matches_by_login_when_available() {
        let c = finding_comment("cururu[bot]", "Bot");
        assert!(GitHubClient::comment_is_cururu(&c, Some("cururu[bot]")));
    }

    #[test]
    fn cururu_comment_does_not_match_other_login() {
        let c = finding_comment("other[bot]", "Bot");
        assert!(!GitHubClient::comment_is_cururu(&c, Some("cururu[bot]")));
    }

    #[test]
    fn issue_comment_requires_its_marker_at_the_start() {
        let user = || {
            Some(ScmIdentity {
                login: "cururu[bot]".into(),
                kind: "Bot".into(),
            })
        };
        let valid = IssueComment {
            id: 1,
            body: Some(format!("{}\nbody", output::marker())),
            user: user(),
        };
        assert!(GitHubClient::issue_comment_is_cururu(
            &valid,
            Some("cururu[bot]")
        ));
        let spliced = IssueComment {
            id: 2,
            body: Some(format!("look\n{}", output::marker())),
            user: user(),
        };
        assert!(!GitHubClient::issue_comment_is_cururu(
            &spliced,
            Some("cururu[bot]")
        ));
        let mention = IssueComment {
            id: 3,
            body: Some(format!("reply\n{}", output::marker())),
            user: user(),
        };
        assert!(!GitHubClient::issue_comment_is_cururu(
            &mention,
            Some("cururu[bot]")
        ));
    }

    #[test]
    fn falls_back_only_to_the_expected_bot_when_login_is_unavailable() {
        let c = finding_comment("github-actions[bot]", "Bot");
        assert!(GitHubClient::user_is_cururu_with(
            c.user.as_ref(),
            None,
            Some("github-actions[bot]")
        ));
        let other = finding_comment("other[bot]", "Bot");
        assert!(!GitHubClient::user_is_cururu_with(
            other.user.as_ref(),
            None,
            Some("github-actions[bot]")
        ));
        assert!(!GitHubClient::user_is_cururu_with(
            c.user.as_ref(),
            None,
            None
        ));
    }

    #[test]
    fn does_not_touch_other_bot_without_marker() {
        // Another bot without the exclusive Cururu marker is not ours.
        let c = comment("no marker here", "other[bot]", "Bot");
        assert!(!GitHubClient::comment_is_cururu(&c, None));
    }

    #[test]
    fn a_human_reply_from_the_publishing_account_counts() {
        let root = ReviewComment {
            id: 1,
            in_reply_to_id: None,
            body: Some("<!-- cururu:finding -->\n\n**MEDIUM**: t".into()),
            user: Some(ScmIdentity {
                login: "alice".into(),
                kind: "User".into(),
            }),
            path: "src/a.rs".into(),
            line: Some(1),
            subject_type: None,
            diff_hunk: None,
            original_line: None,
        };
        let reply = ReviewComment {
            id: 2,
            in_reply_to_id: Some(1),
            body: Some("Not applicable: the retry covers it.".into()),
            user: Some(ScmIdentity {
                login: "alice".into(),
                kind: "User".into(),
            }),
            path: "src/a.rs".into(),
            line: Some(1),
            subject_type: None,
            diff_hunk: None,
            original_line: None,
        };
        let threads = GitHubClient::answered_threads(&[root, reply], Some("alice"));
        assert_eq!(threads.len(), 1);
        assert_eq!(threads[0].human_replies.len(), 1);
        assert_eq!(
            threads[0].human_replies[0].body,
            "Not applicable: the retry covers it."
        );
    }
}
