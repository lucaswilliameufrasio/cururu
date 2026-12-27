mod action_publication;
mod agent;
mod agent_publication;
mod analysis;
mod anthropic;
mod app;
mod auto_approval;
mod bedrock;
mod codebase;
mod codebase_action;
mod commands;
mod config;
mod context;
mod diagnostics;
mod diff;
mod evaluation;
mod files_source;
mod github;
mod hosted_approval;
mod hosted_publication;
mod incremental;
mod local_git;
mod mcp;
mod mcp_install;
mod model_routing;
mod output;
mod prior_feedback;
mod provider;
mod quality;
mod repository;
mod retry;
mod review;
mod review_input;
mod review_limit;
mod review_local;
mod review_strategy;
mod review_usage;
mod scm;
mod setup;
mod skill_install;

use anyhow::Context;
use clap::{Parser, Subcommand};
use config::{AppConfig, CommentMode};
use std::io::Write;
use tracing_subscriber::{EnvFilter, fmt};

#[derive(Debug, Parser)]
#[command(
    name = "cururu",
    version,
    about = "Self-service code review for hosted change requests"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
    /// Use this local TOML file as the shared `[config]` base for configuration
    /// checks and local reviews, without a token or network.
    #[arg(long, global = true, value_name = "FILE")]
    base_file: Option<std::path::PathBuf>,
}

/// Source selection shared by the local review commands, so the same flags
/// work in `prepare-review`, `api-review` and `review-local`.
#[derive(Debug, Default, clap::Args)]
#[allow(clippy::struct_excessive_bools)]
struct SourceArgs {
    /// Review tracked staged and unstaged changes against HEAD, not untracked files.
    #[arg(long, conflicts_with_all = ["pr", "codebase", "files", "stdin"])]
    local: bool,
    /// Review the configured hosted change request.
    #[arg(long, conflicts_with_all = ["local", "codebase", "files", "stdin"])]
    pr: bool,
    /// Review the committed files at HEAD as existing code, not a change.
    #[arg(long, conflicts_with_all = ["local", "pr", "files", "stdin"])]
    codebase: bool,
    /// Review explicit files, directories or globs from disk as existing
    /// code, with or without a Git repository (repeatable).
    #[arg(long = "files", value_name = "PATH", num_args = 1.., conflicts_with_all = ["local", "pr", "codebase"])]
    files: Vec<String>,
    /// Review a pasted snippet read from standard input as existing code.
    #[arg(long, conflicts_with_all = ["local", "pr", "codebase"])]
    stdin: bool,
    /// Limit a codebase review to files matching this glob (repeatable).
    /// The old `--path` spelling is still accepted as an alias.
    #[arg(long = "codebase-path", alias = "path", value_name = "GLOB")]
    paths: Vec<String>,
    /// Local only: review the committed changes from the merge base of
    /// this branch, tag or commit to --head, as a PR into it shows them.
    #[arg(long, conflicts_with_all = ["pr", "codebase", "files", "stdin"])]
    base: Option<String>,
    /// Local only, with --base: the head of the reviewed range (default HEAD).
    #[arg(long, requires = "base")]
    head: Option<String>,
}

static BASE_FILE_OVERRIDE: std::sync::OnceLock<Option<std::path::PathBuf>> =
    std::sync::OnceLock::new();

fn init_shared_config_file(path: Option<std::path::PathBuf>) {
    let path = path.or_else(|| {
        std::env::var_os("CURURU_SHARED_CONFIG_FILE")
            .filter(|value| !value.is_empty())
            .map(std::path::PathBuf::from)
    });
    let _ = BASE_FILE_OVERRIDE.set(path);
}

/// Local shared base TOML supplied with `--base-file` or
/// `CURURU_SHARED_CONFIG_FILE`, for offline configuration tests.
pub(crate) fn shared_config_file_override() -> Option<std::path::PathBuf> {
    if let Some(value) = BASE_FILE_OVERRIDE.get() {
        return value.clone();
    }
    std::env::var_os("CURURU_SHARED_CONFIG_FILE")
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
}

#[derive(serde::Serialize)]
struct DryRunOutput<'a> {
    #[serde(flatten)]
    review: &'a agent::ReviewResult,
    evaluation: &'a Option<evaluation::EvaluationReport>,
}

#[derive(serde::Serialize)]
struct AgentReviewReceipt<'a> {
    source: &'a str,
    revision: &'a str,
    diff_sha256: &'a str,
    snapshot_sha256: &'a str,
    scope: &'a str,
    ignored_paths: &'a [String],
    review: &'a agent::ReviewResult,
}

#[derive(serde::Serialize)]
struct ApiReviewReceipt<'a> {
    #[serde(flatten)]
    receipt: AgentReviewReceipt<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage: Option<ApiUsage>,
    /// Files whose coverage the model did not report consistently.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    coverage_unconfirmed: Vec<String>,
    /// Binary files and submodule changes that were left out of the review.
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    unreviewable_paths: &'a [String],
    /// Files sent only partially because a diff line is longer than a chunk.
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    truncated_paths: &'a [String],
    /// Findings dropped because the model placed them outside the diff.
    #[serde(skip_serializing_if = "is_zero")]
    dropped_findings: usize,
    /// What `[review].strategy` added, merged and contested.
    #[serde(skip_serializing_if = "Option::is_none")]
    strategy: Option<review_strategy::StrategyReport>,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes a reference"
)]
const fn is_zero(value: &usize) -> bool {
    *value == 0
}

#[derive(serde::Serialize)]
struct ApiUsage {
    prompt_tokens: u64,
    completion_tokens: u64,
    total_tokens: u64,
    cached_tokens: u64,
    reasoning_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    cost: Option<f64>,
}

fn complete_api_usage(results: &[agent::ChunkResult]) -> Option<ApiUsage> {
    if results.is_empty() || results.iter().any(|result| result.usage.is_none()) {
        return None;
    }
    let mut total = ApiUsage {
        prompt_tokens: 0,
        completion_tokens: 0,
        total_tokens: 0,
        cached_tokens: 0,
        reasoning_tokens: 0,
        cost: Some(0.0),
    };
    for result in results {
        let usage = result.usage.as_ref()?;
        total.prompt_tokens = total
            .prompt_tokens
            .checked_add(u64::from(usage.prompt_tokens))?;
        total.completion_tokens = total
            .completion_tokens
            .checked_add(u64::from(usage.completion_tokens))?;
        total.total_tokens = total
            .total_tokens
            .checked_add(u64::from(usage.total_tokens))?;
        total.cached_tokens = total
            .cached_tokens
            .checked_add(u64::from(usage.cached_tokens))?;
        total.reasoning_tokens = total
            .reasoning_tokens
            .checked_add(u64::from(usage.reasoning_tokens))?;
        total.cost = match (total.cost, usage.cost) {
            (Some(a), Some(b)) if b.is_finite() && b >= 0.0 && (a + b).is_finite() => Some(a + b),
            _ => None,
        };
    }
    Some(total)
}

#[cfg(test)]
mod api_usage_tests {
    use super::*;

    fn chunk(usage: Option<cururu_engine::ReviewUsage>) -> agent::ChunkResult {
        agent::ChunkResult {
            review: agent::ReviewResult {
                model: "fixture".into(),
                files_reviewed: 0,
                summary: String::new(),
                findings: vec![],
            },
            usage,
        }
    }

