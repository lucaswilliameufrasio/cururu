//! Actionable messages for provider requests that a retry will not fix.
//!
//! A bare "HTTP 402" reads like an incompatible model when the usual cause is
//! an account without credit or a key that reached its spending limit. The
//! message names the likely cause and the setting to change, and adds the
//! provider's structured error code. The provider's free-text message is not
//! repeated by default: it can name internal hosts or keys, and the error
//! text reaches logs and check runs that others can read. A local diagnosis
//! can opt in with [`show_provider_text`].

use std::sync::atomic::{AtomicBool, Ordering};

/// Error bodies are short JSON; anything larger is cut, not parsed.
const MAX_ERROR_BODY_BYTES: usize = 16 * 1024;
/// Error types and codes that OpenAI-compatible APIs and Anthropic document.
/// They are public names; anything else in a `type` or `code` field (a
/// custom endpoint's own value, which could name an internal system) is
/// dropped.
const KNOWN_ERROR_CODES: &[&str] = &[
    "api_error",
    "authentication_error",
    "billing_error",
    "billing_hard_limit_reached",
    "context_length_exceeded",
    "insufficient_quota",
    "invalid_api_key",
    "invalid_request_error",
    "invalid_value",
    "model_not_found",
    "not_found_error",
    "overloaded_error",
    "permission_error",
    "rate_limit_error",
    "rate_limit_exceeded",
    "request_too_large",
    "server_error",
    "string_above_max_length",
    "unsupported_parameter",
    "unsupported_value",
];
/// With [`show_provider_text`], the provider's text is kept up to this many
/// characters.
const MAX_TEXT_CHARS: usize = 1000;

static SHOW_PROVIDER_TEXT: AtomicBool = AtomicBool::new(false);

/// Also repeat the provider's own error text in rejected-request errors.
///
/// The text is kept on one line, bounded, with key-shaped words replaced.
/// Only for runs whose errors stay on the user's terminal: the text can name
/// internal hosts or repositories.
pub fn show_provider_text(show: bool) {
    SHOW_PROVIDER_TEXT.store(show, Ordering::Relaxed);
}

/// Reads a rejected response (a 4xx other than 429) and builds its error.
pub async fn rejected_request_error(
    prefix: &str,
    model: &str,
    max_output_tokens: u32,
    mut response: reqwest::Response,
) -> anyhow::Error {
    let status = response.status().as_u16();
    let mut body = Vec::new();
    while body.len() < MAX_ERROR_BODY_BYTES {
        match response.chunk().await {
            Ok(Some(part)) => {
                let room = MAX_ERROR_BODY_BYTES - body.len();
                body.extend_from_slice(&part[..part.len().min(room)]);
            }
            Ok(None) | Err(_) => break,
        }
    }
    let mut message = rejected_request_message(prefix, status, model, max_output_tokens, &body);
    if SHOW_PROVIDER_TEXT.load(Ordering::Relaxed) {
        message.push_str(&provider_text_suffix(&body));
    }
    anyhow::anyhow!(message)
}

/// Builds the message for a rejected request from its status and body.
#[must_use]
pub fn rejected_request_message(
    prefix: &str,
    status: u16,
    model: &str,
    max_output_tokens: u32,
    body: &[u8],
) -> String {
    let mut message = format!("{prefix} (HTTP {status})");
    if let Some(hint) = status_hint(status, model, max_output_tokens) {
        message.push_str(": ");
        message.push_str(&hint);
    }
    let codes = provider_error_codes(body);
    if !codes.is_empty() {
        message.push_str(" Provider error: `");
        message.push_str(&codes.join("` / `"));
        message.push_str("`.");
    }
    message
}

fn status_hint(status: u16, model: &str, max_output_tokens: u32) -> Option<String> {
    Some(match status {
        400 => format!(
            "the provider refused the request for model `{model}`. Check that `provider.model` \
             supports JSON output and that `provider.max_output_tokens` ({max_output_tokens}) \
             is within the model's limit."
        ),
        401 => "the API key was not accepted. Check `LLM_API_KEY` (the `llm_api_key` input or \
                secret) and that it belongs to the configured provider."
            .to_string(),
        402 => format!(
            "the provider account has no credit for this request. Add credit, or lower \
             `provider.max_output_tokens` ({max_output_tokens}): providers such as OpenRouter \
             reserve credit for the whole output budget before the call."
        ),
        403 => format!(
            "the API key may not make this request. On OpenRouter this usually means the key \
             reached its spending limit (raise the limit or add credit); it can also mean the \
             key has no access to model `{model}`."
        ),
        404 => format!(
            "model `{model}` or the endpoint was not found. Check `provider.model` (or \
             `LLM_MODEL`) and `provider.base_url`."
        ),
        413 => "the request is too large for the provider. Lower `review.chunk_bytes` or \
                `review.max_diff_bytes`."
            .to_string(),
        _ => return None,
    })
}

