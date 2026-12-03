//! Actionable messages for provider requests that a retry will not fix.
//!
//! A bare "HTTP 402" reads like an incompatible model when the usual cause is
//! an account without credit or a key that reached its spending limit. The
//! message names the likely cause and the setting to change, and quotes a
//! short, sanitized excerpt of the provider's own error message.

/// Error bodies are short JSON; anything larger is cut, not parsed.
const MAX_ERROR_BODY_BYTES: usize = 16 * 1024;
/// The provider's message is quoted up to this many characters.
const MAX_DETAIL_CHARS: usize = 240;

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
    anyhow::anyhow!(rejected_request_message(
        prefix,
        status,
        model,
        max_output_tokens,
        &body
    ))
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
    if let Some(detail) = provider_detail(body) {
        message.push_str(" Provider message: \"");
        message.push_str(&detail);
        message.push('"');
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

/// The provider's `error.message` (or top-level `message`), on one line,
/// without control characters, bounded, and with URLs (which can name
/// internal hosts or repositories) and anything that looks like a credential
/// replaced.
fn provider_detail(body: &[u8]) -> Option<String> {
    let value: serde_json::Value = serde_json::from_slice(body).ok()?;
    let text = value
        .pointer("/error/message")
        .or_else(|| value.get("message"))
        .or_else(|| value.get("error").filter(|error| error.is_string()))?
        .as_str()?;
    let cleaned = text
        .split_whitespace()
        .map(|word| {
            if looks_like_url(word) {
                "[url]"
            } else if looks_like_credential(word) {
                "[redacted]"
            } else {
                word
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    let cleaned: String = cleaned
        .chars()
        .filter(|c| !c.is_control())
        .map(|c| if c == '"' { '\'' } else { c })
        .collect();
    if cleaned.is_empty() {
        return None;
    }
    if cleaned.chars().count() > MAX_DETAIL_CHARS {
        let cut: String = cleaned.chars().take(MAX_DETAIL_CHARS).collect();
        return Some(format!("{cut}…"));
    }
    Some(cleaned)
}

/// A URL with a scheme, or a host name such as `llm.internal.example` or
/// `internal.example/acme/repo` (dot-separated labels ending in a label of
/// letters, so a model id like `gpt-6.1` is kept).
fn looks_like_url(word: &str) -> bool {
    if word.contains("://") || looks_like_ip_address(word) {
        return true;
    }
    let word = word.trim_matches(|c: char| !c.is_alphanumeric());
    let host = word.split(['/', ':', '?', '#']).next().unwrap_or_default();
    let labels: Vec<&str> = host.split('.').collect();
    labels.len() >= 2
        && labels.iter().all(|label| {
            !label.is_empty() && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
        && labels
            .last()
            .is_some_and(|tld| tld.len() >= 2 && tld.chars().all(|c| c.is_ascii_alphabetic()))
}

/// An IPv4 or IPv6 literal, with or without a port or brackets, such as
/// `10.0.0.1:8080`, `fd00::1` or `[fd00::1]:8080/v1`.
fn looks_like_ip_address(word: &str) -> bool {
    let word =
        word.trim_matches(|c: char| !(c.is_ascii_hexdigit() || matches!(c, '[' | ']' | ':')));
    let address = word.split(['/', '?', '#']).next().unwrap_or_default();
    if !address.chars().any(|c| c.is_ascii_hexdigit()) {
        return false;
    }
    address.parse::<std::net::IpAddr>().is_ok()
        || address.parse::<std::net::SocketAddr>().is_ok()
        || address
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::Ipv6Addr>()
            .is_ok()
}

fn looks_like_credential(word: &str) -> bool {
    let word = word.trim_matches(|c: char| !c.is_alphanumeric());
    let lower = word.to_ascii_lowercase();
    if ["sk-", "sk_", "pk-", "key-", "bearer"]
        .iter()
        .any(|prefix| lower.starts_with(prefix) && word.len() > 8)
    {
        return true;
    }
    word.len() >= 24
        && word.chars().any(|c| c.is_ascii_digit())
        && word.chars().any(|c| c.is_ascii_alphabetic())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credit_error_names_the_cause_and_the_setting() {
        let body = br#"{"error":{"message":"Insufficient credits. Add more using https://openrouter.ai/settings/credits","code":402}}"#;
        let message = rejected_request_message("LLM API rejected request", 402, "x/y", 8000, body);
        assert!(message.starts_with("LLM API rejected request (HTTP 402): "));
        assert!(message.contains("no credit"));
        assert!(message.contains("`provider.max_output_tokens` (8000)"));
        assert!(message.contains("Provider message: \"Insufficient credits."));
    }

    #[test]
    fn key_limit_error_names_the_spending_limit() {
        let body = br#"{"error":{"message":"Key limit exceeded (total limit)","code":403}}"#;
        let message = rejected_request_message("LLM API rejected request", 403, "x/y", 8000, body);
        assert!(message.contains("spending limit"));
        assert!(message.contains("Key limit exceeded"));
    }

    #[test]
    fn unauthorized_never_echoes_a_key() {
        let body = br#"{"error":{"message":"Incorrect API key provided: sk-proj-abcdefghijklmnop1234. You can find your API key at https://example.test."}}"#;
        let message = rejected_request_message("LLM API rejected request", 401, "x/y", 8000, body);
        assert!(message.contains("LLM_API_KEY"));
        assert!(!message.contains("abcdefghijklmnop1234"));
        assert!(message.contains("[redacted]"));
    }

    #[test]
    fn urls_in_the_provider_message_are_removed() {
        let body = br#"{"error":{"message":"Upstream https://llm.internal.example/v1 refused (see www.example.test/acme/private-repo)"}}"#;
        let message = rejected_request_message("p", 403, "m", 1, body);
        assert!(!message.contains("internal.example"), "{message}");
        assert!(!message.contains("private-repo"), "{message}");
        assert!(message.contains("Upstream [url] refused"), "{message}");
        let body = br#"{"error":{"message":"Proxy llm.internal.example/v1 for internal.example/acme/repo rejected openai/gpt-6.1-terra (gpt-6.1, retry in 2.5s)."}}"#;
        let message = rejected_request_message("p", 403, "m", 1, body);
        assert!(!message.contains("internal.example"), "{message}");
        assert!(!message.contains("acme"), "{message}");
        assert!(message.contains("openai/gpt-6.1-terra"), "{message}");
        assert!(
            message.contains("gpt-6.1,") && message.contains("2.5s"),
            "{message}"
        );
        let body = br#"{"error":{"message":"Backend 10.0.0.1:8080 and [fd00::1]:9000/v1 (fallback fd00::2, 192.168.1.20) timed out at 10:30:00."}}"#;
        let message = rejected_request_message("p", 403, "m", 1, body);
        for leaked in ["10.0.0.1", "fd00", "192.168"] {
            assert!(!message.contains(leaked), "{message}");
        }
        assert!(message.contains("10:30:00"), "{message}");
    }

    #[test]
    fn detail_is_one_bounded_line_and_optional() {
        let long = format!(r#"{{"message":"line one\nline two {}"}}"#, "x ".repeat(400));
        let message = rejected_request_message("p", 400, "m", 1, long.as_bytes());
        assert!(!message.contains('\n'));
        assert!(message.ends_with("…\""));
        assert_eq!(
            rejected_request_message("p", 418, "m", 1, b"<html>teapot</html>"),
            "p (HTTP 418)"
        );
    }
}