    #[test]
    fn usage_is_only_reported_when_all_chunks_report_it() {
        let usage = cururu_engine::ReviewUsage {
            prompt_tokens: 10,
            completion_tokens: 2,
            total_tokens: 12,
            cached_tokens: 3,
            reasoning_tokens: 0,
            cost: None,
        };
        assert!(complete_api_usage(&[chunk(Some(usage.clone())), chunk(None)]).is_none());
        let total = complete_api_usage(&[chunk(Some(usage.clone())), chunk(Some(usage))]).unwrap();
        assert_eq!(
            (total.prompt_tokens, total.total_tokens, total.cached_tokens),
            (20, 24, 6)
        );
        assert!(total.cost.is_none());
    }
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Add a starter configuration and GitHub Actions workflow to this repository.
    Init,
    /// Guide enabling an optional feature, previewing changes before writing.
    Setup {
        #[command(subcommand)]
        target: SetupTarget,
    },
    /// Show which Cururu features the local configuration enables.
    Status,
    /// Run the self-hosted GitHub App webhook server.
    Serve,
    /// Create a consistent online backup of the configured `SQLite` database.
    BackupSqlite {
        /// Destination path for the backup copy.
        destination: std::path::PathBuf,
    },
    /// Review the current change request and prepare a publication candidate
    /// for approval; nothing is commented on the change request.
    Review,
    /// Publish a GitHub Action candidate from a job approved through a
    /// protected GitHub Environment.
    PublishApprovedReview,
    /// Review the repository's committed files at the workflow's commit as
    /// existing code and post the report as an issue (GitHub Action).
    /// `CURURU_CODEBASE_PATHS` limits the selection with globs.
    ReviewCodebase,
    /// Inspect a hosted review candidate and approve exactly that candidate.
    ApproveHostedReview {
        /// Pull request number (defaults to `PR_NUMBER`).
        #[arg(long)]
        pr: Option<u64>,
        /// Environment approved for GitHub Action candidates.
        #[arg(long, default_value = hosted_publication::DEFAULT_APPROVAL_ENVIRONMENT)]
        environment: String,
    },
    /// Review the change request and print JSON without publishing comments.
    DryRun,
    /// Fetch and print the change-request diff.
    PrintDiff,
    /// Print the merged configuration.
    PrintConfig,
    /// Prepare a bounded, read-only review input without invoking an agent.
    PrepareReview {
        /// Assemble and validate saved `{snapshot_sha256, reviews}` against this target.
        #[arg(long, value_name = "FILE")]
        assemble: Option<std::path::PathBuf>,
        #[command(flatten)]
        source: SourceArgs,
        /// Preview an explicitly selected local SARIF file.
        #[arg(long, requires = "analysis_manifest")]
        sarif: Option<std::path::PathBuf>,
        /// Manifest identifying the revision analyzed by the SARIF file.
        #[arg(long, requires = "sarif")]
        analysis_manifest: Option<std::path::PathBuf>,
    },
    /// Retired: use api-review or an agent's MCP integration instead.
    #[command(hide = true)]
    AgentReview {
        #[arg(long, conflicts_with = "pr", required_unless_present = "pr")]
        local: bool,
        #[arg(long, conflicts_with = "local", required_unless_present = "local")]
        pr: bool,
        /// Explicit HTTP loopback origin of a trusted `OpenCode` V2 server.
        #[arg(long)]
        opencode_server: String,
        /// Confirm sending the diff to the server and its selected provider.
        #[arg(long)]
        confirm_send: bool,
        /// Require the exact snapshot hash previously inspected with prepare-review.
        #[arg(long)]
        expected_snapshot: Option<String>,
        /// Explicit local SARIF evidence (requires --analysis-manifest).
        #[arg(long, requires = "analysis_manifest")]
        sarif: Option<std::path::PathBuf>,
        /// Explicit local manifest tied to the reviewed revision.
        #[arg(long, requires = "sarif")]
        analysis_manifest: Option<std::path::PathBuf>,
    },
    /// Review a source with an external CLI runner (`opencode run`): local
    /// changes by default, or `--files`/`--stdin`/`--codebase`/`--pr`.
    /// Validates and assembles the results and prints JSON without publishing.
    ReviewLocal {
        /// External runner to invoke for each chunk.
        #[arg(long, value_enum, default_value_t = review_local::Runner::Opencode)]
        runner: review_local::Runner,
        /// Model passed to the runner (`opencode run -m <model>`).
        #[arg(long)]
        model: String,
        #[command(flatten)]
        source: SourceArgs,
    },
    /// Review a source with the configured API provider: local changes by
    /// default, or `--files`/`--stdin`/`--codebase`/`--pr`, without publishing.
    ApiReview {
        #[command(flatten)]
        source: SourceArgs,
        /// Output format: the JSON receipt, or a readable report of the findings.
        #[arg(long, value_enum, default_value_t = ReportFormat::Json)]
        format: ReportFormat,
        /// Confirm sending the review input to the configured API provider.
        #[arg(long)]
        confirm_send: bool,
        /// Require the snapshot previously inspected with prepare-review.
        #[arg(long)]
        expected_snapshot: Option<String>,
        /// Explicit local SARIF evidence (requires --analysis-manifest).
        #[arg(long, requires = "analysis_manifest")]
        sarif: Option<std::path::PathBuf>,
        /// Manifest identifying the revision analyzed by the SARIF file.
        #[arg(long, requires = "sarif")]
        analysis_manifest: Option<std::path::PathBuf>,
    },
    /// Preview and explicitly confirm posting an agent review to its current PR.
    PublishAgentReview {
        /// JSON receipt produced by `api-review --pr` or prepared from MCP results.
        receipt: std::path::PathBuf,
        /// Explicit SARIF used to create this receipt.
        #[arg(long, requires = "analysis_manifest")]
        sarif: Option<std::path::PathBuf>,
        /// Explicit manifest used to create this receipt.
        #[arg(long, requires = "sarif")]
        analysis_manifest: Option<std::path::PathBuf>,
    },
    /// Serve read-only review preparation tools over MCP stdio.
    Mcp,
    /// Install or update the versioned cururu-review Agent Skill.
    InstallSkill {
        /// Print the generated SKILL.md without installing it.
        #[arg(long, conflicts_with = "global")]
        print: bool,
        #[arg(long, value_enum, default_value_t = skill_install::Target::Codex)]
        target: skill_install::Target,
        /// Install for the current user instead of the current project.
        #[arg(long)]
        global: bool,
    },
    /// Create a project MCP configuration only if its file does not exist.
    InstallMcp {
        #[arg(value_enum)]
        client: mcp_install::Client,
        /// Cururu executable visible to the client.
        #[arg(long, default_value = "cururu")]
        executable: String,
    },
    /// Check command fields in an MCP configuration without starting the client.
    CheckMcp {
        #[arg(value_enum)]
        client: mcp_install::Client,
        configuration: std::path::PathBuf,
        #[arg(long, default_value = "cururu")]
        executable: String,
    },
    /// Preview a merge without modifying the existing configuration.
    PreviewMcpMerge {
        #[arg(value_enum)]
        client: mcp_install::Client,
        configuration: std::path::PathBuf,
        #[arg(long, default_value = "cururu")]
        executable: String,
    },
    /// Add the server to an existing Codex TOML file without replacing it.
    UpdateCodexMcp {
        configuration: std::path::PathBuf,
        #[arg(long, default_value = "cururu")]
        executable: String,
    },
    /// Write a merged MCP configuration to a new file without replacing the source.
    WriteMcpMerge {
        #[arg(value_enum)]
        client: mcp_install::Client,
        configuration: std::path::PathBuf,
        destination: std::path::PathBuf,
        #[arg(long, default_value = "cururu")]
        executable: String,
    },
    /// Interactively update an existing JSONC configuration with a new backup.
    UpdateJsoncMcp {
        #[arg(value_enum)]
        client: mcp_install::Client,
        configuration: std::path::PathBuf,
        /// New backup file; an existing file is never overwritten.
        #[arg(long)]
        backup: std::path::PathBuf,
        #[arg(long, default_value = "cururu")]
        executable: String,
    },
}

#[derive(Debug, Subcommand)]
enum SetupTarget {
    /// Suggest diff and model output limits from recent PRs (preview only).
    Limits {
        /// Number of recently updated PRs to sample (1 to 100).
        #[arg(long, default_value_t = 20)]
        sample: usize,
    },
    /// Add an opt-in `[auto_approval]` policy to `.cururu.toml` and check requirements.
    AutoApproval {
        /// Append the section after an interactive confirmation (default: preview only).
        #[arg(long)]
        write: bool,
    },
}

