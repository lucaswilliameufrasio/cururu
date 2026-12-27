//! Opt-in model selection per PR (`[review.model_routing]`).
//!
//! The trusted configuration lists the models a review may use and ordered
//! rules that pick a cheaper (or stronger) model for some PRs. The choice
//! only changes the model name: the provider, base URL and credential stay
//! the configured ones. The decision reads the whole PR diff, before
//! `review.ignore` and before an incremental review selects files, so a PR
//! cannot reach a cheaper model by hiding files from the review.
//!
//! Precedence: an explicit override (`LLM_MODEL`, the Action's `llm_model`
//! input) wins; then, for advisory reviews only, the first rule whose
//! conditions all hold; otherwise the default model. A review that decides
//! auto-approval or a `fail_on` gate never takes a rule's model in this
//! pilot. Every model involved must be listed in `allowed_models`, checked
//! before any model call.
//!
//! `critical_model` with `critical_paths` mixes models within one review:
//! files on a critical path are chunked first, every chunk that contains one
//! goes to `critical_model`, and the other chunks keep the review's model.
//! It applies to deciding reviews too, since it only changes which model
//! reads those chunks, and not with an explicit override, which forces one
//! model for the whole review.

use anyhow::Context as _;
use globset::{Glob, GlobSet, GlobSetBuilder};

/// `[review.model_routing]` after validation.
#[derive(Debug, Clone)]
pub struct ModelRouting {
    pub allowed_models: Vec<String>,
    pub rules: Vec<ModelRule>,
    /// `critical_model` and `critical_paths`, when both are set.
    pub critical: Option<CriticalRoute>,
    /// Which file declared `allowed_models` (the repository file or the
    /// shared base), for error messages; set once the files are merged.
    pub allowed_models_source: Option<String>,
}

/// One `[[review.model_routing.rules]]` entry.
#[derive(Debug, Clone)]
pub struct ModelRule {
    pub id: String,
    pub model: String,
    pub all_paths: Vec<String>,
    matcher: GlobSet,
    pub max_changed_files: Option<usize>,
    pub max_changed_lines: Option<usize>,
}

/// Chunks touching these paths are reviewed with `model`.
#[derive(Debug, Clone)]
pub struct CriticalRoute {
    pub model: String,
    pub paths: Vec<String>,
    matcher: GlobSet,
}

impl CriticalRoute {
    #[must_use]
    pub fn matches(&self, path: &str) -> bool {
        self.matcher.is_match(path)
    }
}

/// Why the default model was used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DefaultReason {
    /// The section has no rules (for example, only a critical route).
    NoRules,
    /// No rule had all of its conditions met.
    NoRuleMatched,
    /// A changed path could not be read safely (a quoted path), so the
    /// complete list of changes is not confirmed.
    ChangesUnconfirmed,
    /// The review decides auto-approval or a `fail_on` gate: rules apply only
    /// to advisory reviews.
    DecidingReview,
}

/// Where the effective model came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChoiceSource {
    Override,
    Rule(String),
    Default(DefaultReason),
}

/// The model a review uses and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelChoice {
    pub model: String,
    pub source: ChoiceSource,
}

impl ModelChoice {
    /// One line for the summary and the log.
    #[must_use]
    pub fn reason(&self) -> String {
        match &self.source {
            ChoiceSource::Override => "explicit override (`LLM_MODEL` / `llm_model`)".into(),
            ChoiceSource::Rule(id) => format!("rule `{id}`"),
            ChoiceSource::Default(DefaultReason::NoRules) => "default model".into(),
            ChoiceSource::Default(DefaultReason::NoRuleMatched) => {
                "default model (no rule matched)".into()
            }
            ChoiceSource::Default(DefaultReason::ChangesUnconfirmed) => {
                "default model (the complete list of changes could not be confirmed)".into()
            }
            ChoiceSource::Default(DefaultReason::DecidingReview) => {
                "default model (rules apply only to advisory reviews, not with auto-approval or fail_on)"
                    .into()
            }
        }
    }
}

/// One changed file of the whole PR diff, before any filter: every path it
/// touches (both sides of a rename or copy) and its added plus removed lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutingFile {
    pub paths: Vec<String>,
    pub changed_lines: usize,
}

/// What the decision reads from the PR. `None` in `files` means a path could
/// not be read safely.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoutingInput {
    pub files: Option<Vec<RoutingFile>>,
}

impl RoutingInput {
    /// Built from the parsed PR diff before `review.ignore` is applied.
    #[must_use]
    pub fn from_files(files: &[crate::diff::ChangedFile]) -> Self {
        let mut routing_files = Vec::with_capacity(files.len());
        for file in files {
            let Ok(paths) = crate::auto_approval::touched_paths(file) else {
                return Self { files: None };
            };
            routing_files.push(RoutingFile {
                paths,
                changed_lines: crate::auto_approval::changed_line_count(file),
            });
        }
        Self {
            files: Some(routing_files),
        }
    }
}

