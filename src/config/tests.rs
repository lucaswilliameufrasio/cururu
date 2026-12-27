use super::*;
use globset::GlobSetBuilder;

use super::env::{build_globs, env_optional, env_parse, env_required};

fn base_config() -> AppConfig {
    AppConfig {
        trusted_config_snapshot: None,
        shared_config_snapshot: None,
        source_control: ScmConfig {
            provider: "github".into(),
            token: "test-token".into(),
            repository: "owner/repo".into(),
            change_request_number: 42,
            api_url: "https://api.github.com".into(),
            web_url: "https://github.com".into(),
        },
        llm: LlmConfig {
            provider: LlmProvider::OpenRouter,
            base_url: "https://openrouter.ai/api/v1".into(),
            api_key: "sk-test".into(),
            model: "openai/gpt-6-luna".into(),
            temperature: 0.1,
            max_output_tokens: 4000,
            reasoning_effort: None,
        },
        review: ReviewConfig {
            max_diff_bytes: 180_000,
            chunk_bytes: 45_000,
            ignore: GlobSetBuilder::new().build().unwrap(),
            language: "pt-BR".into(),
            tone: "neutral".into(),
            technical_level: "intermediate".into(),
            suggestion_detail: "detailed".into(),
            comment_mode: CommentMode::Inline,
            recommendations: false,
            prior_feedback_resolved: crate::config::PriorFeedbackResolved::default(),
            prior_feedback_max_resolved: crate::prior_feedback::DEFAULT_MAX_RESOLVED,
            prior_feedback_summary_bytes: crate::prior_feedback::DEFAULT_SUMMARY_BYTES,
            max_reviews_per_pr: 0,
            model_routing: None,
            strategy: crate::review_strategy::ReviewStrategy::default(),
            policy: ReviewPolicy::default(),
        },
        context: ContextConfig::default(),
        summary: SummaryConfig::default(),
        analysis: AnalysisConfig::default(),
        auto_approval: crate::config::AutoApprovalConfig::default(),
        publication: crate::config::PublicationConfig::default(),
        codebase: crate::config::CodebaseConfig::default(),
        evaluator: EvaluatorConfig {
            mode: None,
            api_key: String::new(),
            model: "jev-latest".into(),
            repository_allowed: false,
        },
        full_review_requested: false,
        configured_model: "fixture-model".into(),
        model_override: None,
    }
}

#[test]
fn loads_review_tone_and_suggestion_detail() {
    let mut cfg = base_config();
    cfg.merge_toml_str(
        "version = 1\n[review]\ntone = \"didactic\"\ntechnical_level = \"beginner\"\nsuggestion_detail = \"standard\"\n",
    )
    .unwrap();
    assert_eq!(cfg.review.tone, "didactic");
    assert_eq!(cfg.review.technical_level, "beginner");
    assert_eq!(cfg.review.suggestion_detail, "standard");
}

#[test]
fn resolved_prior_feedback_defaults_to_threads_with_human_replies() {
    use crate::config::PriorFeedbackResolved;
    let mut cfg = base_config();
    assert_eq!(
        cfg.review.prior_feedback_resolved,
        PriorFeedbackResolved::WithHumanReply
    );
    cfg.merge_toml_str("version = 1\n[review]\nprior_feedback_resolved = \"none\"\n")
        .unwrap();
    assert_eq!(
        cfg.review.prior_feedback_resolved,
        PriorFeedbackResolved::None
    );
    cfg.merge_toml_str(
        "version = 1\n[review]\nprior_feedback_resolved = \"with_reviewer_reply\"\n",
    )
    .unwrap();
    assert_eq!(
        cfg.review.prior_feedback_resolved,
        PriorFeedbackResolved::WithReviewerReply
    );
    let error = cfg
        .merge_toml_str("version = 1\n[review]\nprior_feedback_resolved = \"all\"\n")
        .unwrap_err();
    assert!(error.to_string().contains("review.prior_feedback_resolved"));
}

#[test]
fn incremental_accepts_a_boolean_or_changed_files() {
    use cururu_engine::review_policy::Incremental;
    let mut cfg = base_config();
    assert_eq!(cfg.review.policy.incremental, Incremental::Off);
    cfg.merge_toml_str("version = 1\n[policy]\nincremental = \"changed_files\"\n")
        .unwrap();
    assert_eq!(cfg.review.policy.incremental, Incremental::ChangedFiles);
    // `true` keeps its meaning: skip a head already reviewed, nothing more.
    cfg.merge_toml_str("version = 1\n[policy]\nincremental = true\n")
        .unwrap();
    assert_eq!(cfg.review.policy.incremental, Incremental::SameHead);
    let error = cfg
        .merge_toml_str("version = 1\n[policy]\nincremental = \"commits\"\n")
        .unwrap_err();
    assert!(error.to_string().contains("policy.incremental"), "{error}");
}

#[test]
fn prior_feedback_limits_are_configurable_and_bounded() {
    let mut cfg = base_config();
    assert_eq!(cfg.review.prior_feedback_max_resolved, 20);
    assert_eq!(cfg.review.prior_feedback_summary_bytes, 16_000);
    cfg.merge_toml_str(
        "version = 1\n[review]\nprior_feedback_max_resolved = 5\nprior_feedback_summary_bytes = 0\n",
    )
    .unwrap();
    assert_eq!(cfg.review.prior_feedback_max_resolved, 5);
    assert_eq!(cfg.review.prior_feedback_summary_bytes, 0);
    assert_eq!(cfg.review.max_reviews_per_pr, 0, "no limit by default");
    cfg.merge_toml_str("version = 1\n[review]\nmax_reviews_per_pr = 8\n")
        .unwrap();
    assert_eq!(cfg.review.max_reviews_per_pr, 8);
    for raw in [
        "version = 1\n[review]\nprior_feedback_max_resolved = 21\n",
        "version = 1\n[review]\nprior_feedback_summary_bytes = 64001\n",
    ] {
        let error = cfg.merge_toml_str(raw).unwrap_err();
        assert!(
            error.to_string().contains("review.prior_feedback_"),
            "{error}"
        );
    }
}