#[tokio::main]
#[allow(clippy::too_many_lines)]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    init_shared_config_file(cli.base_file.clone());
    if std::env::var("CURURU_SHOW_PROVIDER_ERRORS").is_ok_and(|value| value == "1") {
        let in_ci = ["CI", "GITHUB_ACTIONS"]
            .iter()
            .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()));
        if provider_text_allowed(&cli.command, in_ci) {
            cururu_engine::provider_error::show_provider_text(true);
        } else {
            eprintln!(
                "CURURU_SHOW_PROVIDER_ERRORS is ignored: it applies only to local `dry-run` and \
                 `api-review` runs outside CI, whose errors stay on this terminal."
            );
        }
    }
    fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    if matches!(cli.command, Command::Init) {
        initialize_repository()?;
        return Ok(());
    }
    match &cli.command {
        Command::Setup {
            target: SetupTarget::Limits { sample },
        } => return setup::limits(std::path::Path::new(".cururu.toml"), *sample).await,
        Command::Setup {
            target: SetupTarget::AutoApproval { write },
        } => return setup::auto_approval(std::path::Path::new(".cururu.toml"), *write, true).await,
        Command::Status => return setup::status(std::path::Path::new(".cururu.toml")).await,
        Command::ReviewLocal {
            runner,
            model,
            source,
        } => {
            let target = target_from_source(source, false)?;
            return Box::pin(review_local::run_local(*runner, model, &target)).await;
        }
        Command::ReviewCodebase => return codebase_action::review().await,
        // A codebase report has no change request, so it is published before
        // the change-request configuration is loaded.
        Command::PublishApprovedReview
            if codebase_action::is_codebase_candidate(&action_publication::candidate_path())
                .unwrap_or(false) =>
        {
            return codebase_action::publish_approved_from_env().await;
        }
        _ => {}
    }
    match &cli.command {
        Command::UpdateJsoncMcp {
            client,
            configuration,
            backup,
            executable,
        } => {
            #[cfg(not(unix))]
            {
                let _ = (client, configuration, backup, executable);
                anyhow::bail!("updating active JSONC is only supported on Unix");
            }
            #[cfg(unix)]
            {
                use std::io::IsTerminal as _;
                anyhow::ensure!(
                    std::io::stdin().is_terminal() && std::io::stderr().is_terminal(),
                    "update requires an interactive terminal"
                );
                let update =
                    mcp_install::ActiveJsoncUpdate::prepare(*client, configuration, executable)?;
                let entry = if matches!(client, mcp_install::Client::Opencode) {
                    serde_json::json!({"cururu":{"type":"local","command":[executable,"mcp"]}})
                } else {
                    serde_json::json!({"cururu":{"type":"stdio","command":executable,"args":["mcp"]}})
                };
                eprintln!(
                    "Will add this entry to {}:\n{}\nBackup: {}. Close clients and editors first; writers ignoring advisory locks can still race. Existing content is not printed because it may contain secrets.",
                    configuration.display(),
                    serde_json::to_string_pretty(&entry)?,
                    backup.display()
                );
                eprint!("Type UPDATE to proceed, or anything else to cancel: ");
                std::io::stderr().flush()?;
                let mut confirmation = String::new();
                std::io::stdin().read_line(&mut confirmation)?;
                anyhow::ensure!(confirmation.trim_end() == "UPDATE", "update cancelled");
                update.apply(backup)?;
                println!("Configuration updated; backup created.");
                return Ok(());
            }
        }
        Command::Serve => {
            app::serve().await?;
            return Ok(());
        }
        Command::BackupSqlite { destination } => {
            app::backup_sqlite(destination).await?;
            return Ok(());
        }
        Command::PrepareReview {
            assemble,
            source,
            sarif,
            analysis_manifest,
            ..
        } => {
            let target = target_from_source(source, true)?;
            let mut prepared = prepare_review_input(&target).await?;
            if let (Some(sarif), Some(manifest)) = (sarif, analysis_manifest) {
                review_input::attach_local_analysis(&mut prepared, sarif, manifest)?;
            }
            if let Some(path) = assemble {
                #[derive(serde::Deserialize)]
                struct Parts {
                    snapshot_sha256: String,
                    reviews: Vec<review_input::ChunkReview>,
                }
                let parts: Parts = serde_json::from_reader(std::io::BufReader::new(
                    std::fs::File::open(path).context("cannot open chunk results")?,
                ))?;
                let review = review_input::assemble_review(
                    &prepared,
                    &parts.snapshot_sha256,
                    parts.reviews,
                )?;
                review_input::validate_findings(&prepared, &review)?;
                println!("{}", serde_json::to_string_pretty(&review)?);
            } else {
                println!("{}", serde_json::to_string_pretty(&prepared)?);
            }
            return Ok(());
        }
        Command::ApiReview {
            source,
            format,
            confirm_send,
            expected_snapshot,
            sarif,
            analysis_manifest,
        } => {
            anyhow::ensure!(
                *confirm_send,
                "sending source code requires --confirm-send; inspect prepare-review first"
            );
            let target = target_from_source(source, false)?;
            let (config, mut prepared) = prepare_api_review(&target).await?;
            if let (Some(sarif), Some(manifest)) = (sarif, analysis_manifest) {
                review_input::attach_local_analysis(&mut prepared, sarif, manifest)?;
            }
            config.require_llm_api_key()?;
            crate::model_routing::check_configuration(&config)?;
            if let Some(expected) = expected_snapshot {
                anyhow::ensure!(
                    expected == &prepared.snapshot_sha256,
                    "review snapshot differs from the expected snapshot; nothing was sent"
                );
            }
            eprintln!(
                "Sending {} diff chunk(s) and configured context, prior feedback and analyzer evidence to the configured API. No review will be published.",
                prepared.chunks.len()
            );
            let ApiReviewRun {
                reviews,
                unconfirmed,
                coverage_unconfirmed,
                dropped_findings,
                usage,
                strategy,
            } = review_with_api(&config, &prepared).await?;
            let (_, mut current) = prepare_api_review(&target).await?;
            if let (Some(sarif), Some(manifest)) = (sarif, analysis_manifest) {
                review_input::attach_local_analysis(&mut current, sarif, manifest)?;
            }
            let result = review_input::assemble_review_with_unconfirmed(
                &current,
                &prepared.snapshot_sha256,
                reviews,
                &unconfirmed,
            )?;
            let receipt = AgentReviewReceipt {
                source: current.source,
                revision: &current.revision,
                diff_sha256: &current.diff_sha256,
                snapshot_sha256: &current.snapshot_sha256,
                scope: current.scope,
                ignored_paths: &current.ignored_paths,
                review: &result,
            };
            if *format == ReportFormat::Markdown {
                print!(
                    "{}",
                    output::render_report(&output::ReportInput {
                        review: &result,
                        scope: current.scope,
                        revision: &current.revision,
                        coverage_unconfirmed: &coverage_unconfirmed,
                        ignored_paths: &current.ignored_paths,
                        unreviewable_paths: &current.unreviewable_paths,
                        truncated_paths: &current.truncated_paths,
                        dropped_findings,
                        link_base: None,
                    })
                );
                return Ok(());
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&ApiReviewReceipt {
                    receipt,
                    usage,
                    coverage_unconfirmed,
                    unreviewable_paths: &current.unreviewable_paths,
                    truncated_paths: &current.truncated_paths,
                    dropped_findings,
                    strategy,
                })?
            );
            return Ok(());
        }
        Command::AgentReview { .. } => anyhow::bail!(
            "agent-review is retired and sends nothing. Use api-review with your configured API key, or invoke Cururu's MCP tools from your agent."
        ),
        Command::Mcp => {
            mcp::serve().await?;
            return Ok(());
        }
        Command::CheckMcp {
            client,
            configuration,
            executable,
        } => {
            use std::io::Read as _;
            let file = std::fs::File::open(configuration).context("cannot open configuration")?;
            anyhow::ensure!(
                file.metadata()?.is_file(),
                "configuration must be a regular file"
            );
            let mut input = String::new();
            file.take(1_048_577)
                .read_to_string(&mut input)
                .context("cannot read configuration as UTF-8")?;
            anyhow::ensure!(input.len() <= 1_048_576, "configuration exceeds size limit");
            mcp_install::check_entry(*client, &input, executable)?;
            println!(
                "Command fields match. This does not verify other settings, client connection, or trust."
            );
            return Ok(());
        }
        Command::InstallSkill {
            target,
            global,
            print,
        } => {
            if *print {
                print!("{}", skill_install::render());
                return Ok(());
            }
            return skill_install::install(*target, *global);
        }
        Command::InstallMcp { client, executable } => {
            let path = mcp_install::install(std::path::Path::new("."), *client, executable)?;
            println!(
                "Created {}. Check client trust, working directory and model disclosure before use.",
                path.display()
            );
            return Ok(());
        }
        Command::UpdateCodexMcp {
            configuration,
            executable,
        } => {
            mcp_install::update_codex(configuration, executable)?;
            println!(
                "Added the Cururu MCP server to {}. Review client trust and disclosure before use.",
                configuration.display()
            );
            return Ok(());
        }
        Command::WriteMcpMerge {
            client,
            configuration,
            destination,
            executable,
        } => {
            mcp_install::write_merge_proposal(*client, configuration, destination, executable)?;
            println!(
                "Created {}. The original is unchanged; review the proposal before applying it.",
                destination.display()
            );
            return Ok(());
        }
        Command::PreviewMcpMerge {
            client,
            configuration,
            executable,
        } => {
            let input = std::fs::read_to_string(configuration)
                .context("failed to read client configuration")?;
            let preview = mcp_install::merge_preview(*client, &input, executable)?;
            eprintln!("Preview only; original unchanged. Review before applying.");
            println!("{preview}");
            return Ok(());
        }
        Command::ApproveHostedReview { pr, environment } => {
            return hosted_approval::approve(*pr, environment).await;
        }
        Command::PublishAgentReview {
            receipt,
            sarif,
            analysis_manifest,
        } => {
            use std::io::IsTerminal;
            anyhow::ensure!(
                std::io::stdin().is_terminal() && std::io::stderr().is_terminal(),
                "publication requires an interactive terminal; no comment was published"
            );
            let receipt = agent_publication::read_receipt(receipt)?;
            let mut config = AppConfig::from_env()?;
            let scm = github::GitHubClient::from_scm_config(&config.source_control)?;
            merge_repository_config(&mut config, &scm).await?;
            let evidence =
                sarif
                    .as_ref()
                    .zip(analysis_manifest.as_ref())
                    .map(|(sarif, manifest)| agent_publication::LocalEvidence {
                        sarif: sarif.clone(),
                        manifest: manifest.clone(),
                    });
            let preview =
                agent_publication::preview(&config, &scm, &receipt, evidence.as_ref()).await?;
            eprintln!(
                "Target: {}\n\n{}\n",
                agent_publication::target(&config)?,
                preview.body
            );
            eprint!("Type PUBLISH to post this exact comment, or anything else to cancel: ");
            std::io::stderr().flush()?;
            let mut confirmation = String::new();
            std::io::stdin().read_line(&mut confirmation)?;
            anyhow::ensure!(
                confirmation.trim_end() == "PUBLISH",
                "publication cancelled"
            );
            let mut current_config = AppConfig::from_env()?;
            merge_repository_config(&mut current_config, &scm).await?;
            agent_publication::publish(&current_config, &scm, &preview).await?;
            println!("Comment submitted. Verify it in the PR conversation.");
            return Ok(());
        }
        _ => {}
    }
    if matches!(cli.command, Command::PrintConfig) {
        let mut config =
            AppConfig::from_local_env().context("failed to load local configuration defaults")?;
        let local = match std::fs::read_to_string(".cururu.toml") {
            Ok(raw) => Some(raw),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error).context("failed to read .cururu.toml"),
        };
        if let Some(base_file) = shared_config_file_override() {
            if let Some(local_raw) = &local {
                compose_shared_base_file(&mut config, local_raw, &base_file)?;
                println!(
                    "Composed local configuration from .cururu.toml with local shared base file {}.",
                    base_file.display()
                );
            } else {
                let base_raw = read_shared_base_file(&base_file)?;
                config
                    .clone()
                    .merge_toml_layer(&base_raw)
                    .with_context(|| format!("invalid shared base file {}", base_file.display()))?;
                config
                    .merge_toml_str(&base_raw)
                    .with_context(|| format!("invalid shared base file {}", base_file.display()))?;
                println!("Loaded local shared base file {}.", base_file.display());
            }
        } else {
            match local {
                Some(local_raw) => match merge_local_config(&mut config, &local_raw).await? {
                    Some(config::SharedConfigSnapshot { source, commit, .. }) => println!(
                        "Merged shared configuration from {}:{} at {} (commit {commit}).",
                        source.repository, source.path, source.reference
                    ),
                    None => println!("Loaded local configuration from .cururu.toml."),
                },
                None => println!("No .cururu.toml found in the current directory."),
            }
        }
        // The same check a review makes before any model call.
        model_routing::check_configuration(&config)?;
        print_redacted_config(&config);
        return Ok(());
    }
    let issue_comment_command =
        if std::env::var("GITHUB_EVENT_NAME").as_deref() == Ok("issue_comment") {
            commands::parse_issue_comment(
                &std::env::var("GITHUB_EVENT_PATH").context("missing GITHUB_EVENT_PATH")?,
            )?
        } else {
            None
        };
    if std::env::var("GITHUB_EVENT_NAME").as_deref() == Ok("issue_comment")
        && issue_comment_command.is_none()
    {
        return Ok(());
    }
    let mut config = match cli.command {
        Command::PrintDiff | Command::DryRun => AppConfig::from_read_only_pr_env(),
        _ => AppConfig::from_env(),
    }
    .context("failed to load configuration")?;
    if matches!(cli.command, Command::Review | Command::DryRun) {
        config.require_llm_api_key()?;
    }
    let source_control: Box<dyn scm::ScmProvider> = Box::new(
        github::GitHubClient::from_scm_config(&config.source_control)?,
    );
    if let Some(command) = &issue_comment_command
        && !source_control.user_can_review(&command.login).await?
    {
        return Ok(());
    }
    // Load trusted configuration only for commands that use review settings.
    if matches!(
        cli.command,
        Command::PrintConfig | Command::Review | Command::DryRun | Command::PublishApprovedReview
    ) {
        let loaded = merge_repository_config(&mut config, source_control.as_ref()).await?;
        if matches!(cli.command, Command::PrintConfig) {
            if loaded {
                println!("Merged configuration from trusted base commit:");
            } else {
                println!("No .cururu.toml found at the trusted base commit.");
            }
            model_routing::check_configuration(&config)?;
            print_redacted_config(&config);
            return Ok(());
        }
    }

    if issue_comment_command
        .as_ref()
        .is_some_and(|command| command.full)
    {
        config.review.policy.incremental = cururu_engine::review_policy::Incremental::Off;
        config.full_review_requested = true;
    }

    match cli.command {
        Command::Serve | Command::BackupSqlite { .. } => {
            unreachable!("handled before loading review configuration")
        }
        Command::Init
        | Command::Setup { .. }
        | Command::Status
        | Command::ReviewCodebase
        | Command::PrepareReview { .. }
        | Command::ReviewLocal { .. }
        | Command::AgentReview { .. }
        | Command::ApiReview { .. }
        | Command::PublishAgentReview { .. }
        | Command::ApproveHostedReview { .. }
        | Command::InstallMcp { .. }
        | Command::InstallSkill { .. }
        | Command::PreviewMcpMerge { .. }
        | Command::UpdateCodexMcp { .. }
        | Command::WriteMcpMerge { .. }
        | Command::CheckMcp { .. }
        | Command::UpdateJsoncMcp { .. }
        | Command::Mcp => {
            unreachable!("handled before loading runtime configuration")
        }
        Command::PrintDiff => {
            let (diff, truncated) = source_control.fetch_diff_with_limit(usize::MAX).await?;
            anyhow::ensure!(
                !truncated,
                "change-request diff exceeded the maximum supported output size"
            );
            println!("{diff}");
        }
        Command::PrintConfig => {}
        Command::DryRun => {
            let result = review::run_review(&config, source_control.as_ref()).await?;
            let report = quality::evaluate(&result.review, config.review.policy.fail_on);
            write_action_outputs(&report)?;
            write_analysis_outputs(&result.analysis)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&DryRunOutput {
                    review: &result.review,
                    evaluation: &result.evaluation,
                })?
            );
        }
        Command::Review => {
            let expected_head_sha = std::env::var("EXPECTED_HEAD_SHA")
                .ok()
                .filter(|sha| !sha.trim().is_empty());
            if let Some(expected) = &expected_head_sha {
                review::ensure_review_head_unchanged(
                    expected,
                    &source_control.fetch_head_sha().await?,
                )?;
            }
            if config.review.policy.incremental.skips_reviewed_head() {
                let head_sha = source_control.fetch_head_sha().await?;
                if review::head_already_reviewed(&config, source_control.as_ref(), &head_sha)
                    .await?
                {
                    println!("Cururu: review already exists for the current revision");
                    return Ok(());
                }
            }
            if issue_comment_command.is_none()
                && let Some(veto) = review_limit::reached(&config, source_control.as_ref()).await?
            {
                let decision =
                    review_limit::escalate(&config, source_control.as_ref(), veto).await?;
                append_github_output(
                    "review_status=skipped_review_limit\nquality_gate=not_run\nquality_gate_passed=false\n",
                )?;
                match &decision {
                    Some(decision) => write_auto_approval_outputs_for(
                        &config,
                        decision,
                        &auto_approval::reasons_json(decision, &config.review.language),
                    )?,
                    None => write_auto_approval_status(&config, "disabled", "[]")?,
                }
                println!(
                    "Cururu: review not performed under review.max_reviews_per_pr; a human was asked to review"
                );
                return Ok(());
            }
            let usage_tracker = crate::review_usage::ReviewUsageTracker::new();
            let mut result = match review::run_review_tracked(
                &config,
                source_control.as_ref(),
                &usage_tracker,
            )
            .await
            {
                Ok(result) => result,
                Err(error) => {
                    // The model may have been paid for this run before it failed.
                    if let Some(mut usage) = usage_tracker.failed_record() {
                        usage.pr = config.source_control.change_request_number;
                        if let Err(record_error) = source_control.record_review_usage(&usage).await
                        {
                            tracing::warn!(
                                %record_error,
                                "could not record this failed review run as a marker comment"
                            );
                        }
                    }
                    if review::publish_diff_limit_notice(&config, source_control.as_ref(), &error)
                        .await?
                    {
                        if let Some(path) = std::env::var_os("GITHUB_OUTPUT") {
                            let mut file = std::fs::OpenOptions::new()
                                .create(true)
                                .append(true)
                                .open(path)?;
                            writeln!(file, "review_status=skipped_diff_limit")?;
                            writeln!(file, "quality_gate=not_run")?;
                            writeln!(file, "quality_gate_passed=false")?;
                        }
                        write_auto_approval_status(
                            &config,
                            if config.auto_approval.enabled {
                                "not_evaluated"
                            } else {
                                "disabled"
                            },
                            "[]",
                        )?;
                        println!(
                            "Cururu: review not performed because the diff exceeded the configured limit"
                        );
                        return Ok(());
                    }
                    if let Some(failure) = error.downcast_ref::<agent::InvalidReviewOutput>() {
                        report_incomplete_review(
                            &config,
                            source_control.as_ref(),
                            &failure.finish_reason,
                        )
                        .await?;
                    }
                    return Err(error);
                }
            };
            // The model was paid for this run even if the head moved while it
            // ran, so record it before rejecting a stale head.
            let mut usage = result.usage_record();
            usage.pr = config.source_control.change_request_number;
            if let Err(error) = source_control.record_review_usage(&usage).await {
                tracing::warn!(%error, "could not record this review run as a marker comment");
            }
            if let Some(expected) = &expected_head_sha {
                review::ensure_review_head_unchanged(expected, &result.head_sha)?;
            }
            let report = quality::evaluate(&result.review, config.review.policy.fail_on);
            write_action_outputs(&report)?;
            write_analysis_outputs(&result.analysis)?;
            result.attach_pr_usage(source_control.as_ref()).await;
            let route =
                auto_approval::decide(&config, source_control.as_ref(), &mut result).await?;
            let inline = matches!(config.review.comment_mode, CommentMode::Inline);
            let candidate = hosted_publication::HostedCandidate::from_review(
                &config,
                &result,
                if inline {
                    build_inline_drafts(&result)
                } else {
                    Vec::new()
                },
                inline,
                false,
            );
            if route == auto_approval::Route::Approved {
                // Publish right after approving: any failure from here on
                // revokes the approval. The opt-in policy replaces the
                // per-candidate publication approval.
                auto_approval::publish_approved(&candidate, source_control.as_ref(), &result)
                    .await?;
                write_auto_approval_outputs(&config, &result)?;
                append_github_output("review_status=completed\n")?;
                println!(
                    "Cururu: PR auto-approved and review published at {}",
                    result.head_sha
                );
            } else if config.publication.require_approval {
                write_auto_approval_outputs(&config, &result)?;
                review::ensure_review_head_unchanged(
                    &result.head_sha,
                    &source_control.fetch_head_sha().await?,
                )?;
                action_publication::prepare(&candidate, source_control.as_ref()).await?;
                println!(
                    "Cururu: candidate {} prepared; nothing was published. Approve the publication job to publish it.",
                    candidate.digest()
                );
            } else {
                // Publication approval is opt-in (`publication.require_approval`):
                // without it the review is published as soon as it completes.
                write_auto_approval_outputs(&config, &result)?;
                review::ensure_review_head_unchanged(
                    &result.head_sha,
                    &source_control.fetch_head_sha().await?,
                )?;
                hosted_publication::publish_candidate(&candidate, source_control.as_ref(), None)
                    .await?;
                hosted_publication::record_published(
                    &candidate,
                    source_control.as_ref(),
                    "Published without a separate approval (`publication.require_approval` is off).",
                )
                .await;
                append_github_output("review_status=completed\n")?;
                println!("Cururu: review published at {}", result.head_sha);
            }
            if !report.passed {
                anyhow::bail!(
                    "quality gate failed: {} finding(s) at or above configured threshold",
                    report.findings_count
                );
            }
        }
        Command::PublishApprovedReview => {
            let github = github::GitHubClient::from_scm_config(&config.source_control)?;
            action_publication::publish_approved(&config, &github).await?;
        }
    }

    Ok(())
}