impl ModelRouting {
    /// Validate a parsed `[review.model_routing]` section.
    pub fn from_toml(section: cururu_engine::config::ModelRoutingToml) -> anyhow::Result<Self> {
        const FIELD: &str = "review.model_routing";
        let Some(allowed_models) = section.allowed_models else {
            anyhow::bail!(
                "{FIELD}: missing field `allowed_models`; declare it in .cururu.toml or in the shared base it extends (a list in .cururu.toml replaces the base's)"
            );
        };
        anyhow::ensure!(
            !allowed_models.is_empty(),
            "{FIELD}.allowed_models must list at least one model"
        );
        for (index, model) in allowed_models.iter().enumerate() {
            anyhow::ensure!(
                !model.trim().is_empty() && model.trim() == model,
                "{FIELD}.allowed_models[{index}] must be a model id without surrounding spaces"
            );
            anyhow::ensure!(
                !allowed_models[..index].contains(model),
                "{FIELD}.allowed_models lists `{model}` twice"
            );
        }
        let mut rules: Vec<ModelRule> = Vec::new();
        for (index, rule) in section.rules.unwrap_or_default().into_iter().enumerate() {
            let field = format!("{FIELD}.rules[{index}]");
            anyhow::ensure!(!rule.id.trim().is_empty(), "{field}.id must not be empty");
            anyhow::ensure!(
                rules.iter().all(|known| known.id != rule.id),
                "{field}.id `{}` is used by another rule",
                rule.id
            );
            anyhow::ensure!(
                allowed_models.contains(&rule.model),
                "{field}.model `{}` is not in {FIELD}.allowed_models",
                rule.model
            );
            anyhow::ensure!(
                !rule.all_paths.is_empty(),
                "{field}.all_paths must not be empty"
            );
            let mut builder = GlobSetBuilder::new();
            for pattern in &rule.all_paths {
                builder
                    .add(Glob::new(pattern).with_context(|| {
                        format!("invalid {field}.all_paths pattern: {pattern}")
                    })?);
            }
            for (name, value) in [
                ("max_changed_files", rule.max_changed_files),
                ("max_changed_lines", rule.max_changed_lines),
            ] {
                anyhow::ensure!(value != Some(0), "{field}.{name} must be positive");
            }
            rules.push(ModelRule {
                id: rule.id,
                model: rule.model,
                all_paths: rule.all_paths,
                matcher: builder.build()?,
                max_changed_files: rule.max_changed_files,
                max_changed_lines: rule.max_changed_lines,
            });
        }
        let critical = match (section.critical_model, section.critical_paths) {
            (None, None) => None,
            (Some(model), Some(paths)) => {
                anyhow::ensure!(
                    allowed_models.contains(&model),
                    "{FIELD}.critical_model `{model}` is not in {FIELD}.allowed_models"
                );
                anyhow::ensure!(
                    !paths.is_empty(),
                    "{FIELD}.critical_paths must not be empty"
                );
                let mut builder = GlobSetBuilder::new();
                for pattern in &paths {
                    builder.add(Glob::new(pattern).with_context(|| {
                        format!("invalid {FIELD}.critical_paths pattern: {pattern}")
                    })?);
                }
                Some(CriticalRoute {
                    model,
                    paths,
                    matcher: builder.build()?,
                })
            }
            (Some(_), None) => {
                anyhow::bail!("{FIELD}.critical_model needs {FIELD}.critical_paths")
            }
            (None, Some(_)) => {
                anyhow::bail!("{FIELD}.critical_paths needs {FIELD}.critical_model")
            }
        };
        Ok(Self {
            allowed_models,
            rules,
            critical,
            allowed_models_source: None,
        })
    }

    fn ensure_allowed(&self, model: &str, what: &str) -> anyhow::Result<()> {
        let source = self
            .allowed_models_source
            .as_deref()
            .map_or_else(String::new, |source| format!(", declared in {source}"));
        anyhow::ensure!(
            self.allowed_models.iter().any(|allowed| allowed == model),
            "{what} `{model}` is not in review.model_routing.allowed_models ({}{source}); add it to the list or choose a listed model",
            self.allowed_models.join(", ")
        );
        Ok(())
    }

    /// The check a review makes before any model call, without a PR: the
    /// default model and an explicit override must be allowed. Each rule's
    /// model was checked when the section was read.
    pub fn check_models(
        &self,
        default_model: &str,
        override_model: Option<&str>,
    ) -> anyhow::Result<()> {
        self.ensure_allowed(default_model, "the default model ([provider].model)")?;
        if let Some(model) = override_model {
            self.ensure_allowed(model, "the explicit model override (LLM_MODEL / llm_model)")?;
        }
        Ok(())
    }

    /// The model for this review. Fails, before any model call, when the
    /// default model or an explicit override is not allowed.
    pub fn choose(
        &self,
        default_model: &str,
        override_model: Option<&str>,
        input: &RoutingInput,
        deciding: bool,
    ) -> anyhow::Result<ModelChoice> {
        self.check_models(default_model, override_model)?;
        if let Some(model) = override_model {
            return Ok(ModelChoice {
                model: model.to_owned(),
                source: ChoiceSource::Override,
            });
        }
        let default = |reason| ModelChoice {
            model: default_model.to_owned(),
            source: ChoiceSource::Default(reason),
        };
        if self.rules.is_empty() {
            return Ok(default(DefaultReason::NoRules));
        }
        if deciding {
            return Ok(default(DefaultReason::DecidingReview));
        }
        let Some(files) = &input.files else {
            return Ok(default(DefaultReason::ChangesUnconfirmed));
        };
        let changed_lines = files.iter().fold(0usize, |total, file| {
            total.saturating_add(file.changed_lines)
        });
        Ok(self
            .rules
            .iter()
            .find(|rule| rule.matches(files, changed_lines))
            .map_or_else(
                || default(DefaultReason::NoRuleMatched),
                |rule| ModelChoice {
                    model: rule.model.clone(),
                    source: ChoiceSource::Rule(rule.id.clone()),
                },
            ))
    }
}