#[test]
fn recommendations_are_opt_in_and_can_be_enabled_in_toml() {
    let mut cfg = base_config();
    assert!(!cfg.review.recommendations);
    cfg.merge_toml_str("version = 1\n[review]\nrecommendations = true\n")
        .unwrap();
    assert!(cfg.review.recommendations);
}

#[test]
fn evaluator_settings_are_rejected_from_repository_toml() {
    let mut cfg = base_config();
    let error = cfg
        .merge_toml_str(
            "version = 1\n[evaluator]\nmode = \"filter\"\napi_key = \"must-not-be-used\"\n",
        )
        .unwrap_err();
    assert!(error.to_string().contains("local-only"));
    assert!(cfg.evaluator.mode.is_none());
    assert_eq!(cfg.evaluator.api_key, "");
    assert_eq!(cfg.evaluator.model, "jev-latest");
}

#[test]
fn evaluator_debug_output_redacts_the_api_key() {
    let mut cfg = base_config();
    cfg.evaluator.api_key = "secret-evaluator-key".into();
    let debug = format!("{:?}", cfg.evaluator);
    assert!(debug.contains("[redacted]"));
    assert!(!debug.contains("secret-evaluator-key"));
}

#[test]
fn evaluator_repository_permission_requires_an_exact_local_allowlist_match() {
    // Serialize with tests that change the environment host.
    let _env = super::test_env::read();
    let github_repository = crate::repository::RepositoryIdentity::parse("owner/repo").unwrap();
    let other_repository = crate::repository::RepositoryIdentity::parse("owner/other").unwrap();
    let enterprise_repository =
        crate::repository::RepositoryIdentity::parse("git@github.example.com:owner/repo").unwrap();

    assert!(!evaluator_repository_is_allowed(Some(&github_repository), None).unwrap());
    assert!(
        evaluator_repository_is_allowed(
            Some(&github_repository),
            Some("https://github.com/owner/repo, owner/another")
        )
        .unwrap()
    );
    assert!(
        !evaluator_repository_is_allowed(Some(&github_repository), Some("owner/other")).unwrap()
    );
    assert!(
        !evaluator_repository_is_allowed(Some(&enterprise_repository), Some("owner/repo")).unwrap()
    );
    assert!(!evaluator_repository_is_allowed(None, Some("owner/repo")).unwrap());
    assert!(evaluator_repository_is_allowed(Some(&other_repository), Some("owner/other")).unwrap());
}

#[test]
fn evaluator_repository_permission_uses_the_effective_scm_host_for_bare_identities() {
    let _guard = super::test_env::write();
    let bare = crate::repository::RepositoryIdentity::parse("owner/repo").unwrap();
    temp_env::with_var(
        "CURURU_SCM_SERVER_URL",
        Some("https://github.example"),
        || {
            temp_env::with_var("GITHUB_SERVER_URL", None::<&str>, || {
                // A bare entry means the server this deployment talks to.
                assert!(evaluator_repository_is_allowed(Some(&bare), Some("owner/repo")).unwrap());
                assert!(
                    evaluator_repository_is_allowed(
                        Some(&bare),
                        Some("https://github.example/owner/repo")
                    )
                    .unwrap()
                );
                // An explicit github.com entry must not authorize Enterprise code.
                assert!(
                    !evaluator_repository_is_allowed(
                        Some(&bare),
                        Some("https://github.com/owner/repo")
                    )
                    .unwrap()
                );
            });
        },
    );
}

#[test]
fn evaluator_repository_permission_rejects_malformed_allowlist_entries() {
    let identity = crate::repository::RepositoryIdentity::parse("owner/repo").unwrap();

    let error = evaluator_repository_is_allowed(Some(&identity), Some("owner/repo,")).unwrap_err();

    assert!(error.to_string().contains("empty entry"));
}

#[test]
fn rejects_invalid_review_suggestion_detail() {
    let mut cfg = base_config();
    let err = cfg
        .merge_toml_str("version = 1\n[review]\nsuggestion_detail = \"vague\"\n")
        .unwrap_err();
    assert!(err.to_string().contains("review.suggestion_detail"));
}

#[test]
fn summary_logo_is_opt_in_and_requires_https() {
    let mut cfg = base_config();
    assert!(cfg.summary.logo_url.is_none());
    cfg.merge_toml_str("version = 1\n[summary]\nlogo_url = \"https://example.test/cururu.svg\"\n")
        .unwrap();
    assert_eq!(
        cfg.summary.logo_url.as_deref(),
        Some("https://example.test/cururu.svg")
    );
    cfg.merge_toml_str("version = 1\n[summary]\nlogo_url = \"\"\n")
        .unwrap();
    assert!(cfg.summary.logo_url.is_none());

    let err = cfg
        .merge_toml_str("version = 1\n[summary]\nlogo_url = \"http://example.test/frog.svg\"\n")
        .unwrap_err();
    assert!(err.to_string().contains("HTTPS URL"));
}

#[test]
fn parses_pinned_shared_base_source() {
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let config = AppConfig::shared_base_from_toml(&format!(
        "version = 1\n[config]\nbase = \"acme/standards\"\nbase_ref = \"{sha}\"\nbase_path = \"configs/cururu/base.toml\"\n"
    ))
    .unwrap()
    .unwrap();
    assert_eq!(config.repository, "acme/standards");
    assert_eq!(config.reference, sha);
    assert!(config.is_pinned());
    assert_eq!(config.path, "configs/cururu/base.toml");
}

#[test]
fn parses_branch_and_tag_shared_base_sources() {
    for reference in [
        "main",
        "release/v1",
        "refs/heads/main",
        "v1.2.0",
        "feature#123",
        "user@team/fix+retry",
        "%2e%2e",
        "x/-dash-inside",
        "configuração/estável",
        "MAIN.LOCK",
    ] {
        let config = AppConfig::shared_base_from_toml(&format!(
            "version = 1\n[config]\nbase = \"acme/standards\"\nbase_ref = \"{reference}\"\nbase_path = \"base.toml\"\n"
        ))
        .unwrap()
        .unwrap();
        assert_eq!(config.reference, reference);
        assert!(!config.is_pinned());
    }
}

