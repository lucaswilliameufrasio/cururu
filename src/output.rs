use std::fmt::Write;

use crate::provider::ProviderUsage;
use crate::review::ReviewOutput;
use crate::review_usage::PrUsage;
use crate::{agent::ReviewFinding, config::Severity};

const MARKER: &str = "<!-- cururu:summary -->";
const FINDING_MARKER: &str = "<!-- cururu:finding -->";
pub const LIMIT_MARKER: &str = "<!-- cururu:diff-limit:v1 -->";

/// Keep untrusted/model-written text from opening an HTML marker that Cururu
/// later reads as its own hidden state.
#[must_use]
pub fn neutralize_markers(value: &str) -> String {
    value.replace("<!--", "&lt;!--")
}

/// Whether `body` contains `marker` as a complete line of its own.
#[must_use]
pub fn contains_marker_line(body: &str, marker: &str) -> bool {
    body.lines().any(|line| line.trim_end() == marker)
}

pub fn render_diff_limit_notice(language: &str, limit: usize, head: &str) -> String {
    if language.to_ascii_lowercase().starts_with("pt") {
        format!(
            "{LIMIT_MARKER}\n## Cururu: revisão não realizada\n\nO diff excedeu o limite configurado `review.max_diff_bytes` ({limit} bytes), ou o limite de download derivado dele. A revisão do commit `{head}` não foi realizada; isto não é uma aprovação. Divida o PR ou avalie aumentar o limite. Aumentá-lo não garante uma revisão completa.\n"
        )
    } else {
        format!(
            "{LIMIT_MARKER}\n## Cururu: review not performed\n\nThe diff exceeded the configured `review.max_diff_bytes` limit ({limit} bytes), or its derived download limit. Commit `{head}` was not reviewed; this is not an approval. Split the PR or consider increasing the limit. Increasing it does not guarantee a complete review.\n"
        )
    }
}
const MAX_EVALUATION_ROWS_IN_COMMENT: usize = 20;

/// Identifies one review run's summary, so a publication is never repeated.
pub fn run_marker(run_id: &str) -> String {
    format!("<!-- cururu:run:v1 id={run_id} -->")
}

pub const fn marker() -> &'static str {
    MARKER
}

pub const fn finding_marker() -> &'static str {
    FINDING_MARKER
}

/// Branded footer appended to every Cururu comment so the automation is recognizable
/// regardless of which provider identity publishes it.
pub fn render_signature(logo_url: Option<&str>) -> String {
    let mut out = String::new();
    out.push_str("\n\n---\n\n");
    out.push_str("> _Cururu_ — revisão automatizada por IA. Trate como auxiliar; não substitui\n");
    out.push_str("> uma revisão humana.\n>\n");
    if let Some(url) = logo_url {
        let _ = writeln!(out, "> ![Cururu](<{url}>)");
    } else {
        out.push_str("> ```\n>      _   _\n>     (o)_(o)\n>      (_) \\\n>     /   \\ \\\n>    |_____|_|\n>    cururu\n> ```");
    }
    out.push('\n');
    out
}

