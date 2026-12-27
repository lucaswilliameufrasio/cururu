mod analysis;
mod auto_approval;
mod codebase;
mod context;
mod env;
mod github;
mod provider;
mod publication;
mod review;
mod schema;
mod scm;
mod summary;

#[cfg(test)]
mod tests;

pub use analysis::AnalysisConfig;
pub use auto_approval::{AutoApprovalConfig, AutoApprovalMode, AutoApprovalRule, Rereview};
pub use codebase::CodebaseConfig;
pub use context::ContextConfig;
pub use env::env_optional;
pub use github::GitHubConfig;
pub use provider::{LlmConfig, LlmProvider, parse_reasoning_effort};
pub use publication::PublicationConfig;
pub use review::{
    CommentMode, FailOn, PriorFeedbackResolved, ReviewConfig, ReviewPolicy, Severity,
};
pub use scm::ScmConfig;
pub use summary::SummaryConfig;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedBaseConfig {
    pub repository: String,
    /// `base_ref` as written: a full commit SHA, a branch, or a tag.
    pub reference: String,
    pub path: String,
}

impl SharedBaseConfig {
    /// Whether `base_ref` already names one immutable commit.
    pub fn is_pinned(&self) -> bool {
        is_full_commit_sha(&self.reference)
    }

    /// `base_ref` with how it is read, for status output.
    pub fn describe_reference(&self) -> String {
        let kind = if self.is_pinned() {
            "pinned commit"
        } else {
            "branch or tag, resolved on each run; a full commit SHA is recommended"
        };
        format!("{} ({kind})", self.reference)
    }
}

/// A full hexadecimal commit object name (SHA-1 or SHA-256).
pub fn is_full_commit_sha(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Any branch or tag name Git accepts (`git check-ref-format --branch`
/// rules), short (`main`) or full (`refs/heads/main`). Callers percent-encode
/// it before placing it in an API path.
// Git compares `.lock` case-sensitively; this is not a file extension check.
#[allow(clippy::case_sensitive_file_extension_comparisons)]
fn is_valid_ref_name(value: &str) -> bool {
    let forbidden_byte = |byte: u8| byte < 0x20 || byte == 0x7f || b" ~^:?*[\\".contains(&byte);
    !value.is_empty()
        && value != "@"
        && !value.starts_with(['-', '/'])
        && !value.ends_with(['/', '.'])
        && !value.contains("..")
        && !value.contains("//")
        && !value.contains("@{")
        && !value.bytes().any(forbidden_byte)
        && value
            .split('/')
            .all(|component| !component.starts_with('.') && !component.ends_with(".lock"))
}

#[derive(Clone)]
pub struct SharedConfigSnapshot {
    pub source: SharedBaseConfig,
    /// The commit `source.reference` resolved to when the review started;
    /// later checks read this commit, never the moving reference.
    pub commit: String,
    pub hash: String,
    pub client: std::sync::Arc<dyn crate::scm::ScmProvider>,
}

impl std::fmt::Debug for SharedConfigSnapshot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SharedConfigSnapshot")
            .field("source", &self.source)
            .field("commit", &self.commit)
            .field("hash", &self.hash)
            .field("client", &"[redacted]")
            .finish()
    }
}

use anyhow::{Context, bail};
use schema::CururuToml;

#[derive(Clone)]
pub struct EvaluatorConfig {
    pub mode: Option<crate::evaluation::EvaluationMode>,
    pub api_key: String,
    pub model: String,
    pub repository_allowed: bool,
}

impl std::fmt::Debug for EvaluatorConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EvaluatorConfig")
            .field("mode", &self.mode)
            .field("api_key", &"[redacted]")
            .field("model", &self.model)
            .field("repository_allowed", &self.repository_allowed)
            .finish()
    }
}

/// Serializes tests that change process environment variables with the tests
/// that read configuration from it, across modules.
#[cfg(test)]
pub mod test_env {
    use std::cell::Cell;
    use std::sync::{LazyLock, RwLock, RwLockReadGuard, RwLockWriteGuard};

    static LOCK: LazyLock<RwLock<()>> = LazyLock::new(|| RwLock::new(()));

    thread_local! {
        static WRITING: Cell<bool> = const { Cell::new(false) };
        /// Nested reads on this thread hold the lock once, so a reader never
        /// waits on itself behind a queued writer.
        static READING: Cell<usize> = const { Cell::new(0) };
    }