#[test]
fn rejects_shared_base_refs_unsafe_in_an_api_path() {
    for reference in [
        "",
        "-main",
        "/main",
        "main/",
        "a..b",
        "a//b",
        "main.lock",
        "release.lock/main",
        "main?x=1",
        "a b",
        "a\tb",
        "@",
        "main@{1}",
        "a~1",
        "a^b",
        "a:b",
        "a*",
        "a[b",
        "a\\\\b",
        "../x",
        ".hidden",
        "a/.b",
        "main.",
    ] {
        let err = AppConfig::shared_base_from_toml(&format!(
            "version = 1\n[config]\nbase = \"acme/standards\"\nbase_ref = \"{reference}\"\nbase_path = \"base.toml\"\n"
        ))
        .unwrap_err();
        assert!(
            err.to_string().contains("branch, or a tag"),
            "{reference:?}: {err}"
        );
    }
}

#[test]
fn rejects_incomplete_shared_base_source() {
    let err = AppConfig::shared_base_from_toml(
        "version = 1\n[config]\nbase = \"acme/standards\"\nbase_path = \"base.toml\"\n",
    )
    .unwrap_err();
    assert!(err.to_string().contains("base_ref"));
}

#[test]
fn rejects_shared_config_path_traversal() {
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let err = AppConfig::shared_base_from_toml(&format!(
        "version = 1\n[config]\nbase = \"acme/standards\"\nbase_ref = \"{sha}\"\nbase_path = \"../private.toml\"\n"
    ))
    .unwrap_err();
    assert!(err.to_string().contains("repository-relative path"));
}

#[test]
fn rejects_shared_config_repository_with_url_delimiters() {
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let err = AppConfig::shared_base_from_toml(&format!(
        "version = 1\n[config]\nbase = \"acme/standards?ref=main\"\nbase_ref = \"{sha}\"\nbase_path = \"config.toml\"\n"
    ))
    .unwrap_err();
    assert!(err.to_string().contains("owner/repository"));
}

#[test]
fn local_config_overrides_base_and_cumulative_arrays_merge() {
    let effective = AppConfig::compose_toml(
        "version = 1\n[review]\nlanguage = \"en-US\"\nignore = [\"dist/**\", \"build/**\"]\n[policy]\nfocus = [\"security\"]\nallowed_severities = [\"high\"]\n",
        "version = 1\n[review]\nlanguage = \"pt-BR\"\nignore = [\"build/**\", \"vendor/**\"]\n[policy]\nfocus = [\"correctness\"]\nallowed_severities = [\"medium\"]\n",
    )
    .unwrap();
    let parsed: toml::Value = toml::from_str(&effective).unwrap();
    assert_eq!(parsed["review"]["language"].as_str(), Some("pt-BR"));
    assert_eq!(parsed["review"]["ignore"].as_array().unwrap().len(), 3);
    assert_eq!(parsed["policy"]["focus"].as_array().unwrap().len(), 2);
    assert_eq!(
        parsed["policy"]["allowed_severities"][0].as_str(),
        Some("medium")
    );
}

#[test]
fn provider_from_name() {
    assert_eq!(LlmProvider::from_name("openai"), Some(LlmProvider::OpenAI));
    assert_eq!(LlmProvider::from_name("OpenAI"), Some(LlmProvider::OpenAI));
    assert_eq!(LlmProvider::from_name("OPENAI"), Some(LlmProvider::OpenAI));
    assert_eq!(
        LlmProvider::from_name("openrouter"),
        Some(LlmProvider::OpenRouter)
    );
    assert_eq!(
        LlmProvider::from_name("OpenRouter"),
        Some(LlmProvider::OpenRouter)
    );
    assert_eq!(LlmProvider::from_name("groq"), Some(LlmProvider::Groq));
    assert_eq!(LlmProvider::from_name("GROQ"), Some(LlmProvider::Groq));
    assert_eq!(
        LlmProvider::from_name("deepseek"),
        Some(LlmProvider::DeepSeek)
    );
    assert_eq!(LlmProvider::from_name("z.ai"), Some(LlmProvider::Zai));
    assert_eq!(LlmProvider::from_name("zai"), Some(LlmProvider::Zai));
    assert_eq!(
        LlmProvider::from_name("bedrock"),
        Some(LlmProvider::Bedrock)
    );
    assert_eq!(
        LlmProvider::from_name("Amazon-Bedrock"),
        Some(LlmProvider::Bedrock)
    );
    assert!(LlmProvider::Bedrock.has_native_transport());
    assert!(!LlmProvider::OpenRouter.has_native_transport());
    assert_eq!(LlmProvider::from_name("invalid"), None);
    assert_eq!(LlmProvider::from_name(""), None);
}

#[test]
fn provider_defaults() {
    assert_eq!(
        LlmProvider::OpenAI.default_base_url(),
        "https://api.openai.com/v1"
    );
    assert_eq!(LlmProvider::OpenAI.default_model(), "gpt-6-luna");
    assert_eq!(
        LlmProvider::OpenRouter.default_base_url(),
        "https://openrouter.ai/api/v1"
    );
    assert_eq!(LlmProvider::OpenRouter.default_model(), "openai/gpt-6-luna");
    assert_eq!(
        LlmProvider::Groq.default_base_url(),
        "https://api.groq.com/openai/v1"
    );
    assert_eq!(LlmProvider::Groq.default_model(), "openai/gpt-oss-120b");
    assert_eq!(
        LlmProvider::DeepSeek.default_base_url(),
        "https://api.deepseek.com"
    );
    assert_eq!(LlmProvider::DeepSeek.default_model(), "deepseek-flash");
    assert_eq!(
        LlmProvider::Zai.default_base_url(),
        "https://api.z.ai/api/paas/v4"
    );
    assert_eq!(LlmProvider::Zai.default_model(), "glm-5.3");
}