/// One review of prepared input by Cururu's own call to the configured API.
pub(crate) struct ApiReviewRun {
    pub(crate) reviews: Vec<review_input::ChunkReview>,
    /// Chunks whose coverage the model never reported consistently.
    pub(crate) unconfirmed: Vec<usize>,
    pub(crate) coverage_unconfirmed: Vec<String>,
    pub(crate) dropped_findings: usize,
    pub(crate) usage: Option<ApiUsage>,
    pub(crate) strategy: Option<review_strategy::StrategyReport>,
}

/// Review every chunk of `prepared` with the configured provider, retrying
/// inconsistent or cut-off chunks; the caller assembles and revalidates.
#[allow(clippy::too_many_lines)]
pub(crate) async fn review_with_api(
    config: &AppConfig,
    prepared: &review_input::PreparedReview,
) -> anyhow::Result<ApiReviewRun> {
    review_input::ensure_reviewable(prepared)?;
    // Reject a configured model outside `allowed_models` before any model
    // call. Advisory api-review also applies routing rules; codebase reviews
    // only enforce the list (their selection is already filtered).
    let routed_config;
    let mut critical_route = None;
    let config = if prepared.source == "codebase" {
        crate::model_routing::check_configuration(config)?;
        config
    } else {
        let model_choice = crate::model_routing::resolve_advisory(config, &prepared.routing_input)?;
        critical_route =
            crate::model_routing::critical_route(config, model_choice.as_ref()).cloned();
        routed_config = model_choice
            .as_ref()
            .and_then(|choice| crate::model_routing::apply(config, choice));
        routed_config.as_ref().unwrap_or(config)
    };
    let evidence = serde_json::json!({"repository_context":prepared.repository_context, "prior_feedback":prepared.prior_feedback, "analyzer_evidence":prepared.analyzer_evidence, "suggested_changes":prepared.policy.suggested_changes});
    let evidence_text = serde_json::to_string(&evidence)?;
    anyhow::ensure!(
        evidence_text.len() <= 768 * 1024,
        "review evidence exceeds byte limit"
    );
    let build = |llm: &config::LlmConfig| -> anyhow::Result<Box<dyn cururu_engine::ReviewAgent>> {
        let native = agent::native_agent(
            llm,
            || prepared.review_instructions.into(),
            Some(
                serde_json::json!({"preferences":prepared.review_preferences, "evidence":evidence}),
            ),
        )?;
        Ok(if let Some(native) = native {
            native
        } else {
            Box::new(
                cururu_engine::OpenAiCompatibleAgent::new(
                    agent::openai_settings(llm),
                    prepared.review_instructions.into(),
                )?
                .with_review_preferences(&cururu_engine::review_preferences::ReviewPreferences {
                    language: Some(config.review.language.clone()),
                    tone: Some(config.review.tone.clone()),
                    technical_level: Some(config.review.technical_level.clone()),
                    suggestion_detail: Some(config.review.suggestion_detail.clone()),
                })?
                .with_review_context(&cururu_engine::review_context::ReviewContext {
                    focus: config.review.policy.focus.clone(),
                    files: vec![],
                })?
                .with_host_review_evidence(&evidence_text)?,
            )
        })
    };
    // Codebase reviews keep one reviewer: extra passes over a whole
    // repository would multiply its cost.
    let single = crate::review_strategy::ReviewStrategy::default();
    let strategy = if prepared.source == "codebase" {
        &single
    } else {
        &config.review.strategy
    };
    let extra_reviewers =
        crate::review_strategy::ExtraReviewers::build(strategy, &config.llm, build)?;
    let agent = build(&config.llm)?;
    let agent: Box<dyn cururu_engine::ReviewAgent> = match &critical_route {
        Some(route) => {
            let mut llm = config.llm.clone();
            llm.model.clone_from(&route.model);
            Box::new(agent::CriticalRoutedAgent::new(
                agent,
                build(&llm)?,
                route.clone(),
            ))
        }
        None => agent,
    };
    let (checked, strategy_report) = crate::review_strategy::review_chunks(
        strategy,
        agent.as_ref(),
        &extra_reviewers,
        prepared,
        &prepared.chunks,
        &prepared.prior_feedback,
        &crate::review_strategy::CheckInput {
            repository_context: &serde_json::to_value(&prepared.repository_context)?,
            language: &config.review.language,
            // api-review is advisory: it approves nothing.
            blocks: &|_| false,
            note_call: &|_| {},
        },
    )
    .await?;
    for item in strategy_report.iter().flat_map(|report| &report.contested) {
        eprintln!(
            "Contested and left out: {}:{} {} — {}",
            item.finding.path,
            item.finding.line.unwrap_or_default(),
            item.finding.title,
            item.reason
        );
    }
    let unconfirmed: Vec<usize> = checked
        .iter()
        .zip(&prepared.chunks)
        .filter(|(item, _)| !item.coverage_confirmed)
        .map(|(_, chunk)| chunk.index)
        .collect();
    let mut coverage_unconfirmed: Vec<String> = Vec::new();
    for chunk in prepared
        .chunks
        .iter()
        .filter(|chunk| unconfirmed.contains(&chunk.index))
    {
        for path in &chunk.files {
            if !coverage_unconfirmed.contains(path) {
                coverage_unconfirmed.push(path.clone());
            }
        }
    }
    if !coverage_unconfirmed.is_empty() {
        eprintln!(
            "Warning: the model did not confirm reviewing {} file(s) completely; their findings were still checked.",
            coverage_unconfirmed.len()
        );
    }
    let dropped_findings: usize = checked.iter().map(|item| item.dropped_findings).sum();
    if dropped_findings > 0 {
        eprintln!(
            "Warning: {dropped_findings} finding(s) pointed at lines outside the diff and were dropped."
        );
    }
    let results: Vec<cururu_engine::ChunkResult> =
        checked.into_iter().map(|item| item.result).collect();
    let mut billed = results.clone();
    billed.extend(
        strategy_report
            .iter()
            .flat_map(crate::review_strategy::StrategyReport::pass_results),
    );
    let usage = complete_api_usage(&billed);
    let reviews = results
        .into_iter()
        .zip(&prepared.chunks)
        .map(|(result, chunk)| review_input::ChunkReview {
            chunk_index: chunk.index,
            review: result.review,
        })
        .collect();
    Ok(ApiReviewRun {
        reviews,
        unconfirmed,
        coverage_unconfirmed,
        dropped_findings,
        usage,
        strategy: strategy_report,
    })
}

