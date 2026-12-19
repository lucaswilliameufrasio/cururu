//! Safe, bounded descriptions of a model response that could not be parsed.
//!
//! A bare "failed to parse LLM response" says nothing about whether the
//! answer was cut, empty, not JSON or missing a field. These descriptions
//! carry only metadata: sizes, the finish reason (from a known list), token
//! counts, the effective model id and the kind of failure with the JSON path
//! of the field involved. They never repeat the response text, which can
//! contain repository code, unless a local run opts in with
//! [`crate::provider_error::show_provider_text`]; even then only the start
//! and end are kept, on one line, with key-shaped words replaced.

/// Characters kept from each end of the response in an opted-in excerpt.
const EXCERPT_CHARS: usize = 160;

/// Finish reasons repeated as they are; anything else is reported as `other`.
const KNOWN_FINISH_REASONS: &[&str] = &[
    "stop",
    "length",
    "max_tokens",
    "content_filter",
    "tool_calls",
    "function_call",
    "end_turn",
    "error",
];

/// Why the response could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseFailureKind {
    /// Nothing, or only whitespace, was returned.
    Empty,
    /// The JSON ended early: the response was cut.
    Truncated,
    /// The text is not valid JSON (for example prose or a code fence).
    InvalidJson,
    /// Valid JSON without a required field.
    MissingField,
    /// Valid JSON with `null` where a value is required.
    NullField,
    /// Valid JSON with a field of another type.
    WrongFieldType,
}

impl ParseFailureKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Empty => "empty response",
            Self::Truncated => "truncated JSON",
            Self::InvalidJson => "invalid JSON",
            Self::MissingField => "missing field",
            Self::NullField => "null field",
            Self::WrongFieldType => "field of the wrong type",
        }
    }
}

/// A parse failure with only safe metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseFailure {
    pub kind: ParseFailureKind,
    /// JSON path of the field involved (`choices[0].message.content`), when
    /// the failure is about one field. Built from field names and indices.
    pub field: Option<String>,
    pub bytes: usize,
}

/// Parse `text` as `T`, describing a failure without repeating the text.
pub fn parse_json<T: serde::de::DeserializeOwned>(text: &[u8]) -> Result<T, ParseFailure> {
    let bytes = text.len();
    if text.iter().all(u8::is_ascii_whitespace) {
        return Err(ParseFailure {
            kind: ParseFailureKind::Empty,
            field: None,
            bytes,
        });
    }
    let mut deserializer = serde_json::Deserializer::from_slice(text);
    let result: Result<T, _> = serde_path_to_error::deserialize(&mut deserializer);
    if result.is_ok() && deserializer.end().is_err() {
        // Text after a complete JSON value.
        return Err(ParseFailure {
            kind: ParseFailureKind::InvalidJson,
            field: None,
            bytes,
        });
    }
    result.map_err(|error| {
        let path = safe_path(&error.path().to_string());
        let inner = error.into_inner();
        let kind = match inner.classify() {
            serde_json::error::Category::Eof => ParseFailureKind::Truncated,
            serde_json::error::Category::Syntax | serde_json::error::Category::Io => {
                ParseFailureKind::InvalidJson
            }
            serde_json::error::Category::Data => {
                // The messages of these two cases name only the field or the
                // type `null`, but the text is still not repeated.
                let message = inner.to_string();
                if message.starts_with("missing field") {
                    ParseFailureKind::MissingField
                } else if message.starts_with("invalid type: null") {
                    ParseFailureKind::NullField
                } else {
                    ParseFailureKind::WrongFieldType
                }
            }
        };
        let field = match kind {
            ParseFailureKind::MissingField => {
                let message = inner.to_string();
                let name = message
                    .split('`')
                    .nth(1)
                    .filter(|name| is_safe_name(name))
                    .map(str::to_owned);
                match (path, name) {
                    (Some(path), Some(name)) => Some(format!("{path}.{name}")),
                    (None, Some(name)) => Some(name),
                    (path, None) => path,
                }
            }
            ParseFailureKind::NullField | ParseFailureKind::WrongFieldType => path,
            _ => None,
        };
        ParseFailure { kind, field, bytes }
    })
}