#[test]
fn invalid_provider_never_silently_selects_another_service() {
    let _guard = super::test_env::write();
    temp_env::with_var("CURURU_PROVIDER", Some("not-a-provider"), || {
        assert!(AppConfig::from_local_env().is_err());
    });
    temp_env::with_var("CURURU_PROVIDER", None::<&str>, || {
        let mut config = base_config();
        assert!(
            config
                .merge_toml_str("version = 1\n[provider]\nname = 'not-a-provider'\n")
                .is_err()
        );
    });
}

#[test]
fn rejects_unsupported_version() {
    let mut cfg = base_config();
    let err = cfg.merge_toml_str("version = 2\n").unwrap_err();
    assert!(
        err.to_string().contains("unsupported"),
        "expected unsupported version error"
    );
}

#[test]
fn accepts_minimal_toml() {
    let mut cfg = base_config();
    cfg.merge_toml_str("version = 1\n").unwrap();
    assert_eq!(cfg.llm.provider, LlmProvider::OpenRouter);
    assert!(!cfg.summary.show_cost);
}

#[test]
fn overrides_provider() {
    let _guard = super::test_env::write();
    let mut cfg = base_config();
    cfg.merge_toml_str("version = 1\n[provider]\nname = \"groq\"\nmodel = \"mixtral-8x7b\"\n")
        .unwrap();
    assert_eq!(cfg.llm.provider, LlmProvider::Groq);
    assert_eq!(cfg.llm.model, "mixtral-8x7b");
    assert_eq!(cfg.llm.base_url, "https://api.groq.com/openai/v1");
}

#[test]
fn provider_change_updates_default_model() {
    let _guard = super::test_env::write();
    let mut cfg = base_config();
    assert_eq!(cfg.llm.model, "openai/gpt-6-luna");
    cfg.merge_toml_str("version = 1\n[provider]\nname = \"groq\"\n")
        .unwrap();
    assert_eq!(cfg.llm.provider, LlmProvider::Groq);
    assert_eq!(cfg.llm.model, "openai/gpt-oss-120b");
    assert_eq!(cfg.llm.base_url, "https://api.groq.com/openai/v1");
}

#[test]
fn toml_overrides_generation_parameters() {
    let mut cfg = base_config();
    cfg.merge_toml_str("version = 1\n[provider]\ntemperature = 0.3\nmax_output_tokens = 8192\n")
        .unwrap();
    assert!((cfg.llm.temperature - 0.3).abs() < f32::EPSILON);
    assert_eq!(cfg.llm.max_output_tokens, 8192);
}

#[test]
fn toml_sets_a_validated_reasoning_effort() {
    let mut cfg = base_config();
    cfg.merge_toml_str("version = 1\n[provider]\nreasoning_effort = \"Low\"\n")
        .unwrap();
    assert_eq!(cfg.llm.reasoning_effort.as_deref(), Some("low"));
    cfg.llm.ensure_reasoning_effort_supported().unwrap();

    let error = base_config()
        .merge_toml_str("version = 1\n[provider]\nreasoning_effort = \"turbo\"\n")
        .unwrap_err();
    assert!(format!("{error:#}").contains("unsupported reasoning_effort"));
}

#[test]
fn env_reasoning_effort_wins_over_toml() {
    let _guard = super::test_env::write();
    temp_env::with_var("LLM_REASONING_EFFORT", Some("high"), || {
        let mut cfg = base_config();
        cfg.llm.reasoning_effort = Some("high".into());
        cfg.merge_toml_str("version = 1\n[provider]\nreasoning_effort = \"low\"\n")
            .unwrap();
        assert_eq!(cfg.llm.reasoning_effort.as_deref(), Some("high"));
    });
}

#[test]
fn native_transports_refuse_a_reasoning_effort() {
    for provider in [LlmProvider::Anthropic, LlmProvider::Bedrock] {
        let mut cfg = base_config();
        cfg.llm.provider = provider;
        cfg.llm.ensure_reasoning_effort_supported().unwrap();
        cfg.llm.reasoning_effort = Some("low".into());
        assert!(cfg.llm.ensure_reasoning_effort_supported().is_err());
    }
}

#[test]
fn policy_profile_and_overrides_are_merged() {
    let mut cfg = base_config();
    cfg.merge_toml_str(
        "version = 1\n[review]\nprofile = \"security\"\n[policy]\nmax_findings = 7\nsuggested_changes = true\n",
    )
    .unwrap();
    assert_eq!(cfg.review.policy.profile, "security");
    assert!((cfg.review.policy.minimum_confidence - 0.75).abs() < f32::EPSILON);
    assert_eq!(cfg.review.policy.max_findings, 7);
    assert_eq!(cfg.review.policy.fail_on, FailOn::High);
    assert!(cfg.review.policy.suggested_changes);
}

#[test]
fn invalid_policy_values_are_rejected() {
    let mut cfg = base_config();
    assert!(
        cfg.merge_toml_str("version = 1\n[policy]\nminimum_confidence = 2.0\n")
            .is_err()
    );
    assert!(
        cfg.merge_toml_str("version = 1\n[policy]\nfail_on = \"urgent\"\n")
            .is_err()
    );
}

#[test]
fn analysis_config_is_loaded() {
    let mut cfg = base_config();
    cfg.merge_toml_str(
        "version = 1\n[analysis]\nenabled = true\nsarif_paths = [\"reports/**/*.sarif\"]\nmax_findings = 12\n",
    )
    .unwrap();
    assert!(cfg.analysis.enabled);
    assert_eq!(cfg.analysis.sarif_paths, vec!["reports/**/*.sarif"]);
    assert_eq!(cfg.analysis.max_findings, 12);
}

#[test]
fn env_overrides_toml_generation_parameters() {
    let _guard = super::test_env::write();
    temp_env::with_var("LLM_TEMPERATURE", Some("0.7"), || {
        temp_env::with_var("LLM_MAX_OUTPUT_TOKENS", Some("2048"), || {
            let mut cfg = base_config();
            cfg.llm.temperature = 0.7;
            cfg.llm.max_output_tokens = 2048;
            cfg.merge_toml_str(
                "version = 1\n[provider]\ntemperature = 0.3\nmax_output_tokens = 8192\n",
            )
            .unwrap();
            assert!((cfg.llm.temperature - 0.7).abs() < f32::EPSILON);
            assert_eq!(cfg.llm.max_output_tokens, 2048);
        });
    });
}