    /// Held while this thread reads the environment.
    pub struct ReadGuard(#[allow(dead_code)] Option<RwLockReadGuard<'static, ()>>);

    impl Drop for ReadGuard {
        fn drop(&mut self) {
            READING.with(|reading| reading.set(reading.get().saturating_sub(1)));
        }
    }

    /// Held while a test changes the environment.
    pub struct WriteGuard(#[allow(dead_code)] RwLockWriteGuard<'static, ()>);

    impl Drop for WriteGuard {
        fn drop(&mut self) {
            WRITING.with(|writing| writing.set(false));
        }
    }

    pub fn write() -> WriteGuard {
        let guard = LOCK
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        WRITING.with(|writing| writing.set(true));
        WriteGuard(guard)
    }

    /// Read access to the environment; free on the thread that holds the
    /// write side, and reentrant.
    pub fn read() -> Option<ReadGuard> {
        if WRITING.with(Cell::get) {
            return None;
        }
        let depth = READING.with(|reading| {
            let depth = reading.get();
            reading.set(depth + 1);
            depth
        });
        let guard = (depth == 0).then(|| {
            LOCK.read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        });
        Some(ReadGuard(guard))
    }
}

#[derive(Debug, Clone)]
pub struct AppConfig {
    /// Trusted repository base revision and hash of the loaded configuration.
    pub trusted_config_snapshot: Option<(String, Option<String>)>,
    pub shared_config_snapshot: Option<SharedConfigSnapshot>,
    pub source_control: ScmConfig,
    pub llm: LlmConfig,
    pub review: ReviewConfig,
    pub context: ContextConfig,
    pub summary: SummaryConfig,
    pub analysis: AnalysisConfig,
    pub auto_approval: AutoApprovalConfig,
    pub publication: PublicationConfig,
    pub codebase: CodebaseConfig,
    pub evaluator: EvaluatorConfig,
    /// Set by `/cururu review --full`: review the whole diff and carry
    /// nothing over from an earlier review. Not read from configuration.
    pub full_review_requested: bool,
    /// The configured model without an explicit override: `[provider].model`
    /// or the provider's default. The default of `[review.model_routing]`.
    pub configured_model: String,
    /// An explicit model override from `LLM_MODEL` (the Action's `llm_model`
    /// input), which `[review.model_routing]` must allow and which wins.
    pub model_override: Option<String>,
}

impl AppConfig {
    pub fn authorize_evaluator_for_repository(
        &mut self,
        identity: &crate::repository::RepositoryIdentity,
    ) -> anyhow::Result<()> {
        self.evaluator.repository_allowed = if self.evaluator.mode.is_some() {
            evaluator_repository_is_allowed(
                Some(identity),
                env::env_optional("CURURU_EVALUATOR_ALLOWED_REPOSITORIES").as_deref(),
            )?
        } else {
            false
        };
        Ok(())
    }

    pub fn from_local_env() -> anyhow::Result<Self> {
        Self::from_local_env_inner(true)
    }

    /// Environment configuration for a non-PR source: unlike
    /// [`Self::from_local_env`], never reads the Git `origin` remote.
    pub fn from_local_env_without_origin() -> anyhow::Result<Self> {
        Self::from_local_env_inner(false)
    }

    #[allow(clippy::too_many_lines)]
    fn from_local_env_inner(inspect_origin: bool) -> anyhow::Result<Self> {
        // Tests that change the environment hold the write side.
        #[cfg(test)]
        let _env = test_env::read();
        let provider = match env::env_optional("CURURU_PROVIDER") {
            Some(name) => LlmProvider::from_name(&name)
                .context("unsupported CURURU_PROVIDER; refusing to select a different provider")?,
            None => LlmProvider::OpenRouter,
        };
        let base_url =
            env::env_optional("LLM_BASE_URL").unwrap_or_else(|| provider.default_base_url());
        let model_override = env::env_optional("LLM_MODEL");
        let model = model_override
            .clone()
            .unwrap_or_else(|| provider.default_model().to_string());
        let ignore_globs = std::env::var("CURURU_IGNORE").unwrap_or_else(|_| {
            "**/Cargo.lock,**/package-lock.json,**/pnpm-lock.yaml,**/yarn.lock,**/dist/**,**/build/**".to_string()
        });
        let mut policy = env::env_optional("CURURU_PROFILE").map_or_else(
            || Ok(ReviewPolicy::default()),
            |value| review::profile_defaults(&value),
        )?;
        let evaluator_mode = env::env_optional("CURURU_EVALUATOR_MODE");
        let evaluator_mode = evaluator_mode
            .map(|value| {
                crate::evaluation::EvaluationMode::from_name(&value).ok_or_else(|| {
                    anyhow::anyhow!("invalid CURURU_EVALUATOR_MODE: expected observe or filter")
                })
            })
            .transpose()?;
        if let Some(value) = env::env_optional("CURURU_FAIL_ON") {
            policy.fail_on = FailOn::from_name(&value)
                .with_context(|| format!("invalid CURURU_FAIL_ON: {value}"))?;
        }

        let scm_provider =
            std::env::var("CURURU_SCM_PROVIDER").unwrap_or_else(|_| "github".to_string());
        let identity = if inspect_origin {
            crate::repository::github_identity_from_environment()?
        } else {
            crate::repository::github_identity_from_env_vars()?
        };
        if let Some(identity) = &identity {
            crate::repository::validate_github_adapter(identity, &scm_provider)?;
        }
        let repository = if let Some(identity) = &identity {
            let (owner, repo) = identity.owner_and_repository()?;
            format!("{owner}/{repo}")
        } else {
            String::new()
        };
        let evaluator_repository_allowed = if evaluator_mode.is_some() {
            evaluator_repository_is_allowed(
                identity.as_ref(),
                env::env_optional("CURURU_EVALUATOR_ALLOWED_REPOSITORIES").as_deref(),
            )?
        } else {
            false
        };
        let (api_url, server_url) = identity.as_ref().map_or_else(
            || {
                let default_identity = crate::repository::RepositoryIdentity {
                    host: None,
                    path: "owner/repository".into(),
                };
                crate::repository::github_host_urls(&default_identity)
            },
            crate::repository::github_host_urls,
        );
        Ok(Self {
            trusted_config_snapshot: None,
            shared_config_snapshot: None,
            source_control: ScmConfig {
                provider: scm_provider,
                token: env::env_optional("CURURU_SCM_TOKEN")
                    .or_else(|| env::env_optional("GITHUB_TOKEN"))
                    .unwrap_or_default(),
                repository,
                change_request_number: 0,
                api_url,
                web_url: server_url,
            },
            llm: LlmConfig {
                provider,
                base_url,
                api_key: env::env_optional("LLM_API_KEY").unwrap_or_default(),
                model,
                temperature: env::env_parse("LLM_TEMPERATURE", 0.1)?,
                max_output_tokens: env::env_parse("LLM_MAX_OUTPUT_TOKENS", 8000)?,
                reasoning_effort: env::env_optional("LLM_REASONING_EFFORT")
                    .map(|raw| parse_reasoning_effort(&raw))
                    .transpose()
                    .context("invalid LLM_REASONING_EFFORT")?
                    .flatten(),
            },
            review: ReviewConfig {
                max_diff_bytes: env::env_parse("CURURU_MAX_DIFF_BYTES", 180_000)?,
                chunk_bytes: env::env_parse("CURURU_CHUNK_BYTES", 45_000)?,
                ignore: env::build_globs(&ignore_globs)?,
                language: env::env_optional("CURURU_LANGUAGE").unwrap_or_else(|| "pt-BR".into()),
                tone: "neutral".into(),
                technical_level: "intermediate".into(),
                suggestion_detail: "detailed".into(),
                comment_mode: CommentMode::Inline,
                recommendations: false,
                prior_feedback_resolved: PriorFeedbackResolved::default(),
                prior_feedback_max_resolved: crate::prior_feedback::DEFAULT_MAX_RESOLVED,
                prior_feedback_summary_bytes: crate::prior_feedback::DEFAULT_SUMMARY_BYTES,
                max_reviews_per_pr: 0,
                model_routing: None,
                strategy: crate::review_strategy::ReviewStrategy::default(),
                policy,
            },
            context: ContextConfig::default(),
            summary: SummaryConfig::default(),
            analysis: AnalysisConfig::default(),
            auto_approval: AutoApprovalConfig::default(),
            publication: PublicationConfig::default(),
            codebase: CodebaseConfig::default(),
            evaluator: EvaluatorConfig {
                mode: evaluator_mode,
                api_key: env::env_optional("TYPESAFE_API_KEY").unwrap_or_default(),
                model: env::env_optional("TYPESAFE_MODEL").unwrap_or_else(|| "jev-latest".into()),
                repository_allowed: evaluator_repository_allowed,
            },
            full_review_requested: false,
            configured_model: provider.default_model().to_string(),
            model_override,
        })
    }

    pub fn compose_toml(base: &str, local: &str) -> anyhow::Result<String> {
        cururu_engine::config::compose_toml(base, local)
    }

    pub fn shared_base_from_toml(raw: &str) -> anyhow::Result<Option<SharedBaseConfig>> {
        let parsed = CururuToml::parse(raw)?;
        let Some(source) = parsed.config else {
            return Ok(None);
        };
        let (Some(repository), Some(reference), Some(path)) =
            (source.base, source.base_ref, source.base_path)
        else {
            bail!("[config] must define base, base_ref, and base_path together");
        };
        let mut repository_parts = repository.split('/');
        let owner = repository_parts.next().unwrap_or_default();
        let repo = repository_parts.next().unwrap_or_default();
        let valid_component = |part: &str| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
        };
        if !valid_component(owner) || !valid_component(repo) || repository_parts.next().is_some() {
            bail!("[config].base must be an owner/repository pair");
        }
        if !is_full_commit_sha(&reference) && !is_valid_ref_name(&reference) {
            bail!(
                "[config].base_ref must be a full commit SHA, a branch, or a tag (for example \"main\" or \"v1\")"
            );
        }
        let path = std::path::Path::new(&path);
        if path.as_os_str().is_empty()
            || path.is_absolute()
            || path.components().any(|component| {
                matches!(
                    component,
                    std::path::Component::ParentDir | std::path::Component::RootDir
                )
            })
        {
            bail!("[config].base_path must be a repository-relative path without '..'");
        }
        Ok(Some(SharedBaseConfig {
            repository,
            reference,
            path: path.to_string_lossy().into_owned(),
        }))
    }

    pub fn from_env() -> anyhow::Result<Self> {
        Self::from_repository_env()?.with_change_request_number()
    }

    /// Load PR configuration for callers that only read from source control.
    pub fn from_read_only_pr_env() -> anyhow::Result<Self> {
        Self::from_read_only_pr_env_with(crate::repository::run_github_cli)
    }

    fn from_read_only_pr_env_with(
        run: impl FnOnce(&[&str]) -> std::io::Result<std::process::Output>,
    ) -> anyhow::Result<Self> {
        let mut config = Self::from_hosted_repository()?;
        if config.source_control.token.is_empty()
            && config
                .source_control
                .provider
                .eq_ignore_ascii_case("github")
        {
            // gh without arguments returns the github.com token: never send
            // it to another host (GitHub Enterprise or a configured API URL).
            anyhow::ensure!(
                config.source_control.api_url.trim_end_matches('/') == "https://api.github.com",
                "set CURURU_SCM_TOKEN (or GITHUB_TOKEN): the GitHub CLI fallback only applies to \
                 github.com, and this repository uses {}",
                config.source_control.api_url
            );
            config.source_control.token = crate::repository::github_token_from_host_cli(run)?;
        }
        config.require_scm_token()?;
        config.with_change_request_number()
    }

    fn with_change_request_number(mut self) -> anyhow::Result<Self> {
        let pr_number = env::env_optional("CURURU_CHANGE_REQUEST_NUMBER")
            .or_else(|| env::env_optional("PR_NUMBER"))
            .or_else(|| {
                env::env_optional("GITHUB_REF_NAME")
                    .and_then(|v| v.split('/').next().map(String::from))
            })
            .and_then(|v| v.parse::<u64>().ok())
            .or_else(|| {
                crate::repository::change_request_number_from_host_cli(
                    &self.source_control.provider,
                )
            })
            .context("set CURURU_CHANGE_REQUEST_NUMBER or PR_NUMBER, or use an authenticated host CLI in an active change-request checkout")?;
        self.source_control.change_request_number = pr_number;
        Ok(self)
    }

    /// Configuration for a hosted repository without a change request, such
    /// as a codebase review: the repository and its token, no PR number.
    pub fn from_repository_env() -> anyhow::Result<Self> {
        let config = Self::from_hosted_repository()?;
        config.require_scm_token()?;
        Ok(config)
    }

    fn from_hosted_repository() -> anyhow::Result<Self> {
        let config = Self::from_local_env()?;
        anyhow::ensure!(
            !config.source_control.repository.is_empty(),
            "repository not configured; set CURURU_REPOSITORY or add an origin remote to this Git checkout"
        );
        Ok(config)
    }

    fn require_scm_token(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.source_control.token.is_empty(),
            "set CURURU_SCM_TOKEN (or GITHUB_TOKEN) env var"
        );
        Ok(())
    }