/// The provider's structured error identifiers (`error.type`, `error.code`,
/// or their top-level forms), such as `invalid_request_error` or
/// `context_length_exceeded`.
///
/// The provider's free-text message is never repeated: it can name internal
/// hosts, addresses, repositories or keys in shapes no filter can list. Only
/// values in [`KNOWN_ERROR_CODES`] are kept.
fn provider_error_codes(body: &[u8]) -> Vec<String> {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) else {
        return Vec::new();
    };
    let mut codes: Vec<String> = Vec::new();
    for pointer in ["/error/type", "/error/code", "/type", "/code"] {
        let Some(code) = value.pointer(pointer).and_then(serde_json::Value::as_str) else {
            continue;
        };
        if KNOWN_ERROR_CODES.contains(&code) && !codes.iter().any(|known| known == code) {
            codes.push(code.to_owned());
        }
    }
    codes
}

/// The provider's `error.message` (or top-level `message` or string `error`)
/// for a local diagnosis: one line, bounded, with key-shaped words replaced.
fn provider_text_suffix(body: &[u8]) -> String {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) else {
        return String::new();
    };
    let Some(text) = value
        .pointer("/error/message")
        .or_else(|| value.get("message"))
        .or_else(|| value.get("error"))
        .and_then(serde_json::Value::as_str)
    else {
        return String::new();
    };
    let text = redact_words(text);
    let mut text: String = text
        .chars()
        .filter(|c| !c.is_control())
        .map(|c| if c == '"' { '\'' } else { c })
        .collect();
    if text.is_empty() {
        return String::new();
    }
    if text.chars().count() > MAX_TEXT_CHARS {
        text = text.chars().take(MAX_TEXT_CHARS).collect();
        text.push('…');
    }
    format!(" Provider message: \"{text}\"")
}