#[test]
fn env_var_overrides_toml_provider() {
    let _guard = super::test_env::write();
    temp_env::with_var("CURURU_PROVIDER", Some("openrouter"), || {
        temp_env::with_var("GITHUB_TOKEN", Some("token"), || {
            temp_env::with_var("GITHUB_REPOSITORY", Some("owner/repo"), || {
                temp_env::with_var("PR_NUMBER", Some("1"), || {
                    temp_env::with_var("LLM_API_KEY", Some("key"), || {
                        let mut cfg = AppConfig::from_env().unwrap();
                        cfg.merge_toml_str("version = 1\n[provider]\nname = \"groq\"\n")
                            .unwrap();
                        assert_eq!(cfg.llm.provider, LlmProvider::OpenRouter);
                    });
                });
            });
        });
    });
}

#[test]
fn local_scm_config_uses_neutral_repository_and_credential_overrides() {
    let _guard = super::test_env::write();
    temp_env::with_var(
        "CURURU_REPOSITORY",
        Some("https://github.example/team/service.git"),
        || {
            temp_env::with_var("GITHUB_REPOSITORY", None::<&str>, || {
                temp_env::with_var("CURURU_SCM_TOKEN", Some("scm-token"), || {
                    temp_env::with_var("GITHUB_TOKEN", None::<&str>, || {
                        temp_env::with_var("CURURU_CHANGE_REQUEST_NUMBER", Some("42"), || {
                            temp_env::with_var("PR_NUMBER", None::<&str>, || {
                                temp_env::with_var("LLM_API_KEY", Some("llm-key"), || {
                                    temp_env::with_var("CURURU_SCM_PROVIDER", None::<&str>, || {
                                        temp_env::with_var(
                                            "CURURU_SCM_API_URL",
                                            Some("https://api.github.example/v3"),
                                            || {
                                                temp_env::with_var(
                                                    "CURURU_SCM_SERVER_URL",
                                                    Some("https://github.example"),
                                                    || {
                                                        temp_env::with_var(
                                                            "GITHUB_API_URL",
                                                            None::<&str>,
                                                            || {
                                                                temp_env::with_var(
                                                                    "GITHUB_SERVER_URL",
                                                                    None::<&str>,
                                                                    || {
                                                                        let config =
                                                                            AppConfig::from_env()
                                                                                .unwrap();
                                                                        assert_eq!(
                                                                            config
                                                                                .source_control
                                                                                .repository,
                                                                            "team/service"
                                                                        );
                                                                        assert_eq!(config.source_control.change_request_number, 42);
                                                                        assert_eq!(
                                                                            config
                                                                                .source_control
                                                                                .token,
                                                                            "scm-token"
                                                                        );
                                                                        assert_eq!(
                                                                            config
                                                                                .source_control
                                                                                .web_url,
                                                                            "https://github.example"
                                                                        );
                                                                        assert_eq!(
                                                                            config
                                                                                .source_control
                                                                                .api_url,
                                                                            "https://api.github.example/v3"
                                                                        );
                                                                    },
                                                                );
                                                            },
                                                        );
                                                    },
                                                );
                                            },
                                        );
                                    });
                                });
                            });
                        });
                    });
                });
            });
        },
    );
}

#[test]
fn loading_scm_context_does_not_require_llm_credentials_for_diff_only_commands() {
    let _guard = super::test_env::write();
    temp_env::with_var("CURURU_REPOSITORY", None::<&str>, || {
        temp_env::with_var("GITHUB_REPOSITORY", Some("owner/repo"), || {
            temp_env::with_var("CURURU_SCM_TOKEN", None::<&str>, || {
                temp_env::with_var("GITHUB_TOKEN", Some("scm-token"), || {
                    temp_env::with_var("CURURU_CHANGE_REQUEST_NUMBER", None::<&str>, || {
                        temp_env::with_var("PR_NUMBER", Some("42"), || {
                            temp_env::with_var("LLM_API_KEY", None::<&str>, || {
                                let config = AppConfig::from_env().unwrap();
                                assert_eq!(config.source_control.change_request_number, 42);
                                assert_eq!(config.llm.api_key, "");
                                assert!(config.require_llm_api_key().is_err());
                            });
                        });
                    });
                });
            });
        });
    });
}

#[test]
fn read_only_pr_prefers_explicit_environment_tokens() {
    let _guard = super::test_env::write();
    for (scm_token, expected) in [
        (Some("scm-fixture"), "scm-fixture"),
        (Some(""), "github-fixture"),
    ] {
        temp_env::with_vars(
            [
                ("CURURU_SCM_PROVIDER", Some("github")),
                ("CURURU_REPOSITORY", Some("owner/repo")),
                ("CURURU_CHANGE_REQUEST_NUMBER", Some("42")),
                ("CURURU_SCM_TOKEN", scm_token),
                ("GITHUB_TOKEN", Some("github-fixture")),
            ],
            || {
                let config = AppConfig::from_read_only_pr_env_with(|_| {
                    panic!("an explicit token must bypass gh auth token")
                })
                .unwrap();
                assert_eq!(config.source_control.token, expected);
                assert_eq!(config.source_control.change_request_number, 42);
            },
        );
    }
}