/// What a review reads: local tracked changes, the configured hosted PR, or
/// the committed files of the local checkout as existing code.
pub(crate) enum ReviewTarget {
    Local(LocalTarget),
    Pr,
    Codebase {
        root: std::path::PathBuf,
        paths: Vec<String>,
    },
    Files {
        root: std::path::PathBuf,
        paths: Vec<String>,
        content: Option<files_source::Snippet>,
    },
}

/// A local review: the repository directory and, optionally, a commit range.
pub(crate) struct LocalTarget {
    pub root: std::path::PathBuf,
    /// With a base, the committed changes from the merge base of `base` and
    /// `head` (default `HEAD`) are reviewed instead of the working tree.
    pub base: Option<String>,
    pub head: Option<String>,
}

impl ReviewTarget {
    /// Build the target selected by the shared source flags. `default_local`
    /// is true for `api-review`/`review-local` (no source flag means local);
    /// `require_source` is true for `prepare-review`.
    fn from_source(
        source: &SourceArgs,
        content: Option<files_source::Snippet>,
        require_source: bool,
        default_local: bool,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            source.codebase || source.paths.is_empty(),
            "--codebase-path selects files for a codebase review; add --codebase"
        );
        let uses_files = !source.files.is_empty() || content.is_some();
        let explicit = source.local || source.pr || source.codebase || uses_files;
        if require_source {
            anyhow::ensure!(
                explicit,
                "--local, --codebase, --pr or --files/--stdin is required"
            );
        }
        let local = source.local || (default_local && !explicit);
        anyhow::ensure!(
            local || (source.base.is_none() && source.head.is_none()),
            "--base and --head select a local commit range; use them with a local review"
        );
        anyhow::ensure!(
            !uses_files || source.base.is_none(),
            "--base and --head select a local commit range; they do not apply to --files/--stdin"
        );
        Ok(if uses_files {
            Self::Files {
                root: ".".into(),
                paths: source.files.clone(),
                content,
            }
        } else if source.codebase {
            Self::Codebase {
                root: ".".into(),
                paths: source.paths.clone(),
            }
        } else if source.pr {
            Self::Pr
        } else {
            Self::Local(LocalTarget {
                root: ".".into(),
                base: source.base.clone(),
                head: source.head.clone(),
            })
        })
    }
}

/// Read stdin when `--stdin` was given, then build the review target.
fn target_from_source(source: &SourceArgs, require_source: bool) -> anyhow::Result<ReviewTarget> {
    let content = if source.stdin {
        Some(read_stdin_snippet()?)
    } else {
        None
    };
    ReviewTarget::from_source(source, content, require_source, true)
}

/// Output of `api-review`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum ReportFormat {
    Json,
    Markdown,
}

async fn prepare_api_review(
    target: &ReviewTarget,
) -> anyhow::Result<(AppConfig, review_input::PreparedReview)> {
    match target {
        ReviewTarget::Pr => {
            let mut config = AppConfig::from_read_only_pr_env()?;
            let scm = github::GitHubClient::from_scm_config(&config.source_control)?;
            merge_repository_config(&mut config, &scm).await?;
            let prepared = review_input::prepare_agent_pr(&config, &scm).await?;
            Ok((config, prepared))
        }
        ReviewTarget::Local(target) => {
            review_input::ensure_git_repository(&target.root)?;
            let range = target
                .base
                .as_deref()
                .map(|base| {
                    review_input::resolve_local_range(&target.root, base, target.head.as_deref())
                })
                .transpose()?;
            let mut warnings = Vec::new();
            let config = if let Some(range) = &range {
                let git = local_git::LocalGit::new(&target.root);
                let mut config = AppConfig::from_local_env_without_origin()?;
                if let Some(raw) = scm::ScmProvider::fetch_config_toml(&git, &range.base).await? {
                    apply_local_config(&mut config, &raw, "local", &mut warnings).await?;
                }
                config
            } else {
                local_review_config(&target.root, "local", &mut warnings).await?
            };
            let mut prepared =
                review_input::prepare_local_with_context(&config, &target.root, range.as_ref())
                    .await?;
            for warning in warnings {
                review_input::push_warning(&mut prepared, warning);
            }
            warn_without_hosted_context(&mut prepared, "local");
            Ok((config, prepared))
        }
        ReviewTarget::Codebase { root, paths } => {
            review_input::ensure_git_repository(root)?;
            let mut warnings = Vec::new();
            let config = local_review_config(root, "codebase", &mut warnings).await?;
            let local = local_git::LocalGit::new(root);
            let revision = scm::ScmProvider::fetch_head_sha(&local).await?;
            let mut prepared =
                review_input::prepare_codebase(&config, &local, revision, paths).await?;
            for warning in warnings {
                review_input::push_warning(&mut prepared, warning);
            }
            warn_without_hosted_context(&mut prepared, "codebase");
            Ok((config, prepared))
        }
        ReviewTarget::Files {
            root,
            paths,
            content,
        } => {
            let mut warnings = Vec::new();
            let config = local_review_config(root, "files", &mut warnings).await?;
            let collection = files_source::collect(paths, content.as_ref(), &config, root)?;
            let mut prepared = files_source::prepare_files(&config, root, collection).await?;
            for warning in warnings {
                review_input::push_warning(&mut prepared, warning);
            }
            warn_without_hosted_context(&mut prepared, "files");
            Ok((config, prepared))
        }
    }
}

/// Non-PR sources never call GitHub; say in the snapshot that hosted context
/// (prior feedback, resolved threads and repository URL) was left out.
fn warn_without_hosted_context(prepared: &mut review_input::PreparedReview, source: &str) {
    review_input::push_warning(
        prepared,
        format!(
            "contexto hospedado indisponível para a fonte {source}: feedback anterior, threads resolvidas e URL do repositório não foram carregados (apenas a fonte pr usa token ou rede); a revisão segue sem eles"
        ),
    );
}

/// Read a pasted snippet from standard input (bounded before it reaches the
/// source limits, which apply the configured diff limit and warn if exceeded).
fn read_stdin_snippet() -> anyhow::Result<files_source::Snippet> {
    use std::io::Read as _;
    let mut content = String::new();
    std::io::stdin()
        .take(1_048_577)
        .read_to_string(&mut content)
        .context("failed to read stdin as UTF-8 text (binary input is not supported on stdin)")?;
    anyhow::ensure!(content.len() <= 1_048_576, "stdin content exceeds 1 MiB");
    Ok(files_source::Snippet {
        name: "stdin".into(),
        content,
    })
}

pub(crate) async fn prepare_review_input(
    target: &ReviewTarget,
) -> anyhow::Result<review_input::PreparedReview> {
    Ok(prepare_api_review(target).await?.1)
}