    pub fn require_llm_api_key(&self) -> anyhow::Result<()> {
        if self.llm.provider == LlmProvider::Bedrock {
            return crate::bedrock::check_configuration(&self.llm.api_key);
        }
        anyhow::ensure!(
            !self.llm.api_key.is_empty(),
            "LLM_API_KEY is required for review generation"
        );
        Ok(())
    }

    pub fn merge_toml_str(&mut self, raw: &str) -> anyhow::Result<()> {
        self.merge_toml(raw, false)
    }

    /// Validate one layer of a composed configuration (a repository file that
    /// extends a shared base, or the base itself): fields that may come from
    /// the other layer, such as `review.model_routing.allowed_models`, are
    /// checked only once the layers are composed with [`Self::merge_toml_str`].
    pub fn merge_toml_layer(&mut self, raw: &str) -> anyhow::Result<()> {
        self.merge_toml(raw, true)
    }

    #[allow(clippy::too_many_lines)]
    fn merge_toml(&mut self, raw: &str, layer: bool) -> anyhow::Result<()> {
        // Environment variables take precedence over the file.
        #[cfg(test)]
        let _env = test_env::read();
        let parsed = CururuToml::parse(raw)?;
        anyhow::ensure!(
            parsed.evaluator.is_none(),
            "[evaluator] is local-only; configure CURURU_EVALUATOR_MODE and TYPESAFE_API_KEY outside .cururu.toml"
        );

        // TOML provider fields apply only when the corresponding env var is NOT set
        if let Some(tp) = parsed.provider {
            if env::env_optional("CURURU_PROVIDER").is_none()
                && let Some(name) = tp.name
            {
                let p = LlmProvider::from_name(&name).context(
                    "unsupported provider name; refusing to select a different provider",
                )?;
                self.llm.provider = p;
                p.default_model().clone_into(&mut self.configured_model);
                if env::env_optional("LLM_BASE_URL").is_none() {
                    self.llm.base_url = p.default_base_url();
                }
                if env::env_optional("LLM_MODEL").is_none() {
                    self.llm.model = p.default_model().to_string();
                }
            }
            if env::env_optional("LLM_BASE_URL").is_none()
                && let Some(url) = tp.base_url
            {
                self.llm.base_url = url;
            }
            if let Some(model) = tp.model {
                self.configured_model.clone_from(&model);
                if env::env_optional("LLM_MODEL").is_none() {
                    self.llm.model = model;
                }
            }
            if env::env_optional("LLM_TEMPERATURE").is_none()
                && let Some(temperature) = tp.temperature
            {
                self.llm.temperature = temperature;
            }
            if env::env_optional("LLM_MAX_OUTPUT_TOKENS").is_none()
                && let Some(max_output_tokens) = tp.max_output_tokens
            {
                self.llm.max_output_tokens = max_output_tokens;
            }
            if env::env_optional("LLM_REASONING_EFFORT").is_none()
                && let Some(effort) = tp.reasoning_effort
            {
                self.llm.reasoning_effort = parse_reasoning_effort(&effort)
                    .context("invalid [provider].reasoning_effort")?;
            }
        }

        if let Some(tr) = parsed.review {
            if let Some(routing) = tr.model_routing
                && !(layer && routing.allowed_models.is_none())
            {
                self.review.model_routing = Some(
                    crate::model_routing::ModelRouting::from_toml(routing)
                        .context("invalid [review.model_routing]")?,
                );
            }
            if let Some(name) = tr.strategy {
                validate_choice(
                    "review.strategy",
                    &name,
                    crate::review_strategy::StrategyKind::NAMES,
                )?;
                self.review.strategy.kind = crate::review_strategy::StrategyKind::from_name(&name)
                    .context("validated review.strategy")?;
            }
            if let Some(reviewers) = tr.reviewers {
                if reviewers.secondary.is_some() {
                    self.review.strategy.secondary = reviewers.secondary;
                }
                if reviewers.adversarial.is_some() {
                    self.review.strategy.adversarial = reviewers.adversarial;
                }
            }
            if !layer {
                self.review
                    .strategy
                    .validate(self.review.model_routing.as_ref())?;
            }
            if let Some(v) = tr.max_diff_bytes {
                self.review.max_diff_bytes = v;
            }
            if let Some(v) = tr.chunk_bytes {
                self.review.chunk_bytes = v;
            }
            if let Some(patterns) = tr.ignore {
                self.review.ignore = env::build_globs(&patterns.join(","))?;
            }
            if env::env_optional("CURURU_LANGUAGE").is_none()
                && let Some(lang) = tr.language
            {
                self.review.language = lang;
            }
            if let Some(tone) = tr.tone {
                validate_choice(
                    "review.tone",
                    &tone,
                    cururu_engine::review_preferences::TONES,
                )?;
                self.review.tone = tone;
            }
            if let Some(level) = tr.technical_level {
                validate_choice(
                    "review.technical_level",
                    &level,
                    cururu_engine::review_preferences::TECHNICAL_LEVELS,
                )?;
                self.review.technical_level = level;
            }
            if let Some(detail) = tr.suggestion_detail {
                validate_choice(
                    "review.suggestion_detail",
                    &detail,
                    cururu_engine::review_preferences::SUGGESTION_DETAILS,
                )?;
                self.review.suggestion_detail = detail;
            }
            if let Some(mode) = tr.comment_mode
                && let Some(m) = CommentMode::from_name(&mode)
            {
                self.review.comment_mode = m;
            }
            if let Some(recommendations) = tr.recommendations {
                self.review.recommendations = recommendations;
            }
            if let Some(resolved) = tr.prior_feedback_resolved {
                validate_choice(
                    "review.prior_feedback_resolved",
                    &resolved,
                    PriorFeedbackResolved::NAMES,
                )?;
                self.review.prior_feedback_resolved =
                    PriorFeedbackResolved::from_name(&resolved)
                        .context("validated prior_feedback_resolved")?;
            }
            if let Some(max) = tr.prior_feedback_max_resolved {
                anyhow::ensure!(
                    max <= crate::prior_feedback::LIMIT_MAX_RESOLVED,
                    "review.prior_feedback_max_resolved must be at most {}",
                    crate::prior_feedback::LIMIT_MAX_RESOLVED
                );
                self.review.prior_feedback_max_resolved = max;
            }
            if let Some(bytes) = tr.prior_feedback_summary_bytes {
                anyhow::ensure!(
                    bytes <= crate::prior_feedback::LIMIT_SUMMARY_BYTES,
                    "review.prior_feedback_summary_bytes must be at most {}",
                    crate::prior_feedback::LIMIT_SUMMARY_BYTES
                );
                self.review.prior_feedback_summary_bytes = bytes;
            }
            if let Some(max) = tr.max_reviews_per_pr {
                self.review.max_reviews_per_pr = max;
            }

            if env::env_optional("CURURU_PROFILE").is_none()
                && let Some(profile) = tr.profile
            {
                self.review.policy = review::profile_defaults(&profile)?;
            }
        }

        if let Some(tp) = parsed.policy {
            if let Some(v) = tp.minimum_confidence {
                review::validate_confidence(v)?;
                self.review.policy.minimum_confidence = v;
            }
            if let Some(v) = tp.max_findings {
                self.review.policy.max_findings = v;
            }
            if env::env_optional("CURURU_FAIL_ON").is_none()
                && let Some(v) = tp.fail_on
            {
                self.review.policy.fail_on = FailOn::from_name(&v)
                    .with_context(|| format!("invalid policy.fail_on: {v}"))?;
            }
            if let Some(values) = tp.allowed_severities {
                let mut parsed = Vec::with_capacity(values.len());
                for value in values {
                    parsed.push(
                        Severity::from_name(&value).with_context(|| {
                            format!("invalid policy.allowed_severities: {value}")
                        })?,
                    );
                }
                self.review.policy.allowed_severities = parsed;
            }
            if let Some(v) = tp.suggested_changes {
                self.review.policy.suggested_changes = v;
            }
            match tp.incremental {
                None => {}
                Some(cururu_engine::config::IncrementalToml::Enabled(enabled)) => {
                    self.review.policy.incremental = if enabled {
                        cururu_engine::review_policy::Incremental::SameHead
                    } else {
                        cururu_engine::review_policy::Incremental::Off
                    };
                }
                Some(cururu_engine::config::IncrementalToml::Mode(mode)) => {
                    anyhow::ensure!(
                        mode == "changed_files",
                        "invalid policy.incremental: {mode:?}; expected true, false or \"changed_files\""
                    );
                    self.review.policy.incremental =
                        cururu_engine::review_policy::Incremental::ChangedFiles;
                }
            }
            if let Some(v) = tp.synthesis {
                self.review.policy.synthesis = v;
            }
            if let Some(v) = tp.focus {
                self.review.policy.focus = v;
            }
        }

        if let Some(tc) = parsed.context {
            if let Some(v) = tc.conventions {
                self.context.conventions = v;
            }
            if let Some(v) = tc.specifications {
                self.context.specifications = v;
            }
            if let Some(v) = tc.skills {
                self.context.skills = v;
            }
            if let Some(v) = tc.additional {
                self.context.additional = v;
            }
            if let Some(v) = tc.max_bytes {
                self.context.max_bytes = v;
            }
            if let Some(auto) = tc.auto {
                if let Some(v) = auto.enabled {
                    self.context.auto.enabled = v;
                }
                if let Some(v) = auto.max_bytes {
                    self.context.auto.max_bytes = v;
                }
                if let Some(v) = auto.max_files {
                    self.context.auto.max_files = v;
                }
                if let Some(v) = auto.per_file_bytes {
                    self.context.auto.per_file_bytes = v;
                }
                if let Some(v) = auto.include {
                    self.context.auto.include = v;
                }
                if let Some(v) = auto.exclude {
                    self.context.auto.exclude = v;
                }
            }
        }

        if let Some(ts) = parsed.summary {
            if let Some(v) = ts.show_cost {
                self.summary.show_cost = v;
            }
            if let Some(v) = ts.show_usage {
                self.summary.show_usage = v;
            }
            if let Some(value) = ts.logo_url {
                if value.is_empty() {
                    self.summary.logo_url = None;
                } else {
                    let url = url::Url::parse(&value).context("invalid summary.logo_url")?;
                    if url.scheme() != "https"
                        || url.host_str().is_none()
                        || !url.username().is_empty()
                        || url.password().is_some()
                    {
                        bail!(
                            "summary.logo_url must be an absolute HTTPS URL without embedded credentials"
                        );
                    }
                    self.summary.logo_url = Some(url.to_string());
                }
            }
        }

        if let Some(ta) = parsed.analysis {
            if let Some(v) = ta.enabled {
                self.analysis.enabled = v;
            }
            if let Some(v) = ta.manifest {
                self.analysis.manifest = Some(v);
            }
            if let Some(v) = ta.sarif_paths {
                self.analysis.sarif_paths = v;
            }
            if let Some(v) = ta.max_findings {
                self.analysis.max_findings = v;
            }
            if let Some(v) = ta.require_current_head {
                self.analysis.require_current_head = v;
            }
            if let Some(v) = ta.check_runs {
                self.analysis.check_runs = v;
            }
            if let Some(v) = ta.check_run_names {
                self.analysis.check_run_names = v;
            }
        }

        if let Some(approval) = parsed.auto_approval {
            self.merge_auto_approval(approval)?;
        }
        if let Some(v) = parsed.publication.and_then(|p| p.require_approval) {
            self.publication.require_approval = v;
        }
        if let Some(v) = parsed.codebase.and_then(|c| c.max_bytes) {
            anyhow::ensure!(v > 0, "codebase.max_bytes must be positive");
            self.codebase.max_bytes = v;
        }

        Ok(())
    }