#[test]
fn read_only_pr_uses_gh_when_explicit_tokens_are_absent() {
    let _guard = super::test_env::write();
    temp_env::with_vars(
        [
            ("CURURU_SCM_PROVIDER", Some("github")),
            ("CURURU_REPOSITORY", Some("owner/repo")),
            ("CURURU_CHANGE_REQUEST_NUMBER", Some("42")),
            ("CURURU_SCM_TOKEN", None),
            ("GITHUB_TOKEN", None),
        ],
        || {
            let fixture = "simulated-stdout";
            let config = AppConfig::from_read_only_pr_env_with(|args| {
                assert_eq!(args, ["auth", "token", "--hostname", "github.com"]);
                Ok(gh_output(0, &format!("{fixture}\n"), ""))
            })
            .unwrap();
            assert_eq!(config.source_control.token, fixture);
            assert_eq!(config.source_control.change_request_number, 42);

            let error = AppConfig::from_env().unwrap_err();
            assert!(error.to_string().contains("set CURURU_SCM_TOKEN"));
            let config = AppConfig::from_local_env().unwrap();
            assert_eq!(config.source_control.token.len(), 0);
        },
    );
}

#[test]
fn read_only_pr_explains_gh_failures_without_exposing_output() {
    let _guard = super::test_env::write();
    temp_env::with_vars(
        [
            ("CURURU_SCM_PROVIDER", Some("github")),
            ("CURURU_REPOSITORY", Some("owner/repo")),
            ("CURURU_CHANGE_REQUEST_NUMBER", Some("42")),
            ("CURURU_SCM_TOKEN", None),
            ("GITHUB_TOKEN", Some("")),
        ],
        || {
            let missing =
                AppConfig::from_read_only_pr_env_with(|_| Err(std::io::ErrorKind::NotFound.into()))
                    .unwrap_err();
            assert!(missing.to_string().contains("GitHub CLI not found"));
            let stuck = AppConfig::from_read_only_pr_env_with(|_| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "did not finish within 15 s",
                ))
            })
            .unwrap_err();
            assert!(stuck.to_string().contains("did not finish"), "{stuck}");

            let fixture = "simulated-sensitive-output";
            for (code, stderr, expected) in [
                (
                    1,
                    "no oauth token found for github.com",
                    "gh is not authenticated to github.com: run `gh auth login`",
                ),
                (
                    4,
                    fixture,
                    "gh is not authenticated to github.com: run `gh auth login`",
                ),
                (2, fixture, "`gh auth token` failed"),
                (0, "", "`gh auth token` returned no token"),
            ] {
                let stdout = if code == 0 { "\n" } else { fixture };
                let error =
                    AppConfig::from_read_only_pr_env_with(|_| Ok(gh_output(code, stdout, stderr)))
                        .unwrap_err();
                let message = format!("{error:#}");
                assert!(message.contains(expected));
                if code == 2 {
                    assert!(message.contains(&gh_output(code, "", "").status.to_string()));
                }
                assert!(!message.contains(fixture));
            }
        },
    );
}

#[test]
fn read_only_pr_never_sends_the_github_com_token_to_another_host() {
    let _guard = super::test_env::write();
    for (name, value) in [
        ("CURURU_SCM_API_URL", "https://ghe.example.test/api/v3"),
        ("GITHUB_API_URL", "https://ghe.example.test/api/v3"),
    ] {
        temp_env::with_vars(
            [
                ("CURURU_SCM_PROVIDER", Some("github")),
                ("CURURU_REPOSITORY", Some("owner/repo")),
                ("CURURU_CHANGE_REQUEST_NUMBER", Some("42")),
                ("CURURU_SCM_TOKEN", None),
                ("GITHUB_TOKEN", None),
                ("CURURU_SCM_API_URL", None),
                ("GITHUB_API_URL", None),
                (name, Some(value)),
            ],
            || {
                let error = AppConfig::from_read_only_pr_env_with(|_| {
                    panic!("gh must not be asked for a token for another host")
                })
                .unwrap_err();
                let message = error.to_string();
                assert!(message.contains("only applies to github.com"), "{message}");
                assert!(message.contains("set CURURU_SCM_TOKEN"), "{message}");
            },
        );
    }
}

fn gh_output(code: u8, stdout: &str, stderr: &str) -> std::process::Output {
    #[cfg(unix)]
    use std::os::unix::process::ExitStatusExt;
    #[cfg(windows)]
    use std::os::windows::process::ExitStatusExt;
    use std::process::ExitStatus;

    #[cfg(unix)]
    let status = ExitStatus::from_raw(i32::from(code) << 8);
    #[cfg(windows)]
    let status = ExitStatus::from_raw(u32::from(code));
    std::process::Output {
        status,
        stdout: stdout.as_bytes().to_vec(),
        stderr: stderr.as_bytes().to_vec(),
    }
}

#[test]
fn env_var_overrides_toml_base_url() {
    let _guard = super::test_env::write();
    temp_env::with_var("LLM_BASE_URL", Some("https://custom.example.com"), || {
        temp_env::with_var("GITHUB_TOKEN", Some("token"), || {
            temp_env::with_var("GITHUB_REPOSITORY", Some("owner/repo"), || {
                temp_env::with_var("PR_NUMBER", Some("1"), || {
                    temp_env::with_var("LLM_API_KEY", Some("key"), || {
                        let mut cfg = AppConfig::from_env().unwrap();
                        cfg.merge_toml_str(
                            "version = 1\n[provider]\nbase_url = \"https://ignored.com\"\n",
                        )
                        .unwrap();
                        assert_eq!(cfg.llm.base_url, "https://custom.example.com");
                    });
                });
            });
        });
    });
}

#[test]
fn env_var_overrides_toml_model() {
    let _guard = super::test_env::write();
    temp_env::with_var("LLM_MODEL", Some("custom-model"), || {
        temp_env::with_var("GITHUB_TOKEN", Some("token"), || {
            temp_env::with_var("GITHUB_REPOSITORY", Some("owner/repo"), || {
                temp_env::with_var("PR_NUMBER", Some("1"), || {
                    temp_env::with_var("LLM_API_KEY", Some("key"), || {
                        let mut cfg = AppConfig::from_env().unwrap();
                        cfg.merge_toml_str("version = 1\n[provider]\nmodel = \"ignored\"\n")
                            .unwrap();
                        assert_eq!(cfg.llm.model, "custom-model");
                    });
                });
            });
        });
    });
}