/// Whether a configuration file sets `review.model_routing.allowed_models`.
#[must_use]
pub fn declares_allowed_models(raw: &str) -> bool {
    toml::from_str::<toml::Value>(raw).is_ok_and(|value| {
        value
            .get("review")
            .and_then(|review| review.get("model_routing"))
            .and_then(|routing| routing.get("allowed_models"))
            .is_some()
    })
}

/// Check the models of the merged configuration as a review would, without
/// a PR: for `print-config` and `status`.
pub fn check_configuration(config: &crate::config::AppConfig) -> anyhow::Result<()> {
    config
        .review
        .model_routing
        .as_ref()
        .map_or(Ok(()), |routing| {
            routing.check_models(&config.configured_model, config.model_override.as_deref())
        })
}

/// Lines describing `[review.model_routing]` for `print-config`.
#[must_use]
pub fn describe(routing: &ModelRouting) -> Vec<String> {
    let mut lines = vec![format!(
        "review.model_routing.allowed_models: [{}]{}",
        routing.allowed_models.join(", "),
        routing
            .allowed_models_source
            .as_deref()
            .map_or_else(String::new, |source| format!(" (from {source})"))
    )];
    if routing.rules.is_empty() {
        lines.push("review.model_routing.rules: none".into());
    }
    if let Some(critical) = &routing.critical {
        lines.push(format!(
            "review.model_routing.critical: model {}, paths [{}]",
            critical.model,
            critical.paths.join(", ")
        ));
    }
    for (index, rule) in routing.rules.iter().enumerate() {
        let mut line = format!(
            "review.model_routing.rules[{index}]: id {}, model {}, all_paths [{}]",
            rule.id,
            rule.model,
            rule.all_paths.join(", ")
        );
        if let Some(max) = rule.max_changed_files {
            use std::fmt::Write as _;
            let _ = write!(line, ", max_changed_files {max}");
        }
        if let Some(max) = rule.max_changed_lines {
            use std::fmt::Write as _;
            let _ = write!(line, ", max_changed_lines {max}");
        }
        lines.push(line);
    }
    lines
}

/// Whether the review decides an auto-approval or a quality gate.
#[must_use]
pub fn review_decides(config: &crate::config::AppConfig) -> bool {
    config.auto_approval.enabled || config.review.policy.fail_on != cururu_core::FailOn::Off
}

/// The model choice for a PR review, or None without `[review.model_routing]`
/// (the configured or overridden model is used as before).
pub fn resolve(
    config: &crate::config::AppConfig,
    input: &RoutingInput,
) -> anyhow::Result<Option<ModelChoice>> {
    let Some(routing) = &config.review.model_routing else {
        return Ok(None);
    };
    routing
        .choose(
            &config.configured_model,
            config.model_override.as_deref(),
            input,
            review_decides(config),
        )
        .map(Some)
}

/// Like [`resolve`], but for advisory commands that never approve or gate a
/// PR (`api-review`): rules apply even if the repository also configures
/// `auto_approval` or `fail_on` for hosted reviews.
pub fn resolve_advisory(
    config: &crate::config::AppConfig,
    input: &RoutingInput,
) -> anyhow::Result<Option<ModelChoice>> {
    let Some(routing) = &config.review.model_routing else {
        return Ok(None);
    };
    routing
        .choose(
            &config.configured_model,
            config.model_override.as_deref(),
            input,
            false,
        )
        .map(Some)
}

/// `config` with the chosen model, or None when it already uses it.
#[must_use]
pub fn apply(
    config: &crate::config::AppConfig,
    choice: &ModelChoice,
) -> Option<crate::config::AppConfig> {
    (config.llm.model != choice.model).then(|| {
        let mut routed = config.clone();
        routed.llm.model.clone_from(&choice.model);
        routed
    })
}

/// The critical route for a review with `choice`, or None: without one
/// configured, with an explicit override (one model for the whole review),
/// or when it names the model the review already uses.
#[must_use]
pub fn critical_route<'a>(
    config: &'a crate::config::AppConfig,
    choice: Option<&ModelChoice>,
) -> Option<&'a CriticalRoute> {
    let critical = config.review.model_routing.as_ref()?.critical.as_ref()?;
    if choice.is_some_and(|choice| choice.source == ChoiceSource::Override) {
        return None;
    }
    let model = choice.map_or(config.llm.model.as_str(), |choice| choice.model.as_str());
    (critical.model != model).then_some(critical)
}