    fn merge_auto_approval(
        &mut self,
        approval: cururu_engine::config::AutoApprovalToml,
    ) -> anyhow::Result<()> {
        let target = &mut self.auto_approval;
        if let Some(v) = approval.enabled {
            target.enabled = v;
        }
        if let Some(v) = approval.mode {
            target.mode = AutoApprovalMode::from_name(&v).with_context(|| {
                format!("invalid auto_approval.mode: {v}; expected enforce or observe")
            })?;
        }
        for (field, value) in [
            ("auto_approval.allowed_paths", approval.allowed_paths),
            ("auto_approval.blocked_paths", approval.blocked_paths),
        ] {
            let Some(patterns) = value else { continue };
            for pattern in &patterns {
                globset::Glob::new(pattern)
                    .with_context(|| format!("invalid {field} pattern: {pattern}"))?;
            }
            if field.ends_with("allowed_paths") {
                target.allowed_paths = patterns;
            } else {
                target.blocked_paths = patterns;
            }
        }
        if let Some(v) = approval.max_changed_files {
            anyhow::ensure!(v > 0, "auto_approval.max_changed_files must be positive");
            target.max_changed_files = v;
        }
        if let Some(v) = approval.max_changed_lines {
            anyhow::ensure!(v > 0, "auto_approval.max_changed_lines must be positive");
            target.max_changed_lines = v;
        }
        if let Some(v) = approval.rereview {
            target.rereview = Rereview::from_name(&v).with_context(|| {
                format!("invalid auto_approval.rereview: {v}; expected full or changed_files")
            })?;
        }
        if let Some(v) = approval.full_review_every {
            anyhow::ensure!(v > 0, "auto_approval.full_review_every must be positive");
            target.full_review_every = v;
        }
        if let Some(v) = approval.block_on {
            target.block_on = Severity::from_name(&v).with_context(|| {
                format!(
                    "invalid auto_approval.block_on: {v}; expected critical, high, medium or low"
                )
            })?;
        }
        if let Some(rules) = approval.rules {
            target.rules = rules
                .into_iter()
                .enumerate()
                .map(|(index, rule)| auto_approval_rule(index, rule))
                .collect::<anyhow::Result<_>>()?;
        }
        Ok(())
    }
}