#[test]
fn sets_review_config() {
    let mut cfg = base_config();
    cfg.merge_toml_str(
        "version = 1\n[review]\nmax_diff_bytes = 9999\nchunk_bytes = 1111\nignore = [\"*.lock\"]\n",
    )
    .unwrap();
    assert_eq!(cfg.review.max_diff_bytes, 9999);
    assert_eq!(cfg.review.chunk_bytes, 1111);
}

#[test]
fn comment_mode_defaults_to_inline() {
    let cfg = base_config();
    assert_eq!(cfg.review.comment_mode, CommentMode::Inline);
}

#[test]
fn toml_overrides_comment_mode() {
    let mut cfg = base_config();
    cfg.merge_toml_str("version = 1\n[review]\ncomment_mode = \"summary\"\n")
        .unwrap();
    assert_eq!(cfg.review.comment_mode, CommentMode::Summary);

    let mut cfg = base_config();
    cfg.merge_toml_str("version = 1\n[review]\ncomment_mode = \"inline\"\n")
        .unwrap();
    assert_eq!(cfg.review.comment_mode, CommentMode::Inline);
}

#[test]
fn comment_mode_from_name() {
    assert_eq!(CommentMode::from_name("inline"), Some(CommentMode::Inline));
    assert_eq!(
        CommentMode::from_name("SUMMARY"),
        Some(CommentMode::Summary)
    );
    assert_eq!(
        CommentMode::from_name("  summary  "),
        Some(CommentMode::Summary)
    );
    assert_eq!(CommentMode::from_name("nope"), None);
}

#[test]
fn sets_context_files() {
    let mut cfg = base_config();
    cfg.merge_toml_str(
        r#"
            version = 1
            [context]
            conventions = ["AGENTS.md"]
            specifications = ["docs/sdd/**/*.md"]
            skills = [".agents/skills/**/SKILL.md"]
            additional = ["docs/adr/**/*.md"]
            max_bytes = 50000
            "#,
    )
    .unwrap();
    assert_eq!(cfg.context.conventions, vec!["AGENTS.md"]);
    assert_eq!(cfg.context.max_bytes, 50000);
}

#[test]
fn sets_summary_flags() {
    let mut cfg = base_config();
    cfg.merge_toml_str("version = 1\n[summary]\nshow_cost = true\nshow_usage = true\n")
        .unwrap();
    assert!(cfg.summary.show_cost);
    assert!(cfg.summary.show_usage);
}

#[test]
fn partial_toml_does_not_reset_unset_fields() {
    let mut cfg = base_config();
    cfg.context.max_bytes = 777;
    cfg.merge_toml_str("version = 1\n[context]\nconventions = [\"CONVENTIONS.md\"]\n")
        .unwrap();
    assert_eq!(cfg.context.conventions, vec!["CONVENTIONS.md"]);
    assert_eq!(cfg.context.max_bytes, 777);
}

#[test]
fn language_default_is_pt_br() {
    let cfg = base_config();
    assert_eq!(cfg.review.language, "pt-BR");
}

#[test]
fn toml_overrides_language() {
    let mut cfg = base_config();
    cfg.merge_toml_str("version = 1\n[review]\nlanguage = \"en-US\"\n")
        .unwrap();
    assert_eq!(cfg.review.language, "en-US");
}

#[test]
fn build_globs_empty() {
    let set = build_globs("").unwrap();
    assert!(set.is_empty());
}

#[test]
fn build_globs_multiple() {
    let set = build_globs("*.rs,*.toml").unwrap();
    assert!(set.is_match("main.rs"));
    assert!(set.is_match("Cargo.toml"));
    assert!(!set.is_match("README.md"));
}

#[test]
fn env_required_ok() {
    // temp_env has its own lock: take ours first, like every env writer.
    let _guard = super::test_env::write();
    temp_env::with_var("TEST_ENV_REQUIRED", Some("value"), || {
        assert_eq!(env_required("TEST_ENV_REQUIRED").unwrap(), "value");
    });
}

#[test]
fn env_required_missing() {
    // temp_env has its own lock: take ours first, like every env writer.
    let _guard = super::test_env::write();
    temp_env::with_var("TEST_ENV_UNSET", None::<&str>, || {
        assert!(env_required("TEST_ENV_UNSET").is_err());
    });
}

#[test]
fn env_required_empty() {
    // temp_env has its own lock: take ours first, like every env writer.
    let _guard = super::test_env::write();
    temp_env::with_var("TEST_ENV_EMPTY", Some(""), || {
        assert!(env_required("TEST_ENV_EMPTY").is_err());
    });
}

#[test]
fn env_optional_returns_none_for_empty() {
    // temp_env has its own lock: take ours first, like every env writer.
    let _guard = super::test_env::write();
    temp_env::with_var("TEST_OPT_EMPTY", Some(""), || {
        assert_eq!(env_optional("TEST_OPT_EMPTY"), None);
    });
}

#[test]
fn env_optional_returns_value() {
    // temp_env has its own lock: take ours first, like every env writer.
    let _guard = super::test_env::write();
    temp_env::with_var("TEST_OPT_VAL", Some("hello"), || {
        assert_eq!(env_optional("TEST_OPT_VAL"), Some("hello".into()));
    });
}

#[test]
fn env_parse_invalid_returns_error() {
    // temp_env has its own lock: take ours first, like every env writer.
    let _guard = super::test_env::write();
    temp_env::with_var("TEST_PARSE", Some("not-a-number"), || {
        assert!(env_parse::<u32>("TEST_PARSE", 0).is_err());
    });
}

#[test]
fn env_parse_valid() {
    // temp_env has its own lock: take ours first, like every env writer.
    let _guard = super::test_env::write();
    temp_env::with_var("TEST_PARSE_VALID", Some("42"), || {
        assert_eq!(env_parse::<u32>("TEST_PARSE_VALID", 0).unwrap(), 42);
    });
}

#[test]
fn env_parse_missing_uses_default() {
    // temp_env has its own lock: take ours first, like every env writer.
    let _guard = super::test_env::write();
    temp_env::with_var("TEST_PARSE_MISSING", None::<&str>, || {
        assert_eq!(env_parse::<u32>("TEST_PARSE_MISSING", 99).unwrap(), 99);
    });
}