#[allow(clippy::too_many_lines)]
pub fn render_summary_comment(output: &ReviewOutput) -> String {
    let mut out = String::new();
    out.push_str(MARKER);
    out.push('\n');
    let _ = writeln!(out, "<!-- cururu:state:v1 head={} -->", output.head_sha);
    let _ = writeln!(out, "{}", run_marker(&output.run_id));
    if let Some(state) = &output.reviewed_files {
        // Without a marker the next incremental review is complete.
        if let Some(marker) = crate::incremental::render_marker(state) {
            let _ = writeln!(out, "{marker}");
        }
    }
    out.push_str("\n## 🐸 Cururu review\n\n");

    render_header(output, &mut out);

    render_overview(output, &mut out);
    render_not_reviewed(output, &mut out);

    if output.review.findings.is_empty() {
        if output
            .evaluation
            .as_ref()
            .is_some_and(|report| !report.findings.is_empty())
        {
            out.push_str(
                "No findings passed Cururu's review policy; see evaluator judgments below.\n",
            );
        } else {
            // Never imply full coverage when part of the change was not reviewed.
            out.push_str(if output.fully_reviewed() {
                "No issues found.\n"
            } else {
                "No issues found in the reviewed changes; the files listed above were not fully reviewed.\n"
            });
        }
    } else {
        out.push_str("| Severity | File | Line | Finding | Suggestion |\n");
        out.push_str("|---|---|---:|---|---|\n");
        for finding in &output.review.findings {
            out.push_str(&render_finding_row(finding));
        }
    }

    render_left_out(output, &mut out);

    if let Some(report) = &output.evaluation {
        let _ = writeln!(
            out,
            "\n<details><summary>Jev evaluation ({})</summary>\n",
            escape_md(&report.model)
        );
        out.push_str("\n| Status | Defect probability | Severity | Severity confidence | File | Line | Finding |\n|---|---:|---|---:|---|---:|---|\n");
        if let Some(usage) = &report.usage {
            let _ = writeln!(
                out,
                "\nEvaluator token usage: {} input / {} output.\n",
                usage
                    .input_tokens
                    .map_or_else(|| "unavailable".into(), |value| value.to_string()),
                usage
                    .output_tokens
                    .map_or_else(|| "unavailable".into(), |value| value.to_string()),
            );
        }
        for item in report.findings.iter().take(MAX_EVALUATION_ROWS_IN_COMMENT) {
            let line = item
                .finding
                .line
                .map_or_else(|| "-".into(), |line| line.to_string());
            let severity = item.judgment.severity.map_or("not rated", |value| {
                value.as_str().map_or("ignore", |name| name)
            });
            let _ = writeln!(
                out,
                "| {} | {:.2} | {} | {} | `{}` | {} | {} |",
                if item.suppressed {
                    "suppressed by Jev"
                } else if item.published {
                    "published"
                } else {
                    "not published by policy"
                },
                item.judgment.defect_probability,
                escape_md(severity),
                item.judgment
                    .severity_confidence
                    .map_or_else(|| "unavailable".into(), |value| format!("{value:.2}")),
                escape_md(&truncate_chars(&item.finding.path, 120)),
                line,
                escape_md(&truncate_chars(&item.finding.title, 160)),
            );
        }
        let hidden_audit_rows = report
            .findings
            .len()
            .saturating_sub(MAX_EVALUATION_ROWS_IN_COMMENT);
        if hidden_audit_rows > 0 || report.omitted_findings > 0 {
            let _ = writeln!(
                out,
                "\nEvaluator audit truncated for comment size: {} of {} evaluated rows hidden; {} candidate(s) were not sent to Jev. Full details are in dry-run JSON.\n",
                hidden_audit_rows,
                report.findings.len(),
                report.omitted_findings,
            );
        }
        out.push_str("\n</details>\n");
    }

    out.push_str(&render_signature(output.logo_url.as_deref()));
    out
}

/// The auto-approval decision and the model's own summary.
fn render_overview(output: &ReviewOutput, out: &mut String) {
    if let Some(decision) = &output.auto_approval {
        out.push_str(&crate::auto_approval::render_section(
            decision,
            &output.language,
        ));
        out.push('\n');
    }
    let summary = output.review.summary.trim();
    if !summary.is_empty() {
        // Model text is untrusted: keep it from forging hidden markers.
        let _ = write!(
            out,
            "**Summary:** {}\n\n",
            neutralize_markers(summary).replace('\n', " ")
        );
    }
}

/// What a readable `api-review` report shows.
pub struct ReportInput<'a> {
    pub review: &'a crate::agent::ReviewResult,
    pub scope: &'a str,
    pub revision: &'a str,
    pub coverage_unconfirmed: &'a [String],
    /// Paths excluded by `review.ignore`.
    pub ignored_paths: &'a [String],
    pub unreviewable_paths: &'a [String],
    pub truncated_paths: &'a [String],
    pub dropped_findings: usize,
    /// When set (`https://host/owner/repo/blob/<sha>`), locations link to
    /// the reviewed file and line.
    pub link_base: Option<&'a str>,
}

/// A plain Markdown list of the problems found, for reading in a terminal or
/// an agent; nothing in it is meant to be published.
#[must_use]
pub fn render_report(input: &ReportInput<'_>) -> String {
    let mut out = String::from("# Cururu review report\n\n");
    let _ = writeln!(out, "Scope: {}  ", input.scope);
    let _ = writeln!(out, "Revision: `{}`\n", input.revision);
    let findings = &input.review.findings;
    if findings.is_empty() {
        out.push_str(
            if input.unreviewable_paths.is_empty()
                && input.truncated_paths.is_empty()
                && input.coverage_unconfirmed.is_empty()
                && input.dropped_findings == 0
            {
                "No issues found.\n"
            } else {
                "No issues found in the reviewed files; see below what was not fully reviewed.\n"
            },
        );
    } else {
        let _ = writeln!(out, "{} finding(s):\n", findings.len());
    }
    // Model text must not forge Cururu's hidden markers.
    let text = |value: &str| neutralize_markers(value);
    for (index, finding) in findings.iter().enumerate() {
        // A backtick would end the inline code span of the label.
        let path = neutralize_markers(&finding.path).replace('`', "'");
        let label = finding
            .line
            .map_or_else(|| path.clone(), |line| format!("{path}:{line}"));
        let location = input.link_base.map_or_else(
            || format!("`{label}`"),
            |base| {
                let anchor = finding.line.map_or_default(|line| format!("#L{line}"));
                format!("[`{label}`]({base}/{}{anchor})", url_path(&finding.path))
            },
        );
        let _ = writeln!(
            out,
            "## {}. [{}] {location} {}\n\n{}\n\n**Suggestion:** {}\n\n_Confidence {:.2}_\n",
            index + 1,
            finding.severity.to_uppercase(),
            text(&finding.title),
            text(&finding.message),
            text(&finding.suggestion),
            finding.confidence
        );
    }
    for (label, paths) in [
        (
            "Not reviewed (binary, unreadable or oversized files, submodule changes, or unsafe paths)",
            input.unreviewable_paths,
        ),
        (
            "Partially reviewed (a line longer than review.chunk_bytes was cut)",
            input.truncated_paths,
        ),
        (
            "Coverage not confirmed by the model",
            input.coverage_unconfirmed,
        ),
        ("Excluded by review.ignore", input.ignored_paths),
    ] {
        if !paths.is_empty() {
            let list: Vec<String> = paths.iter().map(|path| neutralize_markers(path)).collect();
            let _ = writeln!(out, "**{label}:** {}\n", list.join(", "));
        }
    }
    if input.dropped_findings > 0 {
        let _ = writeln!(
            out,
            "**Findings dropped:** {} placed on lines outside the input.\n",
            input.dropped_findings
        );
    }
    out
}