fn auto_approval_rule(
    index: usize,
    rule: cururu_engine::config::AutoApprovalRuleToml,
) -> anyhow::Result<AutoApprovalRule> {
    let field = format!("auto_approval.rules[{index}]");
    anyhow::ensure!(!rule.paths.is_empty(), "{field}.paths must not be empty");
    for pattern in &rule.paths {
        globset::Glob::new(pattern)
            .with_context(|| format!("invalid {field}.paths pattern: {pattern}"))?;
    }
    let block_on = rule
        .block_on
        .map(|value| {
            Severity::from_name(&value).with_context(|| {
                format!("invalid {field}.block_on: {value}; expected critical, high, medium or low")
            })
        })
        .transpose()?;
    let approve = rule.approve.unwrap_or(true);
    anyhow::ensure!(
        !approve || block_on.is_some(),
        "{field} changes nothing: set approve = false or block_on"
    );
    Ok(AutoApprovalRule {
        purpose: rule.purpose.unwrap_or_default(),
        paths: rule.paths,
        approve,
        block_on,
    })
}

fn evaluator_repository_is_allowed(
    identity: Option<&crate::repository::RepositoryIdentity>,
    allowlist: Option<&str>,
) -> anyhow::Result<bool> {
    let Some(identity) = identity else {
        return Ok(false);
    };
    let Some(allowlist) = allowlist else {
        return Ok(false);
    };
    let current_key = evaluator_repository_key(identity)?;
    let mut allowed = false;

    for entry in allowlist.split(',') {
        let entry = entry.trim();
        anyhow::ensure!(
            !entry.is_empty(),
            "CURURU_EVALUATOR_ALLOWED_REPOSITORIES contains an empty entry"
        );
        let allowed_identity =
            crate::repository::RepositoryIdentity::parse(entry).with_context(|| {
                format!("invalid repository in CURURU_EVALUATOR_ALLOWED_REPOSITORIES: {entry}")
            })?;
        if evaluator_repository_key(&allowed_identity)? == current_key {
            allowed = true;
        }
    }

    Ok(allowed)
}

fn evaluator_repository_key(
    identity: &crate::repository::RepositoryIdentity,
) -> anyhow::Result<String> {
    let (owner, repository) = identity.owner_and_repository()?;
    // A bare `owner/repo` says nothing about the host. Use the host the SCM
    // client actually talks to, so a listing meant for github.com cannot
    // authorize the same path on an Enterprise server.
    let host = identity.host.clone().or_else(scm_environment_host);
    let host = host.as_deref().unwrap_or("github.com");
    Ok(format!("{host}/{owner}/{repository}"))
}

/// Host of the configured SCM server, when the environment sets one.
fn scm_environment_host() -> Option<String> {
    ["CURURU_SCM_SERVER_URL", "GITHUB_SERVER_URL"]
        .iter()
        .find_map(|name| {
            std::env::var(name)
                .ok()
                .filter(|value| !value.trim().is_empty())
        })
        .and_then(|url| url::Url::parse(&url).ok())
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
}

use cururu_engine::config::validate_choice;