#[test]
fn provider_name_changes_default_url() {
    let _guard = super::test_env::write();
    temp_env::with_var("CURURU_PROVIDER", Some("groq"), || {
        temp_env::with_var("LLM_BASE_URL", None::<&str>, || {
            temp_env::with_var("LLM_API_KEY", Some("key"), || {
                temp_env::with_var("GITHUB_TOKEN", Some("token"), || {
                    temp_env::with_var("GITHUB_REPOSITORY", Some("owner/repo"), || {
                        temp_env::with_var("PR_NUMBER", Some("1"), || {
                            let cfg = AppConfig::from_env().unwrap();
                            assert_eq!(cfg.llm.provider, LlmProvider::Groq);
                            assert_eq!(cfg.llm.base_url, "https://api.groq.com/openai/v1");
                            assert_eq!(cfg.llm.model, "openai/gpt-oss-120b");
                        });
                    });
                });
            });
        });
    });
}

#[test]
fn auto_approval_is_opt_in_and_validated() {
    let mut cfg = base_config();
    assert!(!cfg.auto_approval.enabled);
    cfg.merge_toml_str(
        "version = 1\n[auto_approval]\nenabled = true\nallowed_paths = [\"docs/**\"]\nblocked_paths = [\"**/payments/**\"]\nmax_changed_files = 5\nmax_changed_lines = 50\nblock_on = \"medium\"\n",
    )
    .unwrap();
    assert!(cfg.auto_approval.enabled);
    assert_eq!(cfg.auto_approval.allowed_paths, ["docs/**"]);
    assert_eq!(cfg.auto_approval.blocked_paths, ["**/payments/**"]);
    assert_eq!(
        (
            cfg.auto_approval.max_changed_files,
            cfg.auto_approval.max_changed_lines
        ),
        (5, 50)
    );
    assert_eq!(cfg.auto_approval.block_on, crate::config::Severity::Medium);
    assert_eq!(
        cfg.auto_approval.mode,
        crate::config::AutoApprovalMode::Enforce
    );
    cfg.merge_toml_str("version = 1\n[auto_approval]\nmode = \"observe\"\n")
        .unwrap();
    assert_eq!(
        cfg.auto_approval.mode,
        crate::config::AutoApprovalMode::Observe
    );
    for invalid in [
        "version = 1\n[auto_approval]\nmode = \"shadow\"\n",
        "version = 1\n[auto_approval]\nblocked_path = [\"x\"]\n",
        "version = 1\n[auto_approval]\nallowed_paths = [\"[\"]\n",
        "version = 1\n[auto_approval]\nblock_on = \"severe\"\n",
        "version = 1\n[auto_approval]\nmax_changed_files = 0\n",
    ] {
        assert!(base_config().merge_toml_str(invalid).is_err(), "{invalid}");
    }
}

#[test]
fn auto_approval_rules_are_validated_and_accumulate_from_a_shared_base() {
    let mut cfg = base_config();
    cfg.merge_toml_str(
        "version = 1\n[auto_approval]\nenabled = true\n[[auto_approval.rules]]\npurpose = \"Auth\"\npaths = [\"src/auth/**\"]\napprove = false\n[[auto_approval.rules]]\npaths = [\"docs/**\"]\nblock_on = \"medium\"\n",
    )
    .unwrap();
    let rules = &cfg.auto_approval.rules;
    assert_eq!(rules.len(), 2);
    assert!(!rules[0].approve && rules[0].purpose == "Auth");
    assert_eq!(rules[1].block_on, Some(crate::config::Severity::Medium));
    for invalid in [
        "version = 1\n[[auto_approval.rules]]\npaths = []\napprove = false\n",
        "version = 1\n[[auto_approval.rules]]\npaths = [\"[\"]\napprove = false\n",
        "version = 1\n[[auto_approval.rules]]\npaths = [\"x\"]\nblock_on = \"severe\"\n",
        "version = 1\n[[auto_approval.rules]]\npaths = [\"x\"]\n",
        "version = 1\n[[auto_approval.rules]]\npaths = [\"x\"]\napprove = false\nseats = 2\n",
    ] {
        assert!(base_config().merge_toml_str(invalid).is_err(), "{invalid}");
    }
    // An organization's rules stay when a repository adds its own.
    let base = "version = 1\n[[auto_approval.rules]]\npaths = [\"src/auth/**\"]\napprove = false\n";
    let local =
        "version = 1\n[[auto_approval.rules]]\npaths = [\"docs/**\"]\nblock_on = \"high\"\n";
    let mut cfg = base_config();
    cfg.merge_toml_str(&AppConfig::compose_toml(base, local).unwrap())
        .unwrap();
    let paths: Vec<_> = cfg
        .auto_approval
        .rules
        .iter()
        .map(|rule| rule.paths[0].as_str())
        .collect();
    assert_eq!(paths, ["src/auth/**", "docs/**"]);
}

#[test]
fn publication_approval_is_opt_in() {
    let mut cfg = base_config();
    assert!(!cfg.publication.require_approval);
    cfg.merge_toml_str("version = 1\n[publication]\nrequire_approval = true\n")
        .unwrap();
    assert!(cfg.publication.require_approval);
    assert!(
        base_config()
            .merge_toml_str("version = 1\n[publication]\nrequire_aproval = true\n")
            .is_err(),
        "a misspelled key must not silently leave publication unprotected"
    );
}

/// `temp_env` takes its own lock; a test that uses it without first taking the
/// environment write guard can deadlock with one that holds the guard.
#[test]
fn every_temp_env_test_takes_the_environment_write_guard() {
    let source = include_str!("tests.rs");
    for test in source.split("\n#[test]\n").skip(1) {
        let name = test.lines().next().unwrap_or_default();
        let uses = test.contains(concat!("temp_env", "::"));
        let guarded = test.contains(concat!("test_env", "::write()"));
        assert!(
            !uses || guarded,
            "{name} uses temp_env without test_env::write()"
        );
    }
}
