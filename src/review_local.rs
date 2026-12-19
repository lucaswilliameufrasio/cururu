//! Local review orchestrated by an external CLI runner (`opencode run`):
//! prepare the snapshot, send each chunk, parse the JSON result, validate and
//! assemble it, and publish nothing.
#![allow(clippy::large_futures)]

use std::io::Write as _;
use std::time::Duration;

use anyhow::Context as _;
use cururu_core::{DiffChunk, ReviewResult};
use serde_json::Value;
use tokio::io::AsyncReadExt as _;

use crate::config::AppConfig;
use crate::review_input::{ChunkReview, PreparedReview};

/// Runner accepted by `cururu review-local`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Runner {
    Opencode,
}

impl Runner {
    const fn executable(self) -> &'static str {
        match self {
            Self::Opencode => "opencode",
        }
    }
}

const RUNNER_TIMEOUT: Duration = Duration::from_mins(10);
/// Largest runner stdout accepted, matching the review response bound.
const MAX_RUNNER_OUTPUT_BYTES: usize = 1_048_576;
/// Largest runner stderr kept for error messages.
const MAX_RUNNER_STDERR_BYTES: usize = 64 * 1024;

/// The prompt sent to the runner for one chunk: Cururu's review instructions,
/// the chunk's files and its diff text, and the strict JSON reply contract.
#[must_use]
pub fn chunk_prompt(prepared: &PreparedReview, chunk: &DiffChunk) -> String {
    format!(
        "{instructions}\n\n\
Responda somente com um objeto JSON válido (sem texto fora do JSON, sem cercas de código) no formato:\n\
{{\"model\":\"<id do modelo>\",\"files_reviewed\":{files},\"summary\":\"<resumo>\",\"findings\":[{{\"severity\":\"critical|high|medium|low\",\"path\":\"<um dos arquivos do chunk>\",\"line\":<linha do arquivo ou null>,\"title\":\"<título>\",\"message\":\"<explicação>\",\"suggestion\":\"<sugestão>\",\"confidence\":0.0,\"suggested_change\":null}}]}}\n\n\
Arquivos do chunk: {paths}\n\n\
Diff do chunk:\n```diff\n{text}\n```",
        instructions = prepared.review_instructions,
        files = chunk.files.len(),
        paths = serde_json::to_string(&chunk.files).unwrap_or_else(|_| "[]".into()),
        text = chunk.text,
    )
}

/// Run every chunk through `program run -m <model> --auto` and assemble the
/// validated result. `program` is normally `opencode`; tests inject a fake.
pub async fn review_with_program(
    prepared: &PreparedReview,
    model: &str,
    program: &str,
) -> anyhow::Result<ReviewResult> {
    crate::review_input::ensure_reviewable(prepared)?;
    let mut reviews = Vec::with_capacity(prepared.chunks.len());
    for chunk in &prepared.chunks {
        let prompt = chunk_prompt(prepared, chunk);
        let output = run_program(program, model, &prompt)
            .await
            .with_context(|| format!("runner `{program}` failed on chunk {}", chunk.index))?;
        let mut review =
            parse_runner_response(&output).with_context(|| format!("chunk {}", chunk.index))?;
        // The requested model is authoritative, even if the runner's JSON
        // omitted or changed it.
        model.clone_into(&mut review.model);
        crate::review_input::validate_chunk_review(prepared, chunk, &review)
            .with_context(|| format!("chunk {}", chunk.index))?;
        reviews.push(ChunkReview {
            chunk_index: chunk.index,
            review,
        });
    }
    crate::review_input::assemble_review(prepared, &prepared.snapshot_sha256, reviews)
}