/// Percent-encode a repository path for a URL, keeping `/` between
/// segments, so characters such as `)`, `#` or spaces cannot change where a
/// Markdown link points.
fn url_path(path: &str) -> String {
    let mut encoded = String::with_capacity(path.len());
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

fn render_not_reviewed(output: &ReviewOutput, out: &mut String) {
    if let Some(selection) = &output.incremental {
        let since = selection
            .since_head
            .get(..12)
            .unwrap_or(&selection.since_head);
        let _ = write!(
            out,
            "**Incremental review:** {} changed file(s) reviewed since `{since}`; {} file(s) with the same patch as then were not sent again, and their earlier findings stay on the PR. Comment `/cururu review --full` for a complete review.\n\n",
            selection.changed.len(),
            selection.unchanged.len()
        );
    }
    if output.dropped_findings > 0 {
        let _ = write!(
            out,
            "**Findings dropped:** {} — the model placed them on lines outside the diff twice, so they were not published.\n\n",
            output.dropped_findings
        );
    }
    if !output.truncated_paths.is_empty() {
        let paths: Vec<String> = output
            .truncated_paths
            .iter()
            .take(20)
            .map(|path| format!("`{}`", neutralize_markers(path).replace('`', "'")))
            .collect();
        let more = output.truncated_paths.len().saturating_sub(paths.len());
        let _ = write!(
            out,
            "**Partially reviewed:** {}{} — a diff line longer than `review.chunk_bytes` was cut before review, so part of these changes was not seen.\n\n",
            paths.join(", "),
            if more > 0 {
                format!(" and {more} more")
            } else {
                String::new()
            }
        );
    }
    if !output.unconfirmed_paths.is_empty() {
        let paths: Vec<String> = output
            .unconfirmed_paths
            .iter()
            .take(20)
            .map(|path| format!("`{}`", neutralize_markers(path).replace('`', "'")))
            .collect();
        let more = output.unconfirmed_paths.len().saturating_sub(paths.len());
        let _ = write!(
            out,
            "**Coverage not confirmed by the model:** {}{} — findings for these files were checked, but the model did not report reviewing all of them.\n\n",
            paths.join(", "),
            if more > 0 {
                format!(" and {more} more")
            } else {
                String::new()
            }
        );
    }
    if output.unreviewable_paths.is_empty() {
        return;
    }
    let paths: Vec<String> = output
        .unreviewable_paths
        .iter()
        .take(20)
        .map(|path| format!("`{}`", neutralize_markers(path).replace('`', "'")))
        .collect();
    let more = output.unreviewable_paths.len().saturating_sub(paths.len());
    let _ = write!(
        out,
        "**Not reviewed (binary files or submodule changes):** {}{}\n\n",
        paths.join(", "),
        if more > 0 {
            format!(" and {more} more")
        } else {
            String::new()
        }
    );
}

fn render_header(output: &ReviewOutput, out: &mut String) {
    let _ = writeln!(
        out,
        "**Model:** `{}`  ",
        neutralize_markers(&output.model).replace('`', "'")
    );
    if let Some(choice) = &output.model_choice {
        let _ = writeln!(out, "**Model choice:** {}  ", escape_md(&choice.reason()));
    }
    if let Some(critical) = &output.critical_review {
        let _ = writeln!(
            out,
            "**Critical paths model:** `{}` ({} of {} chunk(s))  ",
            neutralize_markers(&critical.model).replace('`', "'"),
            critical.chunks,
            critical.total_chunks
        );
    }
    if let Some(strategy) = &output.strategy {
        render_strategy(strategy, out);
    }
    if let Some(effort) = &output.reasoning_effort {
        let _ = writeln!(
            out,
            "**Reasoning effort:** `{}`  ",
            neutralize_markers(effort).replace('`', "'")
        );
    }
    let _ = writeln!(
        out,
        "**Files reviewed:** `{}`  ",
        output.review.files_reviewed
    );
    let _ = write!(out, "**Findings:** `{}`\n\n", output.review.findings.len());

    if !output.context_files.is_empty() {
        let files: Vec<String> = output
            .context_files
            .iter()
            .map(|path| neutralize_markers(path).replace('`', "'"))
            .collect();
        let _ = write!(out, "**Context files:** `{}`\n\n", files.join(", "));
    }

    if output.analysis.status != "disabled" {
        let _ = writeln!(
            out,
            "**Analyzer status:** `{}`  ",
            neutralize_markers(&output.analysis.status).replace('`', "'")
        );
        if !output.analysis.tools.is_empty() {
            let _ = writeln!(
                out,
                "**Analyzer tools:** {}  ",
                output
                    .analysis
                    .tools
                    .iter()
                    .map(|tool| format!(
                        "`{}`: `{}`",
                        neutralize_markers(&tool.name).replace('`', "'"),
                        neutralize_markers(&tool.status).replace('`', "'")
                    ))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
    }

    if !output.show_usage && !output.show_cost {
        return;
    }
    match &output.usage {
        Some(usage) if output.show_usage => render_usage(usage, output.show_cost, out),
        Some(usage) => render_cost(usage.cost, out),
        None => {
            if output.show_usage {
                out.push_str("**Tokens (this review):** unavailable from the LLM provider.  \n");
            }
            if output.show_cost {
                render_cost(None, out);
            }
        }
    }
    render_usage_by_model(output, out);
    if let Some(total) = &output.pr_usage {
        render_pr_usage(total, output.show_usage, output.show_cost, out);
    }
}

/// How the review's usage splits between the models that read it; nothing
/// when a single model did. With a strategy each share says what it paid for,
/// since one model can both review and check the findings.
fn render_usage_by_model(output: &ReviewOutput, out: &mut String) {
    let part = |model: &str, role: Option<&str>, usage: Option<&ProviderUsage>| {
        let mut facts = Vec::new();
        if output.show_cost {
            facts.push(usage.and_then(|usage| usage.cost).map_or_else(
                || "cost unavailable".to_owned(),
                |cost| format!("`${cost:.6}`"),
            ));
        }
        if output.show_usage {
            facts.push(usage.map_or_else(
                || "tokens unavailable".to_owned(),
                |usage| format!("{} tokens", usage.total_tokens),
            ));
        }
        format!(
            "`{}`{} {}",
            neutralize_markers(model).replace('`', "'"),
            role.map_or_else(String::new, |role| format!(" ({role})")),
            facts.join(", ")
        )
    };
    let strategy = output.strategy.as_ref();
    let mut parts = Vec::new();
    match (&output.critical_review, &output.strategy) {
        (Some(critical), _) => {
            parts.push(part(
                &critical.model,
                strategy.map(|_| "first review, critical paths"),
                critical.usage.as_ref(),
            ));
            if critical.chunks < critical.total_chunks {
                parts.push(part(
                    &output.model,
                    strategy.map(|_| "first review"),
                    critical.other_usage.as_ref(),
                ));
            }
        }
        (None, Some(strategy)) => {
            parts.push(part(
                &output.model,
                Some("first review"),
                strategy.first_usage.as_ref(),
            ));
        }
        (None, None) => {}
    }
    for pass in strategy.iter().flat_map(|report| &report.passes) {
        parts.push(part(
            &pass.model,
            Some(pass.role.label()),
            pass.usage.as_ref(),
        ));
    }
    if parts.len() > 1 {
        let _ = writeln!(out, "**By model (this review):** {}  ", parts.join("; "));
    }
}

/// What the review strategy added, merged and contested.
fn render_strategy(report: &crate::review_strategy::StrategyReport, out: &mut String) {
    let model = |name: &str| format!("`{}`", neutralize_markers(name).replace('`', "'"));
    let mut facts = Vec::new();
    if let Some(name) = &report.second_model {
        facts.push(format!(
            "second reviewer {} added {} finding(s)",
            model(name),
            report.added
        ));
        facts.push(format!("{} duplicate(s) merged", report.merged.len()));
    }
    if let Some(name) = &report.adversarial_model {
        facts.push(format!(
            "{} refuted {} finding(s)",
            model(name),
            report.contested.len() + report.kept_despite_objection
        ));
    }
    if report.kept_despite_objection > 0 {
        facts.push(format!(
            "{} of them kept because they block the decision",
            report.kept_despite_objection
        ));
    }
    if report.second_review_failures > 0 {
        facts.push(format!(
            "the second review failed on {} chunk(s)",
            report.second_review_failures
        ));
    }
    if report.check_failures > 0 {
        facts.push(format!(
            "the findings check failed on {} chunk(s), whose findings were all kept",
            report.check_failures
        ));
    }
    let _ = writeln!(
        out,
        "**Strategy:** `{}` ({})  ",
        report.kind.as_str(),
        facts.join("; ")
    );
}

/// Merged and refuted findings stay readable, so a wrong decision of the
/// check can be noticed.
fn render_left_out(output: &ReviewOutput, out: &mut String) {
    let Some(report) = &output.strategy else {
        return;
    };
    if !report.merged.is_empty() {
        let _ = writeln!(
            out,
            "\n<details><summary>Findings merged as duplicates ({})</summary>\n",
            report.merged.len()
        );
        out.push_str("| File | Line | Finding | Merged into |\n|---|---:|---|---|\n");
        for item in &report.merged {
            let finding = &item.finding;
            let _ = writeln!(
                out,
                "| `{}` | {} | {} | {} |",
                escape_md(&truncate_chars(&finding.path, 120)),
                finding
                    .line
                    .map_or_else(|| "-".into(), |line| line.to_string()),
                escape_md(&truncate_chars(&finding.title, 160)),
                escape_md(&truncate_chars(&item.into, 160)),
            );
        }
        out.push_str("\n</details>\n");
    }
    if report.contested.is_empty() {
        return;
    }
    let _ = writeln!(
        out,
        "\n<details><summary>Contested findings, not published ({})</summary>\n",
        report.contested.len()
    );
    out.push_str("| Severity | File | Line | Finding | Why it was refuted |\n");
    out.push_str("|---|---|---:|---|---|\n");
    for item in &report.contested {
        let finding = &item.finding;
        let _ = writeln!(
            out,
            "| {} | `{}` | {} | {} | {} |",
            escape_md(&finding.severity),
            escape_md(&truncate_chars(&finding.path, 120)),
            finding
                .line
                .map_or_else(|| "-".into(), |line| line.to_string()),
            escape_md(&truncate_chars(&finding.title, 160)),
            escape_md(&truncate_chars(&item.reason, 400)),
        );
    }
    out.push_str("\n</details>\n");
}

fn render_pr_usage(total: &PrUsage, show_usage: bool, show_cost: bool, out: &mut String) {
    let reviews = total.reviews;
    let floor = if total.complete {
        ""
    } else {
        " (at least; older history unavailable)"
    };
    if show_usage {
        let _ = write!(
            out,
            "**Tokens (PR total, {reviews} review(s)){floor}:** {} prompt + {} completion = {} total",
            total.prompt, total.completion, total.total
        );
        if total.reviews_with_usage < reviews {
            let _ = write!(
                out,
                " ({} review(s) without token data)",
                reviews - total.reviews_with_usage
            );
        }
        out.push_str("  \n");
    }
    if show_cost {
        if total.reviews_with_cost == 0 {
            out.push_str("**Cost (PR total):** unavailable from the LLM provider.  \n");
        } else {
            let _ = write!(
                out,
                "**Provider-reported cost (PR total, {reviews} review(s)){floor}:** `${:.6}`",
                total.cost
            );
            if total.reviews_with_cost < reviews {
                let _ = write!(
                    out,
                    " ({} review(s) without cost data)",
                    reviews - total.reviews_with_cost
                );
            }
            out.push_str("  \n");
        }
    }
    out.push_str(
        "_PR totals include every Cururu review run recorded on this PR, including candidates that were not published._\n\n",
    );
}

/// Body for a single inline review comment anchored to a diff line.
pub fn render_inline_finding(f: &ReviewFinding) -> String {
    let title = if f.title.trim().is_empty() {
        "Finding".to_string()
    } else {
        neutralize_markers(f.title.trim())
    };

    let mut out = String::new();
    out.push_str(FINDING_MARKER);
    out.push_str("\n\n");
    let severity = Severity::from_name(&f.severity).map_or_else(
        || "Finding".to_string(),
        |severity| severity.as_str().to_uppercase(),
    );
    let _ = write!(out, "**{severity}**: {title}");
    out.push('\n');
    let message = neutralize_markers(f.message.trim()).replace('\n', " ");
    let suggestion = neutralize_markers(f.suggestion.trim()).replace('\n', " ");
    if !message.is_empty() {
        let _ = write!(out, "\n{message}");
    }
    if !suggestion.is_empty() {
        let _ = write!(out, "\n\n> **Sugestão:** {suggestion}");
    }
    if let Some(change) = &f.suggested_change
        && !change.replacement.is_empty()
        && !change.replacement.contains('\n')
        && !change.replacement.contains("```")
    {
        let _ = write!(out, "\n\n```suggestion\n{}\n```", change.replacement);
    }
    out
}

fn render_usage(usage: &ProviderUsage, show_cost: bool, out: &mut String) {
    out.push_str("**Tokens (this review):** ");
    let _ = write!(
        out,
        "{} prompt + {} completion = {} total",
        usage.prompt_tokens, usage.completion_tokens, usage.total_tokens,
    );
    if usage.cached_tokens > 0 {
        let _ = write!(out, " ({} cached)", usage.cached_tokens);
    }
    if usage.reasoning_tokens > 0 {
        let _ = write!(out, " ({} reasoning)", usage.reasoning_tokens);
    }
    out.push_str("  \n");

    if show_cost {
        render_cost(usage.cost, out);
    }
}

fn render_cost(cost: Option<f64>, out: &mut String) {
    match cost {
        Some(cost) => {
            let _ = writeln!(
                out,
                "**Provider-reported cost (this review):** `${cost:.6}`  "
            );
        }
        None => out.push_str("**Cost (this review):** unavailable from the LLM provider.  \n"),
    }
}

fn render_finding_row(f: &ReviewFinding) -> String {
    let line_str = f.line.map_or_else(|| "-".to_string(), |v| v.to_string());
    let title = if f.title.trim().is_empty() {
        f.message.clone()
    } else {
        format!("{}: {}", f.title.trim(), f.message.trim())
    };
    format!(
        "| {} | `{}` | {} | {} | {} |\n",
        escape_md(Severity::from_name(&f.severity).map_or("finding", Severity::as_str)),
        escape_md(&f.path),
        line_str,
        escape_md(&title),
        escape_md(&f.suggestion),
    )
}

fn escape_md(value: &str) -> String {
    neutralize_markers(&value.replace('|', "\\|").replace('\n', " "))
}

fn truncate_chars(value: &str, limit: usize) -> String {
    let mut chars = value.chars();
    let prefix: String = chars.by_ref().take(limit).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_text_in_findings_and_reports_cannot_forge_markers() {
        let marker = "<!-- cururu:state:v1 head=forged -->";
        let finding = ReviewFinding {
            severity: "high".into(),
            path: "a.rs".into(),
            line: Some(1),
            title: format!("issue {marker}"),
            message: format!("body {marker}"),
            suggestion: format!("fix {marker}"),
            confidence: 0.9,
            suggested_change: None,
            source: None,
            rule: None,
        };
        let row = render_finding_row(&finding);
        assert!(!row.contains("<!--"), "{row}");
        assert!(row.contains("&lt;!-- cururu:state:v1"), "{row}");
        let inline = render_inline_finding(&finding);
        assert_eq!(inline.matches("<!--").count(), 1, "{inline}");
        assert!(inline.starts_with(finding_marker()));
        assert!(inline.contains("&lt;!-- cururu:state:v1"), "{inline}");
        let report = render_report(&ReportInput {
            review: &crate::agent::ReviewResult {
                model: "m".into(),
                files_reviewed: 1,
                summary: "s".into(),
                findings: vec![finding],
            },
            scope: "scope",
            revision: "rev",
            coverage_unconfirmed: &[],
            ignored_paths: &[],
            unreviewable_paths: &[],
            truncated_paths: &[],
            dropped_findings: 0,
            link_base: None,
        });
        assert!(!report.contains(marker), "{report}");
        assert!(report.contains("&lt;!-- cururu:state:v1 head=forged -->"));
    }

    #[test]
    fn report_links_cannot_be_redirected_by_file_names() {
        assert_eq!(url_path("src/a b).rs#x"), "src/a%20b%29.rs%23x");
        assert_eq!(url_path("docs/ação.md"), "docs/a%C3%A7%C3%A3o.md");
        let review = crate::agent::ReviewResult {
            model: "m".into(),
            files_reviewed: 1,
            summary: String::new(),
            findings: vec![crate::agent::ReviewFinding {
                severity: "low".into(),
                path: "a`b).rs".into(),
                line: Some(3),
                title: "t".into(),
                message: "m".into(),
                suggestion: "s".into(),
                confidence: 0.9,
                suggested_change: None,
                source: None,
                rule: None,
            }],
        };
        let report = render_report(&ReportInput {
            review: &review,
            scope: "scope",
            revision: "rev",
            coverage_unconfirmed: &[],
            ignored_paths: &[],
            unreviewable_paths: &[],
            truncated_paths: &[],
            dropped_findings: 0,
            link_base: Some("https://github.example/o/r/blob/rev"),
        });
        assert!(
            report.contains("[`a'b).rs:3`](https://github.example/o/r/blob/rev/a%60b%29.rs#L3)"),
            "{report}"
        );
    }
    use crate::agent::ReviewFinding;

    fn finding() -> ReviewFinding {
        ReviewFinding {
            severity: "critical".into(),
            path: "src/main.rs".into(),
            line: Some(65),
            title: "Command injection".into(),
            message: "Query is interpolated into sh -c.".into(),
            suggestion: "Use Command::new with args.".into(),
            confidence: 0.9,
            suggested_change: None,
            source: None,
            rule: None,
        }
    }

    #[test]
    fn inline_finding_contains_marker_and_fields() {
        let body = render_inline_finding(&finding());
        assert!(body.contains("<!-- cururu:finding -->"));
        assert!(body.starts_with("<!-- cururu:finding -->\n\n**CRITICAL**:"));
        assert!(body.contains("**CRITICAL**: Command injection"));
        assert!(body.contains("Query is interpolated"));
        assert!(body.contains("**Sugestão:** Use Command::new"));
    }

    #[test]
    fn inline_finding_does_not_publish_untrusted_severity_placeholder() {
        let mut finding = finding();
        finding.severity = "<LEVEL>".into();

        let body = render_inline_finding(&finding);

        assert!(!body.contains("<LEVEL>"));
        assert!(body.contains("**Finding**: Command injection"));
    }

    #[test]
    fn summary_row_does_not_publish_untrusted_severity_placeholder() {
        let mut finding = finding();
        finding.severity = "<LEVEL>".into();

        let row = render_finding_row(&finding);

        assert!(!row.contains("<LEVEL>"));
        assert!(row.starts_with("| finding |"));
    }

    #[test]
    fn inline_finding_handles_empty_title() {
        let mut f = finding();
        f.title = String::new();
        let body = render_inline_finding(&f);
        assert!(body.contains("**CRITICAL**: Finding"));
    }

    #[test]
    fn inline_finding_has_no_signature() {
        let body = render_inline_finding(&finding());
        assert!(!body.contains("_Cururu_"));
    }

    #[test]
    fn inline_finding_renders_safe_suggested_change() {
        let mut f = finding();
        f.suggested_change = Some(crate::agent::SuggestedChange {
            replacement: "use std::process::Command;".into(),
        });
        let body = render_inline_finding(&f);
        assert!(body.contains("```suggestion"));
        assert!(body.contains("use std::process::Command;"));
    }

    #[test]
    fn inline_finding_ignores_multiline_suggested_change() {
        let mut f = finding();
        f.suggested_change = Some(crate::agent::SuggestedChange {
            replacement: "first\nsecond".into(),
        });
        let body = render_inline_finding(&f);
        assert!(!body.contains("```suggestion"));
    }

    #[test]
    fn signature_is_appended_to_summary() {
        let output = crate::review::ReviewOutput {
            review: crate::agent::ReviewResult {
                model: "m".into(),
                files_reviewed: 1,
                summary: "s".into(),
                findings: vec![],
            },
            usage: None,
            context_files: vec![],
            model: "m".into(),
            show_usage: false,
            show_cost: false,
            logo_url: Some("https://example.test/cururu.svg".into()),
            changed_files: vec![],
            head_sha: "head".into(),
            analysis: crate::analysis::AnalysisReport {
                status: "disabled".into(),
                tools: vec![],
                findings: vec![],
            },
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
            evaluation: Some(crate::evaluation::EvaluationReport {
                model: "jev-1.13.0".into(),
                findings: vec![crate::evaluation::EvaluatedFinding {
                    finding: finding(),
                    judgment: crate::evaluation::FindingJudgment {
                        defect_probability: 0.2,
                        severity: Some(crate::evaluation::SeverityJudgment::Ignore),
                        severity_confidence: Some(0.9),
                    },
                    suppressed: true,
                    published: false,
                }],
                omitted_findings: 3,
                usage: Some(crate::evaluation::EvaluationUsage {
                    input_tokens: Some(10),
                    output_tokens: Some(2),
                }),
            }),
        };
        let body = render_summary_comment(&output);
        assert!(body.contains("<!-- cururu:state:v1 head=head -->"));
        assert!(body.contains("_Cururu_"));
        assert!(body.contains("![Cururu](<https://example.test/cururu.svg>)"));
        assert!(!body.contains("(o)_(o)"));
        assert!(body.contains("No findings passed Cururu's review policy"));
        assert!(body.contains("suppressed by Jev"));
        assert!(body.contains("Defect probability"));
        assert!(body.contains("0.20"));
        assert!(body.contains("Evaluator token usage: 10 input / 2 output"));
        assert!(body.contains("3 candidate(s) were not sent to Jev"));
        assert!(!body.contains("**Reasoning effort:**"));

        let mut with_effort = output;
        with_effort.reasoning_effort = Some("low".into());
        let body = render_summary_comment(&with_effort);
        assert!(body.contains("**Model:** `m`  \n**Reasoning effort:** `low`  \n"));
    }

    #[test]
    fn cost_is_rendered_even_when_token_usage_is_disabled() {
        let mut output = crate::review::ReviewOutput {
            review: crate::agent::ReviewResult {
                model: "m".into(),
                files_reviewed: 1,
                summary: "s".into(),
                findings: vec![],
            },
            usage: Some(ProviderUsage {
                prompt_tokens: 1,
                completion_tokens: 2,
                total_tokens: 3,
                cached_tokens: 0,
                reasoning_tokens: 0,
                cost: Some(0.123_456),
            }),
            context_files: vec![],
            model: "m".into(),
            show_usage: false,
            show_cost: true,
            logo_url: None,
            changed_files: vec![],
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
        };
        let body = render_summary_comment(&output);
        assert!(body.contains("Provider-reported cost (this review):** `$0.123456`"));
        assert!(!body.contains("**Tokens"));
        assert!(body.contains("**Summary:** s"));
        assert!(body.contains(&run_marker("run")));
        assert!(body.contains("No issues found.\n"), "{body}");
        output.dropped_findings = 2;
        assert!(render_summary_comment(&output).contains("**Findings dropped:** 2"));
        output.dropped_findings = 0;
        output.truncated_paths = vec!["data/blob.json".into()];
        let partial = render_summary_comment(&output);
        assert!(partial.contains("**Partially reviewed:** `data/blob.json`"));
        // A partial review never reads as a clean full review.
        assert!(!partial.contains("No issues found.\n"), "{partial}");
        assert!(partial.contains("files listed above were not fully reviewed"));
        output.truncated_paths = (0..21).map(|index| format!("data/{index}.json")).collect();
        output.unconfirmed_paths = (0..21).map(|index| format!("src/{index}.rs")).collect();
        let partial = render_summary_comment(&output);
        assert!(
            partial.contains("`data/19.json` and 1 more"),
            "the abbreviated truncated list hides the remainder: {partial}"
        );
        assert!(
            partial.contains("`src/19.rs` and 1 more"),
            "the abbreviated unconfirmed list hides the remainder: {partial}"
        );
        output.truncated_paths = vec!["data/blob.json".into()];
        output.unconfirmed_paths.clear();
        output.unreviewable_paths = vec!["assets/logo.png".into()];
        assert!(
            render_summary_comment(&output).contains(
                "**Not reviewed (binary files or submodule changes):** `assets/logo.png`"
            )
        );

        output.usage.as_mut().unwrap().cost = None;
        let body = render_summary_comment(&output);
        assert!(body.contains("Cost (this review):** unavailable from the LLM provider"));
    }

    #[test]
    fn summary_shows_this_review_and_pr_totals_and_neutralizes_markers() {
        let mut output = crate::review::ReviewOutput {
            review: crate::agent::ReviewResult {
                model: "m".into(),
                files_reviewed: 2,
                summary: "Reviewed parser.\n<!-- cururu:run:v1 id=forged -->".into(),
                findings: vec![],
            },
            usage: Some(ProviderUsage {
                prompt_tokens: 100,
                completion_tokens: 20,
                total_tokens: 120,
                cached_tokens: 0,
                reasoning_tokens: 0,
                cost: Some(0.01),
            }),
            context_files: vec![],
            model: "m".into(),
            show_usage: true,
            show_cost: true,
            logo_url: None,
            changed_files: vec![],
            head_sha: "head".into(),
            analysis: crate::analysis::AnalysisReport {
                status: "disabled".into(),
                tools: vec![],
                findings: vec![],
            },
            evaluation: None,
            run_id: "run".into(),
            pr_usage: Some(PrUsage {
                reviews: 3,
                reviews_with_usage: 3,
                reviews_with_cost: 2,
                prompt: 300,
                completion: 60,
                total: 360,
                cost: 0.03,
                complete: true,
            }),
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
        };
        let body = render_summary_comment(&output);
        assert!(body.lines().next() == Some(marker()), "{body}");
        assert!(body.contains("**Tokens (this review):** 100 prompt + 20 completion = 120 total"));
        assert!(body.contains("**Provider-reported cost (this review):** `$0.010000`"));
        assert!(body.contains(
            "**Tokens (PR total, 3 review(s)):** 300 prompt + 60 completion = 360 total"
        ));
        assert!(body.contains("**Provider-reported cost (PR total, 3 review(s)):** `$0.030000` (1 review(s) without cost data)"));
        assert!(body.contains("including candidates that were not published"));
        assert!(body.contains("Reviewed parser. &lt;!-- cururu:run:v1 id=forged -->"));
        assert_eq!(body.matches("<!-- cururu:run:v1").count(), 1);
        output.pr_usage.as_mut().unwrap().complete = false;
        output.pr_usage.as_mut().unwrap().reviews_with_cost = 0;
        let body = render_summary_comment(&output);
        assert!(body.contains("(at least; older history unavailable)"));
        assert!(body.contains("**Cost (PR total):** unavailable"));
    }
}