impl ModelRule {
    fn matches(&self, files: &[RoutingFile], changed_lines: usize) -> bool {
        // An empty PR has nothing that matches a rule's paths.
        !files.is_empty()
            && self.max_changed_files.is_none_or(|max| files.len() <= max)
            && self
                .max_changed_lines
                .is_none_or(|max| changed_lines <= max)
            && files
                .iter()
                .flat_map(|file| &file.paths)
                .all(|path| self.matcher.is_match(path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cururu_engine::config::{ModelRoutingToml, ModelRuleToml};

    const TERRA: &str = "openai/gpt-6.1-terra";
    const FLASH: &str = "deepseek/deepseek-v4.1-flash-1017";

    fn routing() -> ModelRouting {
        ModelRouting::from_toml(ModelRoutingToml {
            allowed_models: Some(vec![TERRA.into(), FLASH.into()]),
            rules: Some(vec![ModelRuleToml {
                id: "docs-pequenas".into(),
                model: FLASH.into(),
                all_paths: vec!["docs/**/*.md".into(), "README.md".into()],
                max_changed_files: Some(5),
                max_changed_lines: Some(150),
            }]),
            critical_model: None,
            critical_paths: None,
        })
        .unwrap()
    }

    fn input(files: &[(&[&str], usize)]) -> RoutingInput {
        RoutingInput {
            files: Some(
                files
                    .iter()
                    .map(|(paths, lines)| RoutingFile {
                        paths: paths.iter().map(|path| (*path).to_owned()).collect(),
                        changed_lines: *lines,
                    })
                    .collect(),
            ),
        }
    }

    fn choose(input: &RoutingInput) -> ModelChoice {
        routing().choose(TERRA, None, input, false).unwrap()
    }

    #[test]
    fn small_docs_use_the_rule_model() {
        let choice = choose(&input(&[
            (&["docs/guide/setup.md"], 40),
            (&["README.md"], 10),
        ]));
        assert_eq!(choice.model, FLASH);
        assert_eq!(choice.source, ChoiceSource::Rule("docs-pequenas".into()));
        assert_eq!(choice.reason(), "rule `docs-pequenas`");
    }

    #[test]
    fn docs_with_code_use_the_default_model() {
        let choice = choose(&input(&[(&["docs/guide.md"], 4), (&["src/main.rs"], 2)]));
        assert_eq!(choice.model, TERRA);
        assert_eq!(
            choice.source,
            ChoiceSource::Default(DefaultReason::NoRuleMatched)
        );
    }

    #[test]
    fn a_rename_counts_both_sides() {
        let renamed = choose(&input(&[(&["docs/new.md", "src/old.rs"], 0)]));
        assert_eq!(renamed.model, TERRA);
        let moved = choose(&input(&[(&["docs/new.md", "docs/old.md"], 0)]));
        assert_eq!(moved.model, FLASH);
    }

    #[test]
    fn limits_are_inclusive_and_exceeding_them_uses_the_default() {
        assert_eq!(choose(&input(&[(&["README.md"], 150)])).model, FLASH);
        assert_eq!(choose(&input(&[(&["README.md"], 151)])).model, TERRA);
        let six: Vec<(&[&str], usize)> = vec![(&["docs/a.md"], 1); 6];
        assert_eq!(choose(&input(&six)).model, TERRA);
    }

    #[test]
    fn unconfirmed_changes_empty_prs_and_deciding_reviews_use_the_default() {
        let unconfirmed = choose(&RoutingInput { files: None });
        assert_eq!(
            unconfirmed.source,
            ChoiceSource::Default(DefaultReason::ChangesUnconfirmed)
        );
        assert_eq!(choose(&input(&[])).model, TERRA);
        let deciding = routing()
            .choose(TERRA, None, &input(&[(&["README.md"], 1)]), true)
            .unwrap();
        assert_eq!(
            deciding.source,
            ChoiceSource::Default(DefaultReason::DecidingReview)
        );
    }

    #[test]
    fn an_allowed_override_wins_even_when_deciding() {
        let choice = routing()
            .choose(TERRA, Some(FLASH), &input(&[(&["src/main.rs"], 900)]), true)
            .unwrap();
        assert_eq!(choice.model, FLASH);
        assert_eq!(choice.source, ChoiceSource::Override);
    }

    #[test]
    fn models_outside_the_list_fail() {
        let docs = input(&[(&["README.md"], 1)]);
        let error = routing()
            .choose(TERRA, Some("x/expensive"), &docs, false)
            .unwrap_err()
            .to_string();
        assert!(error.contains("x/expensive"), "{error}");
        assert!(error.contains("allowed_models"), "{error}");
        assert!(routing().choose("x/other", None, &docs, false).is_err());
        let error = ModelRouting::from_toml(ModelRoutingToml {
            allowed_models: Some(vec![TERRA.into()]),
            rules: Some(vec![ModelRuleToml {
                id: "r".into(),
                model: FLASH.into(),
                all_paths: vec!["**".into()],
                max_changed_files: None,
                max_changed_lines: None,
            }]),
            critical_model: None,
            critical_paths: None,
        })
        .unwrap_err()
        .to_string();
        assert!(error.contains("rules[0].model"), "{error}");
    }

    #[test]
    fn invalid_sections_are_rejected() {
        let rule = |id: &str, paths: Vec<String>, files: Option<usize>| ModelRuleToml {
            id: id.into(),
            model: TERRA.into(),
            all_paths: paths,
            max_changed_files: files,
            max_changed_lines: None,
        };
        let section = |rules| ModelRoutingToml {
            allowed_models: Some(vec![TERRA.into()]),
            rules: Some(rules),
            critical_model: None,
            critical_paths: None,
        };
        assert!(
            ModelRouting::from_toml(ModelRoutingToml {
                allowed_models: Some(vec![]),
                rules: None,
                critical_model: None,
                critical_paths: None,
            })
            .is_err()
        );
        assert!(ModelRouting::from_toml(section(vec![rule("", vec!["**".into()], None)])).is_err());
        assert!(ModelRouting::from_toml(section(vec![rule("a", vec![], None)])).is_err());
        assert!(ModelRouting::from_toml(section(vec![rule("a", vec!["[".into()], None)])).is_err());
        assert!(
            ModelRouting::from_toml(section(vec![rule("a", vec!["**".into()], Some(0))])).is_err()
        );
        assert!(
            ModelRouting::from_toml(section(vec![
                rule("a", vec!["**".into()], None),
                rule("a", vec!["**".into()], None)
            ]))
            .is_err()
        );
    }

    #[test]
    fn routing_input_reads_renames_and_counts_lines_before_any_filter() {
        let patch = "diff --git a/docs/old.md b/docs/new.md\nsimilarity index 90%\nrename from docs/old.md\nrename to docs/new.md\n--- a/docs/old.md\n+++ b/docs/new.md\n@@ -1,2 +1,2 @@\n-old\n+new\n same\n";
        let file = crate::diff::ChangedFile {
            path: "docs/new.md".into(),
            patch: patch.into(),
            right_lines: vec![1],
        };
        let input = RoutingInput::from_files(&[file]);
        let files = input.files.unwrap();
        assert_eq!(files[0].paths, ["docs/new.md", "docs/old.md"]);
        assert_eq!(files[0].changed_lines, 2);
        let quoted = crate::diff::ChangedFile {
            path: "docs/a b.md".into(),
            patch: "diff --git \"a/docs/a b.md\" \"b/docs/a b.md\"\n--- \"a/docs/a b.md\"\n+++ \"b/docs/a b.md\"\n@@ -1 +1 @@\n-x\n+y\n".into(),
            right_lines: vec![1],
        };
        assert_eq!(RoutingInput::from_files(&[quoted]).files, None);
    }

    #[test]
    fn critical_settings_are_validated() {
        let section = |model: Option<&str>, paths: Option<Vec<&str>>| ModelRoutingToml {
            allowed_models: Some(vec![TERRA.into(), FLASH.into()]),
            rules: None,
            critical_model: model.map(Into::into),
            critical_paths: paths.map(|paths| paths.into_iter().map(Into::into).collect()),
        };
        let routing =
            ModelRouting::from_toml(section(Some(TERRA), Some(vec!["src/auth/**"]))).unwrap();
        let critical = routing.critical.as_ref().unwrap();
        assert!(critical.matches("src/auth/login.rs"));
        assert!(!critical.matches("src/ui/view.rs"));
        assert!(
            describe(&routing)
                .iter()
                .any(|line| line.contains("critical: model openai/gpt-6.1-terra"))
        );
        for (model, paths, expected) in [
            (
                Some("x/unlisted"),
                Some(vec!["src/**"]),
                "not in review.model_routing.allowed_models",
            ),
            (
                Some(TERRA),
                None,
                "needs review.model_routing.critical_paths",
            ),
            (
                None,
                Some(vec!["src/**"]),
                "needs review.model_routing.critical_model",
            ),
            (Some(TERRA), Some(vec![]), "must not be empty"),
            (
                Some(TERRA),
                Some(vec!["["]),
                "invalid review.model_routing.critical_paths",
            ),
        ] {
            let error = format!(
                "{:#}",
                ModelRouting::from_toml(section(model, paths)).unwrap_err()
            );
            assert!(error.contains(expected), "{error}");
        }
    }
}

/// The routing contract end to end through `run_review`, with a fake
/// provider that records the model each request asked for.
#[cfg(test)]
pub mod review_tests {
    use crate::{config::AppConfig, incremental::ReviewedFiles, scm::ScmProvider};
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };

    const TERRA: &str = "openai/gpt-6.1-terra";
    const FLASH: &str = "deepseek/deepseek-v4.1-flash-1017";
    const CONFIG: &str = r#"
version = 1

[provider]
name = "openrouter"
model = "openai/gpt-6.1-terra"

[review]
ignore = ["**/Cargo.lock"]

[review.model_routing]
allowed_models = [
  "openai/gpt-6.1-terra",
  "deepseek/deepseek-v4.1-flash-1017",
]

[[review.model_routing.rules]]
id = "docs-pequenas"
model = "deepseek/deepseek-v4.1-flash-1017"
all_paths = ["docs/**/*.md", "README.md"]
max_changed_files = 5
max_changed_lines = 150
"#;

    fn file_diff(path: &str, lines: usize) -> String {
        let removed = "-old\n".repeat(lines / 2);
        let added = "+new\n".repeat(lines - lines / 2);
        format!(
            "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1,{} +1,{} @@\n{removed}{added}",
            lines / 2,
            lines - lines / 2
        )
    }

    pub struct RoutingScm {
        diff: String,
        summary_head: Option<&'static str>,
        recorded: Option<ReviewedFiles>,
    }

    impl RoutingScm {
        pub fn new(files: &[(&str, usize)]) -> Self {
            Self {
                diff: files
                    .iter()
                    .map(|(path, lines)| file_diff(path, *lines))
                    .collect(),
                summary_head: None,
                recorded: None,
            }
        }
    }

    #[async_trait::async_trait]
    impl ScmProvider for RoutingScm {
        async fn fetch_head_sha(&self) -> anyhow::Result<String> {
            Ok("head".into())
        }
        async fn fetch_diff_with_limit(&self, _: usize) -> anyhow::Result<(String, bool)> {
            Ok((self.diff.clone(), false))
        }
        async fn has_summary_for_revision(&self, revision: &str) -> anyhow::Result<bool> {
            Ok(self.summary_head == Some(revision))
        }
        async fn latest_reviewed_files(&self) -> anyhow::Result<Option<ReviewedFiles>> {
            Ok(self.recorded.clone())
        }
    }

    async fn fake_provider() -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(|request: &wiremock::Request| {
                // Report the files the chunk holds, so coverage is confirmed.
                let files = String::from_utf8_lossy(&request.body).matches("diff --git ").count();
                let review = serde_json::json!({"model":"fixture","files_reviewed":files,"summary":"ok","findings":[]}).to_string();
                let model = request.body_json::<serde_json::Value>().unwrap()["model"].clone();
                let cost = if model == TERRA { 0.04 } else { 0.001 };
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"choices":[{"message":{"content":review},"finish_reason":"stop"}],"usage":{"prompt_tokens":100,"completion_tokens":10,"total_tokens":110,"cost":cost}}))
            })
            .mount(&server)
            .await;
        server
    }

    fn config(server: &MockServer, raw: &str) -> AppConfig {
        let mut config = AppConfig::from_local_env().unwrap();
        config.model_override = None;
        config.merge_toml_str(raw).unwrap();
        config.llm.base_url = server.uri();
        config.llm.api_key = "fixture".into();
        config
    }

    async fn requested_models(server: &MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|request| {
                request.body_json::<serde_json::Value>().unwrap()["model"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect()
    }

    #[tokio::test]
    async fn the_first_matching_rule_picks_the_model_for_an_advisory_review() {
        let server = fake_provider().await;
        let config = config(&server, CONFIG);
        let small_docs = RoutingScm::new(&[("docs/guide/setup.md", 40), ("README.md", 10)]);
        let output = crate::review::run_review(&config, &small_docs)
            .await
            .unwrap();
        assert_eq!(requested_models(&server).await, [FLASH]);
        assert_eq!(output.model, FLASH);
        let choice = output.model_choice.as_ref().unwrap();
        assert_eq!(choice.reason(), "rule `docs-pequenas`");
        let summary = crate::output::render_summary_comment(&output);
        assert!(
            summary.contains(&format!("**Model:** `{FLASH}`")),
            "{summary}"
        );
        assert!(
            summary.contains("**Model choice:** rule `docs-pequenas`"),
            "{summary}"
        );
        // The model is recorded with the reviewed files.
        assert_eq!(output.reviewed_files.unwrap().model.as_deref(), Some(FLASH));
    }

    const CRITICAL_CONFIG: &str = r#"
version = 1

[provider]
name = "openrouter"
model = "deepseek/deepseek-v4.1-flash-1017"

[review]
chunk_bytes = 1500

[review.model_routing]
allowed_models = [
  "openai/gpt-6.1-terra",
  "deepseek/deepseek-v4.1-flash-1017",
]
critical_model = "openai/gpt-6.1-terra"
critical_paths = ["src/auth/**"]
"#;

    /// (model, files in the request) for every provider call.
    async fn requested_chunks(server: &MockServer) -> Vec<(String, Vec<String>)> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|request| {
                let body = request.body_json::<serde_json::Value>().unwrap();
                let text = body.to_string();
                let files = ["src/ui/view.rs", "src/auth/login.rs", "docs/guide.md"]
                    .into_iter()
                    .filter(|path| text.contains(&format!("+++ b/{path}")))
                    .map(str::to_owned)
                    .collect();
                (body["model"].as_str().unwrap().to_owned(), files)
            })
            .collect()
    }

    #[tokio::test]
    async fn chunks_on_critical_paths_go_to_the_critical_model_in_the_same_review() {
        let server = fake_provider().await;
        let mut config = config(&server, CRITICAL_CONFIG);
        // A deciding review still mixes models: the route only changes who
        // reads the critical chunks.
        config.review.policy.fail_on = cururu_core::FailOn::High;
        config.summary.show_usage = true;
        config.summary.show_cost = true;
        let scm = RoutingScm::new(&[
            ("src/ui/view.rs", 120),
            ("src/auth/login.rs", 120),
            ("docs/guide.md", 120),
        ]);
        let output = crate::review::run_review(&config, &scm).await.unwrap();
        let calls = requested_chunks(&server).await;
        assert!(calls.len() >= 2, "{calls:?}");
        // The critical file is chunked first and only it reaches Terra.
        assert_eq!(
            calls[0],
            (TERRA.to_owned(), vec!["src/auth/login.rs".to_owned()])
        );
        for (model, files) in &calls[1..] {
            assert_eq!(model, FLASH, "{calls:?}");
            assert!(
                !files.contains(&"src/auth/login.rs".to_owned()),
                "{calls:?}"
            );
        }
        assert_eq!(output.model, FLASH);
        let critical = output.critical_review.clone().unwrap();
        assert_eq!((critical.model.as_str(), critical.chunks), (TERRA, 1));
        assert_eq!(critical.total_chunks, calls.len());
        let summary = crate::output::render_summary_comment(&output);
        // Without rules, the summary does not explain when rules apply.
        assert!(
            summary.contains("**Model choice:** default model  \n"),
            "{summary}"
        );
        let others = u32::try_from(calls.len() - 1).unwrap();
        assert!(
            summary.contains(&format!(
                "**By model (this review):** `{TERRA}` `$0.040000`, 110 tokens; `{FLASH}` `${:.6}`, {} tokens",
                0.001 * f64::from(others),
                110 * others
            )),
            "{summary}"
        );
        assert!(
            summary.contains(&format!(
                "**Critical paths model:** `{TERRA}` (1 of {} chunk(s))",
                calls.len()
            )),
            "{summary}"
        );
    }

    #[tokio::test]
    async fn an_override_or_a_pr_without_critical_files_uses_one_model() {
        let server = fake_provider().await;
        let mut config = config(&server, CRITICAL_CONFIG);
        let ordinary = RoutingScm::new(&[("src/ui/view.rs", 20)]);
        let output = crate::review::run_review(&config, &ordinary).await.unwrap();
        assert!(output.critical_review.is_none());

        config.model_override = Some(FLASH.into());
        config.llm.model = FLASH.into();
        let critical = RoutingScm::new(&[("src/auth/login.rs", 20)]);
        let output = crate::review::run_review(&config, &critical).await.unwrap();
        assert!(output.critical_review.is_none());
        assert_eq!(requested_models(&server).await, [FLASH, FLASH]);
    }

    #[tokio::test]
    async fn docs_with_code_ignored_files_and_large_prs_use_the_default() {
        let server = fake_provider().await;
        let config = config(&server, CONFIG);
        for scm in [
            RoutingScm::new(&[("docs/guide.md", 4), ("src/main.rs", 2)]),
            // `Cargo.lock` is ignored by the review, but the decision reads
            // the whole PR diff before `review.ignore`.
            RoutingScm::new(&[("README.md", 4), ("Cargo.lock", 2)]),
            RoutingScm::new(&[("README.md", 152)]),
        ] {
            let output = crate::review::run_review(&config, &scm).await.unwrap();
            assert_eq!(
                output.model_choice.unwrap().reason(),
                "default model (no rule matched)"
            );
        }
        assert_eq!(requested_models(&server).await, [TERRA, TERRA, TERRA]);
    }

    #[tokio::test]
    async fn deciding_reviews_keep_the_default_and_an_allowed_override_wins() {
        let server = fake_provider().await;
        let mut config = config(&server, CONFIG);
        config.review.policy.fail_on = cururu_core::FailOn::High;
        let docs = RoutingScm::new(&[("README.md", 4)]);
        let output = crate::review::run_review(&config, &docs).await.unwrap();
        assert!(output.model_choice.unwrap().reason().contains("advisory"));

        config.review.policy.fail_on = cururu_core::FailOn::Off;
        let code = RoutingScm::new(&[("src/main.rs", 4)]);
        config.model_override = Some(FLASH.into());
        config.llm.model = FLASH.into();
        let output = crate::review::run_review(&config, &code).await.unwrap();
        assert_eq!(
            output.model_choice.unwrap().source,
            super::ChoiceSource::Override
        );
        assert_eq!(requested_models(&server).await, [TERRA, FLASH]);
    }

    #[tokio::test]
    async fn api_review_rejects_a_disallowed_model_before_any_call() {
        let server = fake_provider().await;
        let mut config = config(&server, CONFIG);
        config.llm.model = "x/expensive".into();
        config.model_override = Some("x/expensive".into());
        let prepared = crate::review_input::prepare(
            &config,
            &file_diff("src/lib.rs", 4),
            "head".into(),
            "local",
        )
        .unwrap();
        let error = crate::review_with_api(&config, &prepared)
            .await
            .err()
            .expect("a disallowed model must fail")
            .to_string();
        assert!(error.contains("allowed_models"), "{error}");
        assert!(error.contains("x/expensive"), "{error}");
        assert_eq!(requested_models(&server).await, Vec::<String>::new());
    }

    #[tokio::test]
    async fn api_review_applies_an_allowed_routing_rule() {
        let server = fake_provider().await;
        let mut config = config(&server, CONFIG);
        // api-review is advisory even when hosted reviews configure guards.
        config.auto_approval.enabled = true;
        let prepared = crate::review_input::prepare(
            &config,
            &file_diff("docs/guide/setup.md", 40),
            "head".into(),
            "local",
        )
        .unwrap();
        let run = crate::review_with_api(&config, &prepared).await.unwrap();
        assert_eq!(requested_models(&server).await, [FLASH]);
        assert_eq!(run.reviews[0].review.model, FLASH);
    }

    #[tokio::test]
    async fn codebase_review_checks_allowed_models_without_rewriting_the_model() {
        let server = fake_provider().await;
        let config = config(&server, CONFIG);
        let prepared = crate::review_input::prepare(
            &config,
            &file_diff("docs/guide/setup.md", 40),
            "head".into(),
            "codebase",
        )
        .unwrap();
        crate::review_with_api(&config, &prepared).await.unwrap();
        assert_eq!(requested_models(&server).await, [TERRA]);
        let mut disallowed = config;
        disallowed.llm.model = "x/expensive".into();
        disallowed.model_override = Some("x/expensive".into());
        let error = crate::review_with_api(&disallowed, &prepared)
            .await
            .err()
            .expect("disallowed override must fail")
            .to_string();
        assert!(error.contains("allowed_models"), "{error}");
    }

    #[tokio::test]
    async fn a_model_outside_the_list_fails_before_any_model_call() {
        let server = fake_provider().await;
        let mut config = config(&server, CONFIG);
        config.model_override = Some("x/expensive".into());
        config.llm.model = "x/expensive".into();
        let docs = RoutingScm::new(&[("README.md", 4)]);
        let Err(error) = crate::review::run_review(&config, &docs).await else {
            panic!("a model outside allowed_models was used");
        };
        assert!(error.to_string().contains("allowed_models"), "{error}");

        let mut config = config_with_default(&server, "x/unlisted");
        config.model_override = None;
        assert!(crate::review::run_review(&config, &docs).await.is_err());
        assert_eq!(requested_models(&server).await, Vec::<String>::new());
    }

    fn config_with_default(server: &MockServer, model: &str) -> AppConfig {
        config(
            server,
            &CONFIG.replace(
                "model = \"openai/gpt-6.1-terra\"\n\n[review]",
                &format!("model = \"{model}\"\n\n[review]"),
            ),
        )
    }

    #[tokio::test]
    async fn a_model_change_forces_a_complete_review_on_the_same_head() {
        let server = fake_provider().await;
        let mut config = config(&server, CONFIG);
        config.review.policy.incremental = cururu_engine::review_policy::Incremental::ChangedFiles;
        let mut scm = RoutingScm::new(&[("README.md", 4), ("docs/a.md", 4)]);
        let prepared = crate::review_input::prepare_pr(&config, &scm)
            .await
            .unwrap();
        let current = crate::review_input::patch_hashes(&prepared.files);
        // The same head and patches were reviewed before, with Terra.
        let mut recorded = crate::incremental::next_state("head", &current, &[]);
        recorded.model = Some(TERRA.into());
        scm.recorded = Some(recorded.clone());
        scm.summary_head = Some("head");

        assert!(
            !crate::review::head_already_reviewed(&config, &scm, "head")
                .await
                .unwrap(),
            "a review with another model must not be reused"
        );
        let output = crate::review::run_review(&config, &scm).await.unwrap();
        assert!(output.incremental.is_none(), "the whole diff is reviewed");
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        let body = String::from_utf8_lossy(&requests[0].body);
        assert!(body.contains("diff --git a/README.md") && body.contains("diff --git a/docs/a.md"));
        assert_eq!(requested_models(&server).await, [FLASH]);

        // Recorded with the same model, the head is not reviewed again, and a
        // new head with the same patches sends nothing.
        recorded.model = Some(FLASH.into());
        scm.recorded = Some(recorded.clone());
        assert!(
            crate::review::head_already_reviewed(&config, &scm, "head")
                .await
                .unwrap()
        );
        recorded.head = "older".into();
        scm.recorded = Some(recorded);
        let output = crate::review::run_review(&config, &scm).await.unwrap();
        assert_eq!(output.incremental.unwrap().changed, Vec::<String>::new());
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn without_the_section_nothing_changes() {
        let server = fake_provider().await;
        let raw =
            "version = 1\n\n[provider]\nname = \"openrouter\"\nmodel = \"openai/gpt-6.1-terra\"\n";
        let config = config(&server, raw);
        assert!(config.review.model_routing.is_none());
        let mut docs = RoutingScm::new(&[("README.md", 4)]);
        let output = crate::review::run_review(&config, &docs).await.unwrap();
        assert_eq!(requested_models(&server).await, [TERRA]);
        assert!(output.model_choice.is_none());
        assert!(output.reviewed_files.is_none());
        let summary = crate::output::render_summary_comment(&output);
        assert!(!summary.contains("Model choice"));
        // The same-head check keeps its behavior: any summary on the head.
        docs.summary_head = Some("head");
        assert!(
            crate::review::head_already_reviewed(&config, &docs, "head")
                .await
                .unwrap()
        );
    }

    #[test]
    fn configuration_parses_the_proposed_contract_and_tracks_the_default() {
        let mut config = AppConfig::from_local_env().unwrap();
        config.model_override = None;
        config.merge_toml_str(CONFIG).unwrap();
        assert_eq!(config.configured_model, TERRA);
        let routing = config.review.model_routing.unwrap();
        assert_eq!(routing.allowed_models, [TERRA, FLASH]);
        assert_eq!(routing.rules[0].id, "docs-pequenas");
        assert_eq!(routing.rules[0].max_changed_lines, Some(150));
        let unknown = CONFIG.replace("max_changed_lines = 150", "max_lines = 150");
        assert!(
            AppConfig::from_local_env()
                .unwrap()
                .merge_toml_str(&unknown)
                .is_err()
        );
    }
}