async fn run_program(program: &str, model: &str, prompt: &str) -> anyhow::Result<String> {
    // The prompt contains source code and can exceed argv limits: keep it in
    // a private temporary file, never in the process command line.
    let mut prompt_file = tempfile::Builder::new()
        .prefix("cururu-review-")
        .suffix(".md")
        .tempfile()
        .context("failed to create the private prompt file")?;
    prompt_file
        .write_all(prompt.as_bytes())
        .context("failed to write the private prompt file")?;
    prompt_file
        .flush()
        .context("failed to flush the private prompt file")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ =
            std::fs::set_permissions(prompt_file.path(), std::fs::Permissions::from_mode(0o600));
    }
    let mut child = tokio::process::Command::new(program)
        .args(["run", "-m", model, "--auto", "--file"])
        .arg(prompt_file.path())
        .arg("Siga as instruções no arquivo anexado e responda somente com o objeto JSON de revisão.")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("failed to start `{program}`"))?;
    let mut stdout = child.stdout.take().context("runner stdout unavailable")?;
    let mut stderr = child.stderr.take().context("runner stderr unavailable")?;
    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut out_eof = false;
    let mut err_eof = false;
    let mut out_buf = [0u8; 8192];
    let mut err_buf = [0u8; 8192];
    let deadline = tokio::time::sleep(RUNNER_TIMEOUT);
    tokio::pin!(deadline);
    while !(out_eof && err_eof) {
        tokio::select! {
            () = &mut deadline => {
                let _ = child.kill().await;
                anyhow::bail!("`{program}` timed out after 10 minutes");
            }
            read = stdout.read(&mut out_buf), if !out_eof => {
                let count = read.context("failed to read runner output")?;
                if count == 0 {
                    out_eof = true;
                } else {
                    if out.len().saturating_add(count) > MAX_RUNNER_OUTPUT_BYTES {
                        let _ = child.kill().await;
                        anyhow::bail!(
                            "`{program}` output exceeds {MAX_RUNNER_OUTPUT_BYTES} bytes; nothing was published"
                        );
                    }
                    out.extend_from_slice(&out_buf[..count]);
                }
            }
            read = stderr.read(&mut err_buf), if !err_eof => {
                let count = read.context("failed to read runner error output")?;
                if count == 0 {
                    err_eof = true;
                } else if err.len() < MAX_RUNNER_STDERR_BYTES {
                    let room = MAX_RUNNER_STDERR_BYTES - err.len();
                    err.extend_from_slice(&err_buf[..count.min(room)]);
                }
            }
        }
    }
    let status = tokio::select! {
        () = &mut deadline => {
            let _ = child.kill().await;
            anyhow::bail!("`{program}` timed out after 10 minutes");
        }
        status = child.wait() => status.context("failed to wait for runner")?,
    };
    drop(prompt_file);
    anyhow::ensure!(
        status.success(),
        "`{program}` exited with {status}: {}",
        safe_stderr(&err)
    );
    String::from_utf8(out).context("runner output is not UTF-8")
}

fn safe_stderr(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let text = text.trim();
    if text.is_empty() {
        return "no error output".into();
    }
    let bounded: String = text.chars().take(400).collect();
    format!(
        "{bounded}{}",
        if text.chars().count() > 400 {
            "…"
        } else {
            ""
        }
    )
}

/// Extract the review JSON from a runner transcript: the whole output, a
/// fenced JSON block, or the last balanced JSON object that matches the
/// review shape. Fails clearly when it is malformed or cut off.
pub fn parse_runner_response(output: &str) -> anyhow::Result<ReviewResult> {
    let cleaned = strip_ansi(output);
    let trimmed = cleaned.trim();
    // An object without "model" still names the model through the CLI option,
    // so fill it in before strict deserialization.
    let parse = |candidate: &str| -> Option<ReviewResult> {
        let mut value: Value = serde_json::from_str(candidate).ok()?;
        if let Some(object) = value.as_object_mut() {
            object
                .entry("model")
                .or_insert_with(|| Value::String(String::new()));
        }
        serde_json::from_value(value).ok()
    };
    if let Some(review) = parse(trimmed) {
        return Ok(review);
    }
    // JSON embedded in prose or a ```json fence: choose the last complete
    // object that deserializes as a review, so an earlier draft or quoted
    // object does not win over the final answer.
    let bytes = trimmed.as_bytes();
    let mut start = 0;
    let mut last = None;
    while let Some(offset) = trimmed[start..].find('{') {
        let begin = start + offset;
        if let Some(end) = matching_brace(bytes, begin)
            && let Some(review) = parse(&trimmed[begin..=end])
        {
            last = Some(review);
        }
        start = begin + 1;
    }
    if let Some(review) = last {
        return Ok(review);
    }
    let cut =
        trimmed.contains('{') && matching_brace(bytes, trimmed.find('{').unwrap_or(0)).is_none();
    anyhow::bail!(
        "runner output has {} (expected a complete JSON review object); nothing was published",
        if cut {
            "truncated JSON"
        } else {
            "malformed or missing review JSON"
        }
    )
}

fn matching_brace(bytes: &[u8], begin: usize) -> Option<usize> {
    if bytes.get(begin) != Some(&b'{') {
        return None;
    }
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (index, byte) in bytes.iter().enumerate().skip(begin) {
        if in_string {
            if escaped {
                escaped = false;
            } else if *byte == b'\\' {
                escaped = true;
            } else if *byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
    }
    None
}

fn strip_ansi(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if next.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            output.push(c);
        }
    }
    output
}

/// Prepare the local target, validate the chosen model against any
/// `[review.model_routing]`, run the chunks and print the assembled JSON.
pub async fn run_local(
    runner: Runner,
    model: &str,
    base: Option<&str>,
    head: Option<&str>,
) -> anyhow::Result<()> {
    anyhow::ensure!(!model.trim().is_empty(), "--model must not be empty");
    let (config, prepared) = prepare_for_local_review(base, head).await?;
    validate_selected_model(&config, &prepared, model)?;
    let result = review_with_program(&prepared, model, runner.executable()).await?;
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}