/// `text` with whitespace collapsed and key-shaped words replaced by
/// `[redacted]`: the sanitization applied to any provider text Cururu repeats.
#[must_use]
pub fn redact_words(text: &str) -> String {
    text.split_whitespace()
        .map(|word| {
            let bare = word.trim_matches(|c: char| !c.is_alphanumeric());
            if looks_like_credential(&bare.to_ascii_lowercase().replace('-', "_")) {
                "[redacted]"
            } else {
                word
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Safe, bounded one-line provider text for opted-in local runs.
#[must_use]
pub fn sanitize_provider_text(text: &str, max_chars: usize) -> String {
    let redacted = redact_words(text);
    let clean: String = redacted
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let mut out: String = clean.trim().chars().take(max_chars).collect();
    if clean.trim().chars().count() > max_chars {
        out.push('…');
    }
    out
}

/// Message and code fields of a provider error object, if it has one.
pub(crate) fn provider_error_value_fields(
    error: &serde_json::Value,
) -> (Option<&str>, Option<&str>) {
    match error {
        serde_json::Value::String(message) => (Some(message.as_str()), None),
        serde_json::Value::Object(fields) => (
            fields.get("message").and_then(serde_json::Value::as_str),
            fields.get("code").and_then(serde_json::Value::as_str),
        ),
        _ => (None, None),
    }
}

/// Only documented public error codes from an already-parsed provider error.
#[must_use]
pub fn known_error_code(error: &serde_json::Value) -> Option<&'static str> {
    let (message, code) = provider_error_value_fields(error);
    let _ = message;
    let code = code?;
    KNOWN_ERROR_CODES
        .iter()
        .find(|known| **known == code)
        .copied()
}

/// Whether a local run opted in to repeating provider text.
pub(crate) fn provider_text_shown() -> bool {
    SHOW_PROVIDER_TEXT.load(Ordering::Relaxed)
}

/// A word (lowercase, `-` read as `_`) shaped like a key: a known key prefix,
/// or a part of 16 or more characters mixing letters and digits.
fn looks_like_credential(code: &str) -> bool {
    ["sk_", "pk_", "key_", "bearer"]
        .iter()
        .any(|prefix| code.starts_with(prefix) && code.len() > 8)
        || code.split('_').any(|part| {
            part.len() >= 16
                && part.chars().any(|c| c.is_ascii_digit())
                && part.chars().any(|c| c.is_ascii_alphabetic())
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_error_values_keep_only_known_codes_and_sanitize_text() {
        let value = serde_json::json!({"message": "failed sk_test_0123456789abcdef\ninternal host", "code": "rate_limit_exceeded"});
        assert_eq!(known_error_code(&value), Some("rate_limit_exceeded"));
        let other = serde_json::json!({"message": "x", "code": "internal_secret_code"});
        assert_eq!(known_error_code(&other), None);
        let text = sanitize_provider_text("key sk_test_0123456789abcdef\nnext line", 400);
        assert!(!text.contains("sk_test_0123456789abcdef"), "{text}");
        assert!(!text.contains('\n'), "{text}");
    }

    #[test]
    fn credit_error_names_the_cause_and_the_setting() {
        let body = br#"{"error":{"message":"Insufficient credits. Add more using https://openrouter.ai/settings/credits","code":402}}"#;
        let message = rejected_request_message("LLM API rejected request", 402, "x/y", 8000, body);
        assert!(message.starts_with("LLM API rejected request (HTTP 402): "));
        assert!(message.contains("no credit"));
        assert!(message.contains("`provider.max_output_tokens` (8000)"));
        assert!(!message.contains("openrouter.ai"), "{message}");
        assert!(!message.contains("Provider error"), "{message}");
    }

    #[test]
    fn structured_codes_are_reported_once() {
        let body = br#"{"error":{"message":"This model's maximum context length is 128000 tokens.","type":"invalid_request_error","code":"context_length_exceeded"}}"#;
        let message = rejected_request_message("p", 400, "m", 1, body);
        assert!(
            message
                .ends_with(" Provider error: `invalid_request_error` / `context_length_exceeded`."),
            "{message}"
        );
        assert!(!message.contains("128000"), "{message}");
        let body = br#"{"type":"error","error":{"type":"invalid_request_error","message":"x"}}"#;
        let message = rejected_request_message("p", 400, "m", 1, body);
        assert!(
            message.ends_with(" Provider error: `invalid_request_error`."),
            "{message}"
        );
    }

    #[test]
    fn the_free_text_message_is_never_repeated() {
        let body = br#"{"error":{"message":"Incorrect API key sk-proj-abcdefghijklmnop1234 for https://llm.internal.example/v1, proxy llm.internal.example/acme/repo, backend 10.0.0.1:8080 and [fd00::1]:9000","type":"authentication_error"}}"#;
        let message = rejected_request_message("LLM API rejected request", 401, "x/y", 8000, body);
        assert!(message.contains("LLM_API_KEY"));
        assert!(
            message.ends_with(" Provider error: `authentication_error`."),
            "{message}"
        );
        for leaked in [
            "abcdefghijklmnop1234",
            "internal.example",
            "acme",
            "10.0.0.1",
            "fd00",
        ] {
            assert!(!message.contains(leaked), "{message}");
        }
    }

    #[test]
    fn only_known_codes_are_reported() {
        for code in [
            "acme_internal_proxy",
            "llm.internal.example",
            "10.0.0.1:8080",
            "https://example.test",
            "sk_live_abcdefghijklmnop1234",
            "error",
            "",
        ] {
            let body = serde_json::json!({"error": {"type": code, "code": code}}).to_string();
            assert_eq!(
                rejected_request_message("p", 418, "m", 1, body.as_bytes()),
                "p (HTTP 418)",
                "{code}"
            );
        }
        assert!(
            KNOWN_ERROR_CODES
                .iter()
                .all(|code| code.chars().all(|c| c.is_ascii_lowercase() || c == '_')),
            "codes are plain identifiers"
        );
    }

    #[test]
    fn local_diagnosis_text_is_one_bounded_line_without_keys() {
        let body = br#"{"error":{"message":"Model x/y does not support\nresponse_format. Key sk-proj-abcdefghijklmnop1234 \"bad\"","type":"invalid_request_error"}}"#;
        let suffix = provider_text_suffix(body);
        assert_eq!(
            suffix,
            " Provider message: \"Model x/y does not support response_format. Key [redacted] 'bad'\""
        );
        let body = br#"{"message":"Key 9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08 was revoked"}"#;
        assert_eq!(
            provider_text_suffix(body),
            " Provider message: \"Key [redacted] was revoked\""
        );
        let long = format!(r#"{{"message":"{}"}}"#, "word ".repeat(400));
        let suffix = provider_text_suffix(long.as_bytes());
        assert!(suffix.ends_with("…\""), "{suffix}");
        assert_eq!(provider_text_suffix(b"<html>teapot</html>"), "");
        assert_eq!(provider_text_suffix(br#"{"error":{"code":500}}"#), "");
    }

    #[test]
    fn bodies_without_codes_add_nothing() {
        assert_eq!(
            rejected_request_message("p", 418, "m", 1, b"<html>teapot</html>"),
            "p (HTTP 418)"
        );
        assert_eq!(
            rejected_request_message("p", 418, "m", 1, br#"{"error":{"message":"x","code":418}}"#),
            "p (HTTP 418)"
        );
    }
}