/// A serde path reduced to field names and indices; anything else is dropped.
fn safe_path(path: &str) -> Option<String> {
    (path != "." && !path.is_empty() && path.len() <= 200 && is_safe_name(path))
        .then(|| path.to_owned())
}

fn is_safe_name(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_.[]-".contains(c))
}

/// The finish reason as reported, or `other` when it is not a known one.
#[must_use]
pub fn safe_finish_reason(reason: &str) -> &str {
    KNOWN_FINISH_REASONS
        .iter()
        .find(|known| **known == reason)
        .copied()
        .unwrap_or("other")
}

/// A model id as reported by the provider, or `None` when it does not look
/// like one (it is repeated in logs).
#[must_use]
pub fn safe_model(model: &str) -> Option<&str> {
    (!model.is_empty()
        && model.len() <= 120
        && model
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:@+".contains(c)))
    .then_some(model)
}

/// What could still be read from a response body that did not parse.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ResponseFacts {
    pub finish_reason: Option<String>,
    pub output_tokens: Option<u64>,
    pub model: Option<String>,
}

impl ResponseFacts {
    /// Read the facts from a chat completion body that is valid JSON but did
    /// not match the expected shape; nothing for a body that is not JSON.
    #[must_use]
    pub fn from_body(body: &[u8]) -> Self {
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) else {
            return Self::default();
        };
        Self {
            finish_reason: value
                .pointer("/choices/0/finish_reason")
                .and_then(serde_json::Value::as_str)
                .map(|reason| safe_finish_reason(reason).to_owned()),
            output_tokens: value
                .pointer("/usage/completion_tokens")
                .and_then(serde_json::Value::as_u64),
            model: value
                .get("model")
                .and_then(serde_json::Value::as_str)
                .and_then(safe_model)
                .map(str::to_owned),
        }
    }
}

/// One line describing a failure, for logs and the error message.
#[must_use]
pub fn describe(
    what: &str,
    failure: &ParseFailure,
    facts: &ResponseFacts,
    configured_model: &str,
) -> String {
    let mut parts = vec![format!("{} bytes", failure.bytes)];
    if let Some(field) = &failure.field {
        parts.insert(0, format!("field {field}"));
    }
    parts.push(format!(
        "finish_reason {}",
        facts.finish_reason.as_deref().unwrap_or("unknown")
    ));
    parts.push(format!(
        "output tokens {}",
        facts
            .output_tokens
            .map_or_else(|| "unknown".to_owned(), |tokens| tokens.to_string())
    ));
    let model = facts
        .model
        .as_deref()
        .or_else(|| safe_model(configured_model))
        .unwrap_or("unknown");
    parts.push(format!("model {model}"));
    format!("{what}: {} ({})", failure.kind.as_str(), parts.join("; "))
}