fn validate_selected_model(
    config: &AppConfig,
    prepared: &PreparedReview,
    model: &str,
) -> anyhow::Result<()> {
    if let Some(routing) = &config.review.model_routing {
        routing
            .choose(
                &config.configured_model,
                Some(model),
                &prepared.routing_input,
                crate::model_routing::review_decides(config),
            )
            .context("review.model_routing does not allow this model")?;
    }
    Ok(())
}

async fn prepare_for_local_review(
    base: Option<&str>,
    head: Option<&str>,
) -> anyhow::Result<(AppConfig, PreparedReview)> {
    let target = crate::ReviewTarget::Local(crate::LocalTarget {
        root: ".".into(),
        base: base.map(str::to_owned),
        head: head.map(str::to_owned),
    });
    crate::prepare_api_review(&target).await
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID: &str =
        r#"{"model":"reported/model","files_reviewed":1,"summary":"ok","findings":[]}"#;

    fn prepared() -> PreparedReview {
        let config = AppConfig::from_local_env().unwrap();
        crate::review_input::prepare(
            &config,
            "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-old\n+new\n",
            "head".into(),
            "local",
        )
        .unwrap()
    }

    #[test]
    fn parses_plain_fenced_and_prose_wrapped_json() {
        assert_eq!(
            parse_runner_response(VALID).unwrap().model,
            "reported/model"
        );
        assert_eq!(
            parse_runner_response(&format!("```json\n{VALID}\n```"))
                .unwrap()
                .model,
            "reported/model"
        );
        assert_eq!(
            parse_runner_response(&format!("Resultado:\n{VALID}\nFeito."))
                .unwrap()
                .model,
            "reported/model"
        );
        // A missing model field is filled by the CLI option later.
        let no_model = r#"{"files_reviewed":1,"summary":"ok","findings":[]}"#;
        assert_eq!(parse_runner_response(no_model).unwrap().model, "");
    }

    #[test]
    fn malformed_or_cut_json_fails_clearly() {
        for output in [
            "not json at all",
            r#"{"model":"x","findings":["#,
            "```json\n",
        ] {
            let error = parse_runner_response(output).unwrap_err().to_string();
            assert!(
                error.contains("malformed") || error.contains("truncated"),
                "{error}"
            );
            assert!(error.contains("nothing was published"), "{error}");
        }
    }

    #[test]
    fn final_review_json_wins_over_an_earlier_object() {
        let decoy = r#"{"files_reviewed":1,"summary":"draft","findings":[]}"#;
        let real = r#"{"model":"m","files_reviewed":1,"summary":"final","findings":[]}"#;
        let parsed =
            parse_runner_response(&format!("reasoning {decoy}\n```json\n{real}\n```")).unwrap();
        assert_eq!(parsed.summary, "final");
    }

    #[test]
    fn chunk_prompt_carries_instructions_and_diff() {
        let prepared = prepared();
        let prompt = chunk_prompt(&prepared, &prepared.chunks[0]);
        assert!(prompt.contains(prepared.review_instructions));
        assert!(prompt.contains("Diff do chunk"));
        assert!(prompt.contains("+new"));
        assert!(prompt.contains("\"files_reviewed\":1"));
    }

    #[tokio::test]
    async fn a_fake_opencode_preserves_the_requested_model() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("opencode");
        std::fs::write(
            &script,
            format!("#!/bin/sh\nprintf '%s' '```json\n{VALID}\n```'\n"),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let prepared = prepared();
        let result = review_with_program(
            &prepared,
            "opencode-go/deepseek-v4.1-flash",
            script.to_str().unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(result.model, "opencode-go/deepseek-v4.1-flash");
    }

    #[tokio::test]
    async fn prompt_is_passed_in_a_private_file_not_argv() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("opencode");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprev=''\nfound=0\nfor arg in \"$@\"; do\n  case \"$arg\" in *'Diff do chunk'*) echo 'prompt leaked in argv' >&2; exit 9;; esac\n  if [ \"$prev\" = '--file' ] && [ -r \"$arg\" ] && grep -q 'Diff do chunk' \"$arg\"; then found=1; fi\n  prev=\"$arg\"\ndone\n[ \"$found\" = 1 ] || exit 8\nprintf '%s' '```json\n{VALID}\n```'\n"
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let prepared = prepared();
        let result = review_with_program(&prepared, "m", script.to_str().unwrap())
            .await
            .unwrap();
        assert_eq!(result.model, "m");
    }

    #[tokio::test]
    async fn oversized_runner_output_is_rejected_and_killed() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("opencode");
        std::fs::write(
            &script,
            "#!/bin/sh\nhead -c 1200000 /dev/zero | tr '\\0' x\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let prepared = prepared();
        let error = review_with_program(&prepared, "m", script.to_str().unwrap())
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("exceeds 1048576 bytes"),
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn a_cut_runner_response_fails_without_assembling() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("opencode");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf '%s' '{\"model\":\"x\",\"findings\":['\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let prepared = prepared();
        let error = review_with_program(&prepared, "m", script.to_str().unwrap())
            .await
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("truncated JSON"), "{message}");
        assert!(message.contains("chunk 0"), "{message}");
    }
}