/// Configuration for a non-PR review in `root`: environment defaults (never
/// inspecting `origin`) and the local `.cururu.toml`. A shared GitHub base is
/// optional: without an explicit `CURURU_SHARED_CONFIG_TOKEN` it is not
/// fetched, and if it cannot be loaded the review proceeds with the local
/// file and a warning. Non-PR sources never require a token or network.
async fn local_review_config(
    root: &std::path::Path,
    source: &str,
    warnings: &mut Vec<String>,
) -> anyhow::Result<AppConfig> {
    let mut config = AppConfig::from_local_env_without_origin()?;
    match std::fs::read_to_string(root.join(".cururu.toml")) {
        Ok(raw) => {
            apply_local_config(&mut config, &raw, source, warnings).await?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("failed to read local configuration"),
    }
    Ok(config)
}

async fn apply_local_config(
    config: &mut AppConfig,
    raw: &str,
    source: &str,
    warnings: &mut Vec<String>,
) -> anyhow::Result<()> {
    apply_local_config_with_base_file(
        config,
        raw,
        source,
        warnings,
        shared_config_file_override().as_deref(),
    )
    .await
}

async fn apply_local_config_with_base_file(
    config: &mut AppConfig,
    raw: &str,
    source: &str,
    warnings: &mut Vec<String>,
    base_file: Option<&std::path::Path>,
) -> anyhow::Result<()> {
    if let Some(base_file) = base_file {
        return compose_shared_base_file(config, raw, base_file);
    }
    let Some(shared) = AppConfig::shared_base_from_toml(raw)? else {
        config
            .merge_toml_str(raw)
            .context("invalid local .cururu.toml")?;
        return Ok(());
    };
    let token = std::env::var("CURURU_SHARED_CONFIG_TOKEN")
        .ok()
        .filter(|token| !token.trim().is_empty());
    let Some(token) = token else {
        warnings.push(format!(
            "configuração base compartilhada {}:{} não foi carregada para a fonte {source}: apenas a fonte pr usa token ou rede; usando apenas o .cururu.toml local",
            shared.repository, shared.path
        ));
        return merge_local_layer_without_shared(config, raw, warnings);
    };
    let mut trial = config.clone();
    match merge_review_config(&mut trial, raw, Some(&token)).await {
        Ok(_) => {
            *config = trial;
        }
        Err(error) => {
            warnings.push(format!(
                "não foi possível carregar a configuração base compartilhada {}:{} para a fonte {source}: {error:#}; a revisão segue sem ela, usando apenas o .cururu.toml local",
                shared.repository, shared.path
            ));
            merge_local_layer_without_shared(config, raw, warnings)?;
        }
    }
    Ok(())
}

/// Merge `.cururu.toml` alone when its shared base is not loaded. Validate it
/// as one layer: fields that depend on the base (such as `allowed_models`)
/// are skipped instead of making the offline review fail hard.
fn merge_local_layer_without_shared(
    config: &mut AppConfig,
    raw: &str,
    warnings: &mut Vec<String>,
) -> anyhow::Result<()> {
    config
        .merge_toml_layer(raw)
        .context("invalid local .cururu.toml")?;
    if raw.contains("review.model_routing") && !crate::model_routing::declares_allowed_models(raw) {
        warnings.push(
            "as regras de [review.model_routing] do .cururu.toml local dependem de allowed_models da base compartilhada e foram descartadas nesta revisão"
                .into(),
        );
    }
    Ok(())
}

pub(crate) fn read_shared_base_file(path: &std::path::Path) -> anyhow::Result<String> {
    std::fs::read_to_string(path)
        .with_context(|| format!("failed to read local shared base file {}", path.display()))
}

/// Compose local `.cururu.toml` over an explicit local shared base file,
/// without a token or network. Used by configuration checks and local reviews
/// to test a reusable base before merging it.
pub(crate) fn compose_shared_base_file(
    config: &mut AppConfig,
    local_raw: &str,
    base_file: &std::path::Path,
) -> anyhow::Result<()> {
    let base_raw = read_shared_base_file(base_file)?;
    anyhow::ensure!(
        AppConfig::shared_base_from_toml(&base_raw)?.is_none(),
        "local shared base file {} cannot extend another base (recursive references are disabled)",
        base_file.display()
    );
    config
        .clone()
        .merge_toml_layer(&base_raw)
        .with_context(|| format!("invalid shared base file {}", base_file.display()))?;
    let label = format!("the local shared base file {}", base_file.display());
    merge_composed_config(config, &base_raw, local_raw, &label)
}

/// Merge a local `.cururu.toml` into `config`. A shared base is read with
/// `CURURU_SHARED_CONFIG_TOKEN`, or else the source-control token
/// (`CURURU_SCM_TOKEN` / `GITHUB_TOKEN`), and composed like in a hosted
/// review: the base first, the repository file over it.
async fn merge_local_config(
    config: &mut AppConfig,
    local_raw: &str,
) -> anyhow::Result<Option<config::SharedConfigSnapshot>> {
    let shared_token = std::env::var("CURURU_SHARED_CONFIG_TOKEN")
        .ok()
        .filter(|token| !token.is_empty());
    merge_review_config(config, local_raw, shared_token.as_deref()).await
}

pub(crate) async fn merge_repository_config(
    config: &mut AppConfig,
    source_control: &dyn scm::ScmProvider,
) -> anyhow::Result<bool> {
    let shared_token = std::env::var("CURURU_SHARED_CONFIG_TOKEN")
        .ok()
        .filter(|token| !token.is_empty());
    merge_repository_config_with_shared_token(config, source_control, shared_token.as_deref()).await
}

async fn merge_repository_config_with_shared_token(
    config: &mut AppConfig,
    source_control: &dyn scm::ScmProvider,
    shared_token: Option<&str>,
) -> anyhow::Result<bool> {
    let base_sha = source_control
        .fetch_base_sha()
        .await
        .context("failed to resolve trusted PR base")?;
    let Some(local_raw) = source_control.fetch_config_toml(&base_sha).await? else {
        config.trusted_config_snapshot = Some((base_sha, None));
        config.shared_config_snapshot = None;
        return Ok(false);
    };

    config.shared_config_snapshot = merge_review_config(config, &local_raw, shared_token).await?;
    config.trusted_config_snapshot =
        Some((base_sha, Some(review::trusted_config_hash(&local_raw))));
    Ok(true)
}

async fn merge_review_config(
    config: &mut AppConfig,
    local_raw: &str,
    shared_token: Option<&str>,
) -> anyhow::Result<Option<config::SharedConfigSnapshot>> {
    let Some(shared) = AppConfig::shared_base_from_toml(local_raw)? else {
        config.merge_toml_str(local_raw)?;
        if let Some(routing) = &mut config.review.model_routing {
            routing.allowed_models_source = Some(LOCAL_CONFIG_LABEL.into());
        }
        return Ok(None);
    };
    // Validate the repository file on its own first, so its errors name it.
    config.clone().merge_toml_layer(local_raw)?;
    let mut shared_github_config = config.source_control.clone();
    shared_github_config
        .repository
        .clone_from(&shared.repository);
    if let Some(token) = shared_token {
        shared_github_config.token = token.to_string();
    }
    anyhow::ensure!(
        !shared_github_config.token.is_empty(),
        "GITHUB_TOKEN or CURURU_SHARED_CONFIG_TOKEN is required to read the shared configuration base"
    );
    let shared_github: std::sync::Arc<dyn scm::ScmProvider> = std::sync::Arc::new(
        github::GitHubClient::from_scm_config(&shared_github_config)?,
    );
    // Resolve a branch or tag once: everything after this, including the
    // pre-publication revalidation, reads this one commit.
    let shared_commit = shared_github
        .resolve_repository_ref(&shared.repository, &shared.reference)
        .await
        .context("failed to resolve shared config base_ref; verify source-control access")?;
    let shared_raw = shared_github
        .fetch_repository_file_at_ref(&shared.repository, &shared.path, &shared_commit)
        .await
        .context("failed to load shared config; verify source-control access")?;
    if AppConfig::shared_base_from_toml(&shared_raw)?.is_some() {
        anyhow::bail!(
            "shared configuration cannot extend another base (recursive references are disabled)"
        );
    }
    let label = format!(
        "the shared base {}:{} at {shared_commit}",
        shared.repository, shared.path
    );
    merge_composed_config(config, &shared_raw, local_raw, &label)?;
    Ok(Some(config::SharedConfigSnapshot {
        source: shared,
        commit: shared_commit,
        hash: review::trusted_config_hash(&shared_raw),
        client: shared_github,
    }))
}

/// Merge a repository file over its shared base. Each file is validated as
/// one layer (the base's errors are labelled as such); fields one layer may
/// leave to the other, such as `review.model_routing.allowed_models`, are
/// required only in the composed result. Arrays the repository file sets
/// replace the base's, except the lists [`AppConfig::compose_toml`] unions.
fn merge_composed_config(
    config: &mut AppConfig,
    shared_raw: &str,
    local_raw: &str,
    shared_label: &str,
) -> anyhow::Result<()> {
    config
        .clone()
        .merge_toml_layer(shared_raw)
        .context("invalid shared base configuration")?;
    let effective = AppConfig::compose_toml(shared_raw, local_raw)?;
    config.merge_toml_str(&effective)?;
    if let Some(routing) = &mut config.review.model_routing {
        routing.allowed_models_source = Some(
            if model_routing::declares_allowed_models(local_raw) {
                LOCAL_CONFIG_LABEL
            } else {
                shared_label
            }
            .into(),
        );
    }
    Ok(())
}

/// How errors name the repository's own configuration file.
const LOCAL_CONFIG_LABEL: &str = "the repository file .cururu.toml";

fn initialize_repository() -> anyhow::Result<()> {
    initialize_repository_at(std::path::Path::new("."))
}

fn initialize_repository_at(root: &std::path::Path) -> anyhow::Result<()> {
    use std::{fs::OpenOptions, io::Write};

    const CONFIG_PATH: &str = ".cururu.toml";
    const WORKFLOW_PATH: &str = ".github/workflows/cururu-review.yml";
    const CONFIG_TEMPLATE: &str = include_str!("../.cururu.toml");
    const WORKFLOW_TEMPLATE: &str = include_str!("../docs/examples/cururu-review.yml");

    for path in [CONFIG_PATH, WORKFLOW_PATH] {
        if std::fs::symlink_metadata(root.join(path)).is_ok() {
            anyhow::bail!(
                "{path} already exists; move it or merge it manually before running `cururu init`"
            );
        }
    }

    std::fs::create_dir_all(root.join(".github/workflows"))
        .context("failed to create .github/workflows")?;
    let mut config = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(root.join(CONFIG_PATH))
        .with_context(|| format!("failed to create {CONFIG_PATH} without overwriting"))?;
    config
        .write_all(CONFIG_TEMPLATE.as_bytes())
        .with_context(|| format!("failed to write {CONFIG_PATH}"))?;
    let mut workflow = match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(root.join(WORKFLOW_PATH))
    {
        Ok(file) => file,
        Err(error) => {
            let _ = std::fs::remove_file(root.join(CONFIG_PATH));
            return Err(error)
                .with_context(|| format!("failed to create {WORKFLOW_PATH} without overwriting"));
        }
    };
    if let Err(error) = workflow.write_all(WORKFLOW_TEMPLATE.as_bytes()) {
        let _ = std::fs::remove_file(root.join(CONFIG_PATH));
        let _ = std::fs::remove_file(root.join(WORKFLOW_PATH));
        return Err(error).with_context(|| format!("failed to write {WORKFLOW_PATH}"));
    }

    println!("Created {CONFIG_PATH} and {WORKFLOW_PATH}.");
    println!("Add LLM_API_KEY as a repository secret, then review the generated files.");
    Ok(())
}

fn write_action_outputs(report: &quality::QualityReport) -> anyhow::Result<()> {
    let Some(path) = std::env::var_os("GITHUB_OUTPUT") else {
        return Ok(());
    };
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .context("failed to open GITHUB_OUTPUT")?;
    writeln!(file, "quality_gate={}", report.status)?;
    writeln!(file, "quality_gate_passed={}", report.passed)?;
    writeln!(file, "findings_count={}", report.findings_count)?;
    writeln!(file, "critical_count={}", report.critical_count)?;
    writeln!(file, "high_count={}", report.high_count)?;
    writeln!(file, "medium_count={}", report.medium_count)?;
    writeln!(file, "low_count={}", report.low_count)?;
    writeln!(file, "highest_severity={}", report.highest_severity)?;
    Ok(())
}

/// Explain an incomplete model response in the job summary and the PR check,
/// with the setting to change; nothing is commented on the PR.
async fn report_incomplete_review(
    config: &AppConfig,
    source_control: &dyn scm::ScmProvider,
    finish_reason: &str,
) -> anyhow::Result<()> {
    let diagnostic = diagnostics::incomplete_review(config, finish_reason);
    if let Some(path) = std::env::var_os("GITHUB_STEP_SUMMARY") {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .context("failed to open GITHUB_STEP_SUMMARY")?;
        writeln!(file, "## {}\n\n{}", diagnostic.title, diagnostic.body)?;
    }
    append_github_output("review_status=incomplete\n")?;
    if let Ok(head) = source_control.fetch_head_sha().await
        && let Err(error) = source_control
            .create_candidate_check(&scm::CandidateCheck {
                head_sha: &head,
                external_id: "diagnostic",
                title: diagnostic.title,
                summary: &diagnostic.body,
                text: &diagnostic.body,
                approval_action: false,
                conclusion: "neutral",
            })
            .await
    {
        tracing::warn!(%error, "could not report the incomplete review check");
    }
    Ok(())
}

fn append_github_output(lines: &str) -> anyhow::Result<()> {
    if let Some(path) = std::env::var_os("GITHUB_OUTPUT") {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .context("failed to open GITHUB_OUTPUT")?;
        file.write_all(lines.as_bytes())?;
    }
    Ok(())
}

/// `auto_approval`, `auto_approval_reasons` and `pr_url` workflow outputs.
fn write_auto_approval_outputs(
    config: &AppConfig,
    result: &review::ReviewOutput,
) -> anyhow::Result<()> {
    result.auto_approval.as_ref().map_or_else(
        || write_auto_approval_status(config, "disabled", "[]"),
        |decision| {
            write_auto_approval_outputs_for(
                config,
                decision,
                &auto_approval::reasons_json(decision, &result.language),
            )
        },
    )
}

/// Outputs when no decision was made: the verdict equals the status.
fn write_auto_approval_status(
    config: &AppConfig,
    status: &str,
    reasons: &str,
) -> anyhow::Result<()> {
    write_auto_approval_lines(config, status, status, reasons, "[]")
}

fn write_auto_approval_outputs_for(
    config: &AppConfig,
    decision: &auto_approval::Decision,
    reasons: &str,
) -> anyhow::Result<()> {
    let paths = serde_json::to_string(&auto_approval::human_review_paths(decision))?;
    write_auto_approval_lines(
        config,
        decision.status(),
        decision.verdict(),
        reasons,
        &paths,
    )
}

/// Always write every output so consuming workflows can rely on them.
fn write_auto_approval_lines(
    config: &AppConfig,
    status: &str,
    verdict: &str,
    reasons: &str,
    paths: &str,
) -> anyhow::Result<()> {
    append_github_output(&format!(
        "auto_approval={status}\nauto_approval_verdict={verdict}\nauto_approval_mode={}\nauto_approval_reasons={reasons}\nhuman_review_paths={paths}\npr_url={}/{}/pull/{}\n",
        config.auto_approval.mode.as_str(),
        config.source_control.web_url.trim_end_matches('/'),
        config.source_control.repository,
        config.source_control.change_request_number
    ))
}

fn write_analysis_outputs(report: &analysis::AnalysisReport) -> anyhow::Result<()> {
    let Some(path) = std::env::var_os("GITHUB_OUTPUT") else {
        return Ok(());
    };
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .context("failed to open GITHUB_OUTPUT")?;
    writeln!(file, "analysis_status={}", report.status)?;
    writeln!(file, "analysis_tools_total={}", report.tools.len())?;
    writeln!(
        file,
        "analysis_tools_failed={}",
        report
            .tools
            .iter()
            .filter(|tool| tool.status == "failed")
            .count()
    )?;
    writeln!(
        file,
        "analysis_tools_not_run={}",
        report
            .tools
            .iter()
            .filter(|tool| tool.status == "not_run")
            .count()
    )?;
    writeln!(file, "analysis_findings_count={}", report.findings.len())?;
    Ok(())
}

fn print_redacted_config(config: &AppConfig) {
    println!("provider: {:?}", config.llm.provider);
    println!("base_url: {}", config.llm.base_url);
    println!("model: {}", config.llm.model);
    println!("evaluator.mode: {:?}", config.evaluator.mode);
    println!("evaluator.model: {}", config.evaluator.model);
    println!("temperature: {}", config.llm.temperature);
    println!("max_output_tokens: {}", config.llm.max_output_tokens);
    println!(
        "reasoning_effort: {}",
        config
            .llm
            .reasoning_effort
            .as_deref()
            .unwrap_or("provider default")
    );
    println!("repository: {}", config.source_control.repository);
    println!(
        "change_request_number: {}",
        config.source_control.change_request_number
    );
    println!("review.max_diff_bytes: {}", config.review.max_diff_bytes);
    println!("review.chunk_bytes: {}", config.review.chunk_bytes);
    println!("review.language: {}", config.review.language);
    println!("review.tone: {}", config.review.tone);
    println!("review.technical_level: {}", config.review.technical_level);
    println!(
        "review.suggestion_detail: {}",
        config.review.suggestion_detail
    );
    println!("review.comment_mode: {:?}", config.review.comment_mode);
    match &config.review.model_routing {
        Some(routing) => {
            for line in model_routing::describe(routing) {
                println!("{line}");
            }
        }
        None => println!("review.model_routing: not configured"),
    }
    println!("{}", config.review.strategy.describe());
    println!("policy: {:#?}", config.review.policy);
    println!("context: {:#?}", config.context);
    println!("summary: {:#?}", config.summary);
    println!("secrets: [redacted]");
}

/// Build review comment drafts from findings. Findings with a valid diff line
/// are anchored inline; others fall back to a file-level comment.
fn build_inline_drafts(result: &review::ReviewOutput) -> Vec<scm::ReviewCommentDraft> {
    result
        .review
        .findings
        .iter()
        .map(|f| {
            let line = f
                .line
                .filter(|line| diff::is_valid_anchor(&result.changed_files, &f.path, *line));
            scm::ReviewCommentDraft {
                path: f.path.clone(),
                line,
                body: output::render_inline_finding(f),
            }
        })
        .collect()
}

/// Whether the provider's own error text may be repeated: only for commands
/// that publish nothing and outside CI, where errors stay on the terminal
/// instead of reaching public logs or check runs.
const fn provider_text_allowed(command: &Command, in_ci: bool) -> bool {
    !in_ci && matches!(command, Command::DryRun | Command::ApiReview { .. })
}

#[cfg(test)]
mod cli_tests {
    use super::{Cli, DryRunOutput, initialize_repository_at, provider_text_allowed};
    use clap::Parser;

    #[test]
    fn provider_text_is_only_for_local_runs_that_publish_nothing() {
        let command = |args: &[&str]| Cli::try_parse_from(args).unwrap().command;
        let dry_run = command(&["cururu", "dry-run"]);
        assert!(provider_text_allowed(&dry_run, false));
        assert!(!provider_text_allowed(&dry_run, true));
        for args in [
            ["cururu", "review"].as_slice(),
            ["cururu", "serve"].as_slice(),
            ["cururu", "mcp"].as_slice(),
            ["cururu", "print-diff"].as_slice(),
        ] {
            assert!(!provider_text_allowed(&command(args), false), "{args:?}");
        }
    }

    const SHARED_WITH_ROUTING: &str = r#"
version = 1

[provider]
model = "deepseek/deepseek-v4.1-flash-1214"

[review.model_routing]
allowed_models = ["deepseek/deepseek-v4.1-flash-1214", "openai/gpt-6.1-terra"]
"#;

    const LOCAL_RULES_ONLY: &str = r#"
version = 1

[config]
base = "org/shared-config"
base_ref = "main"
base_path = "configs/cururu/base.toml"

[[review.model_routing.rules]]
id = "docs"
model = "openai/gpt-6.1-terra"
all_paths = ["docs/**"]
"#;

    fn config_without_model_override() -> crate::AppConfig {
        let mut config = crate::AppConfig::from_local_env().unwrap();
        config.model_override = None;
        config
    }

    #[test]
    fn local_routing_rules_inherit_allowed_models_from_the_shared_base() {
        let mut config = config_without_model_override();
        // The repository file alone is a valid layer.
        config.clone().merge_toml_layer(LOCAL_RULES_ONLY).unwrap();
        super::merge_composed_config(
            &mut config,
            SHARED_WITH_ROUTING,
            LOCAL_RULES_ONLY,
            "the shared base",
        )
        .unwrap();
        let routing = config.review.model_routing.as_ref().unwrap();
        assert_eq!(
            routing.allowed_models,
            ["deepseek/deepseek-v4.1-flash-1214", "openai/gpt-6.1-terra"]
        );
        assert_eq!(routing.rules[0].id, "docs");
    }

    #[test]
    fn allowed_models_missing_from_both_layers_still_fails() {
        let shared = "version = 1\n[provider]\nmodel = \"openai/gpt-6.1-terra\"\n";
        let error = super::merge_composed_config(
            &mut config_without_model_override(),
            shared,
            LOCAL_RULES_ONLY,
            "the shared base",
        )
        .unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("missing field `allowed_models`"),
            "{message}"
        );
        // A repository file without a base keeps the error as well.
        let standalone = LOCAL_RULES_ONLY.replace("[config]", "[ignored_config]");
        let standalone: String = standalone
            .lines()
            .filter(|line| !line.starts_with("base") && !line.starts_with("[ignored"))
            .collect::<Vec<_>>()
            .join("\n");
        let error = config_without_model_override()
            .merge_toml_str(&standalone)
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("missing field `allowed_models`"),
            "{error:#}"
        );
    }

    #[test]
    fn a_local_allowed_models_list_replaces_the_base_list() {
        let local = format!(
            "{LOCAL_RULES_ONLY}\n[review.model_routing]\nallowed_models = [\"openai/gpt-6.1-terra\", \"deepseek/deepseek-v4.1-flash-1214\", \"x/local-only\"]\n"
        );
        let mut config = config_without_model_override();
        super::merge_composed_config(&mut config, SHARED_WITH_ROUTING, &local, "the shared base")
            .unwrap();
        assert_eq!(
            config.review.model_routing.unwrap().allowed_models,
            [
                "openai/gpt-6.1-terra",
                "deepseek/deepseek-v4.1-flash-1214",
                "x/local-only"
            ]
        );
    }

    #[tokio::test]
    async fn local_base_file_composes_rules_only_local_without_a_token() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base.toml");
        std::fs::write(
            &base,
            "version = 1\n[provider]\nmodel = \"x/allowed\"\n[review.model_routing]\nallowed_models = [\"x/allowed\", \"x/cheap\"]\n",
        )
        .unwrap();
        let local = "version = 1\n[config]\nbase = \"org/shared\"\nbase_ref = \"main\"\nbase_path = \"base.toml\"\n[[review.model_routing.rules]]\nid = \"docs\"\nmodel = \"x/cheap\"\nall_paths = [\"docs/**\"]\n";
        let mut config = super::AppConfig::from_local_env_without_origin().unwrap();
        let mut warnings = Vec::new();
        super::apply_local_config_with_base_file(
            &mut config,
            local,
            "local",
            &mut warnings,
            Some(&base),
        )
        .await
        .unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        let routing = config.review.model_routing.as_ref().unwrap();
        assert_eq!(routing.allowed_models, ["x/allowed", "x/cheap"]);
        assert_eq!(routing.rules[0].id, "docs");
        assert!(
            routing
                .allowed_models_source
                .as_deref()
                .unwrap_or_default()
                .contains("local shared base file")
        );
        crate::model_routing::check_configuration(&config).unwrap();
    }

    #[test]
    fn local_config_fallback_accepts_rules_only_without_the_shared_base() {
        let raw = "version = 1\n[config]\nbase = \"org/shared\"\nbase_ref = \"main\"\nbase_path = \"base.toml\"\n[review]\ntone = \"direct\"\n[[review.model_routing.rules]]\nid = \"docs\"\nmodel = \"x/cheap\"\nall_paths = [\"docs/**\"]\n";
        let mut config = config_without_model_override();
        let mut warnings = Vec::new();
        super::merge_local_layer_without_shared(&mut config, raw, &mut warnings).unwrap();
        assert!(config.review.model_routing.is_none());
        assert_eq!(config.review.tone, "direct");
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("regras de [review.model_routing]")),
            "{warnings:?}"
        );
        // A list declared locally still applies as one layer.
        let raw_with_list =
            format!("{raw}\n[review.model_routing]\nallowed_models = [\"x/cheap\"]\n");
        let mut config = config_without_model_override();
        let mut warnings = Vec::new();
        super::merge_local_layer_without_shared(&mut config, &raw_with_list, &mut warnings)
            .unwrap();
        assert_eq!(
            config.review.model_routing.unwrap().allowed_models,
            ["x/cheap"]
        );
        assert!(
            !warnings
                .iter()
                .any(|warning| warning.contains("descartadas"))
        );
    }

    #[test]
    fn a_default_model_outside_inherited_allowed_models_names_the_shared_base() {
        let local = format!("{LOCAL_RULES_ONLY}\n[provider]\nmodel = \"foo/not-allowed\"\n");
        let mut config = config_without_model_override();
        super::merge_composed_config(
            &mut config,
            SHARED_WITH_ROUTING,
            &local,
            "the shared base org/shared-config:configs/cururu/base.toml at abc",
        )
        .unwrap();
        let error = crate::model_routing::check_configuration(&config)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("the default model ([provider].model) `foo/not-allowed`"),
            "{error}"
        );
        assert!(
            error
                .contains("declared in the shared base org/shared-config:configs/cururu/base.toml"),
            "{error}"
        );
        // print-config shows the list, where it came from and the rules.
        let lines = crate::model_routing::describe(config.review.model_routing.as_ref().unwrap());
        assert!(lines[0].starts_with("review.model_routing.allowed_models: [deepseek/deepseek-v4.1-flash-1214, openai/gpt-6.1-terra] (from the shared base"), "{lines:?}");
        assert_eq!(
            lines[1],
            "review.model_routing.rules[0]: id docs, model openai/gpt-6.1-terra, all_paths [docs/**]"
        );
        // Declared in the repository file, the error names that file.
        let own = format!(
            "{local}\n[review.model_routing]\nallowed_models = [\"openai/gpt-6.1-terra\"]\n"
        );
        let mut config = config_without_model_override();
        super::merge_composed_config(&mut config, SHARED_WITH_ROUTING, &own, "the shared base")
            .unwrap();
        let error = crate::model_routing::check_configuration(&config)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("declared in the repository file .cururu.toml"),
            "{error}"
        );
    }

    #[test]
    fn prepare_review_accepts_files_and_stdin_flags() {
        let files =
            super::Cli::try_parse_from(["cururu", "prepare-review", "--files", "a.rs", "b.rs"])
                .unwrap();
        let super::Command::PrepareReview { source, .. } = files.command else {
            panic!("expected prepare-review");
        };
        assert_eq!(source.files, ["a.rs", "b.rs"]);
        assert!(!source.stdin);
        let stdin = super::Cli::try_parse_from(["cururu", "prepare-review", "--stdin"]).unwrap();
        assert!(matches!(
            stdin.command,
            super::Command::PrepareReview { ref source, .. } if source.stdin
        ));
        let review_local = super::Cli::try_parse_from([
            "cururu",
            "review-local",
            "--runner",
            "opencode",
            "--model",
            "m",
            "--files",
            "a.rs",
        ])
        .unwrap();
        assert!(matches!(
            review_local.command,
            super::Command::ReviewLocal { ref source, .. } if source.files == ["a.rs"]
        ));
        let api_files = super::Cli::try_parse_from([
            "cururu",
            "api-review",
            "--confirm-send",
            "--files",
            "a.rs",
        ])
        .unwrap();
        assert!(matches!(
            api_files.command,
            super::Command::ApiReview { ref source, .. } if source.files == ["a.rs"]
        ));
        assert!(
            super::Cli::try_parse_from([
                "cururu",
                "api-review",
                "--confirm-send",
                "--pr",
                "--files",
                "a.rs"
            ])
            .is_err()
        );
        assert!(
            super::Cli::try_parse_from(["cururu", "prepare-review", "--local", "--stdin"]).is_err()
        );
        let codebase = super::Cli::try_parse_from([
            "cururu",
            "prepare-review",
            "--codebase",
            "--codebase-path",
            "src/**",
        ])
        .unwrap();
        assert!(matches!(
            codebase.command,
            super::Command::PrepareReview { ref source, .. } if source.paths == ["src/**"]
        ));
        let legacy = super::Cli::try_parse_from([
            "cururu",
            "prepare-review",
            "--codebase",
            "--path",
            "src/**",
        ])
        .unwrap();
        assert!(matches!(
            legacy.command,
            super::Command::PrepareReview { ref source, .. } if source.paths == ["src/**"]
        ));
    }

    #[test]
    fn shared_source_flags_build_files_and_default_local_targets() {
        let files = super::SourceArgs {
            files: vec!["a.rs".into()],
            ..Default::default()
        };
        let target = super::ReviewTarget::from_source(&files, None, true, true).unwrap();
        assert!(matches!(target, super::ReviewTarget::Files { .. }));
        let default = super::SourceArgs::default();
        let target = super::ReviewTarget::from_source(&default, None, false, true).unwrap();
        assert!(matches!(target, super::ReviewTarget::Local(_)));
        assert!(super::ReviewTarget::from_source(&default, None, true, true).is_err());
        let stdin = super::SourceArgs {
            stdin: true,
            ..Default::default()
        };
        let snippet = super::files_source::Snippet {
            name: "stdin".into(),
            content: "fn x() {}\n".into(),
        };
        assert!(matches!(
            super::ReviewTarget::from_source(&stdin, Some(snippet), false, true).unwrap(),
            super::ReviewTarget::Files { .. }
        ));
    }

    #[test]
    fn init_creates_starter_files_and_refuses_to_overwrite() {
        let root = tempfile::tempdir().unwrap();
        initialize_repository_at(root.path()).unwrap();

        let config_path = root.path().join(".cururu.toml");
        let workflow_path = root.path().join(".github/workflows/cururu-review.yml");
        assert!(config_path.is_file());
        assert!(workflow_path.is_file());

        std::fs::write(&config_path, "user config").unwrap();
        let error = initialize_repository_at(root.path()).unwrap_err();
        assert!(error.to_string().contains("already exists"));
        assert_eq!(std::fs::read_to_string(config_path).unwrap(), "user config");
    }

    #[test]
    fn dry_run_adds_evaluation_without_nesting_or_removing_review_fields() {
        let review = crate::agent::ReviewResult {
            model: "review-model".into(),
            files_reviewed: 2,
            summary: "summary".into(),
            findings: vec![],
        };
        let evaluation = None;
        let json = serde_json::to_value(DryRunOutput {
            review: &review,
            evaluation: &evaluation,
        })
        .unwrap();

        assert_eq!(json["model"], "review-model");
        assert_eq!(json["files_reviewed"], 2);
        assert!(json["findings"].is_array());
        assert!(json["evaluation"].is_null());
        assert!(json.get("review").is_none());
    }
}