/// The start and end of `text` on one line, bounded, with key-shaped words
/// replaced. Only for opted-in local runs: it can contain repository code.
#[must_use]
pub fn excerpt(text: &[u8]) -> String {
    let text = String::from_utf8_lossy(text);
    let clean = |part: &str| -> String {
        crate::provider_error::redact_words(part)
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect()
    };
    let count = text.chars().count();
    if count <= EXCERPT_CHARS * 2 {
        return format!("\"{}\"", clean(&text));
    }
    let start: String = text.chars().take(EXCERPT_CHARS).collect();
    let end: String = text.chars().skip(count - EXCERPT_CHARS).collect();
    format!(
        "\"{}\" … ({} characters omitted) … \"{}\"",
        clean(&start),
        count - EXCERPT_CHARS * 2,
        clean(&end)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, serde::Deserialize)]
    #[allow(dead_code)]
    struct Shape {
        choices: Vec<Choice>,
    }
    #[derive(Debug, serde::Deserialize)]
    #[allow(dead_code)]
    struct Choice {
        message: Message,
    }
    #[derive(Debug, serde::Deserialize)]
    #[allow(dead_code)]
    struct Message {
        content: String,
    }

    fn fail(body: &str) -> ParseFailure {
        parse_json::<Shape>(body.as_bytes()).unwrap_err()
    }

    #[test]
    fn failures_are_classified_with_the_field_path() {
        assert_eq!(fail("  ").kind, ParseFailureKind::Empty);
        assert_eq!(
            fail(r#"{"choices":[{"message":{"content":"fn secret("#).kind,
            ParseFailureKind::Truncated
        );
        assert_eq!(
            fail("<html>busy</html>").kind,
            ParseFailureKind::InvalidJson
        );
        let null = fail(r#"{"choices":[{"message":{"content":null}}]}"#);
        assert_eq!(null.kind, ParseFailureKind::NullField);
        assert_eq!(null.field.as_deref(), Some("choices[0].message.content"));
        let missing = fail(r#"{"choices":[{"message":{}}]}"#);
        assert_eq!(missing.kind, ParseFailureKind::MissingField);
        assert_eq!(missing.field.as_deref(), Some("choices[0].message.content"));
        let wrong = fail(r#"{"choices":[{"message":{"content":["private code"]}}]}"#);
        assert_eq!(wrong.kind, ParseFailureKind::WrongFieldType);
        assert_eq!(wrong.field.as_deref(), Some("choices[0].message.content"));
    }

    #[test]
    fn the_description_carries_metadata_but_never_the_response_text() {
        let body = br#"{"model":"deepseek/deepseek-v4.1-flash-1214","choices":[{"message":{"content":null,"reasoning":"sk_test_0123456789abcdef fn private_code()"},"finish_reason":"length"}],"usage":{"prompt_tokens":10,"completion_tokens":8000,"total_tokens":8010}}"#;
        let failure = parse_json::<Shape>(body).unwrap_err();
        let facts = ResponseFacts::from_body(body);
        let line = describe("failed to parse LLM response", &failure, &facts, "x/y");
        assert_eq!(
            line,
            format!(
                "failed to parse LLM response: null field (field choices[0].message.content; {} bytes; finish_reason length; output tokens 8000; model deepseek/deepseek-v4.1-flash-1214)",
                body.len()
            )
        );
        assert!(!line.contains("private_code") && !line.contains("sk_test"));
    }

    #[test]
    fn unknown_finish_reasons_and_odd_model_ids_are_not_repeated() {
        let body =
            br#"{"model":"evil model\n<!-- x -->","choices":[{"finish_reason":"`injected`"}]}"#;
        let facts = ResponseFacts::from_body(body);
        assert_eq!(facts.finish_reason.as_deref(), Some("other"));
        assert_eq!(facts.model, None);
        let failure = parse_json::<Shape>(body).unwrap_err();
        let line = describe("failed", &failure, &facts, "configured/model");
        assert!(line.contains("model configured/model"), "{line}");
        assert!(
            !line.contains("injected") && !line.contains("evil"),
            "{line}"
        );
    }

    #[test]
    fn an_opted_in_excerpt_keeps_both_ends_and_redacts_keys() {
        let text = format!(
            "{{\"key\":\"sk_test_0123456789abcdef\",\n{}\"end\":\"Bearer sk_test_abcdefghijklmnop\"",
            "x".repeat(1000)
        );
        let excerpt = excerpt(text.as_bytes());
        assert!(!excerpt.contains("0123456789abcdef0123456789"), "{excerpt}");
        assert!(!excerpt.contains("abcdefghijklmnop1234"), "{excerpt}");
        assert!(excerpt.contains("characters omitted"), "{excerpt}");
        assert!(!excerpt.contains('\n'));
        assert!(
            excerpt.chars().count() < 2 * EXCERPT_CHARS + 80,
            "{excerpt}"
        );
    }
}
