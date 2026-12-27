use serde::Deserialize;

use crate::ChunkResult;

#[derive(Debug, Clone, serde::Serialize)]
pub struct ReviewUsage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub total_tokens: u32,
    pub cached_tokens: u32,
    pub reasoning_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct ProviderMetadata {
    pub usage: Option<ReviewUsage>,
}

#[derive(Debug, Deserialize)]
pub struct ChatResponse {
    #[serde(default)]
    pub choices: Vec<Choice>,
    #[serde(default)]
    pub usage: Option<UsageStats>,
    #[serde(default)]
    pub error: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
pub struct Choice {
    pub message: AssistantMessage,
    #[serde(default)]
    pub finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct AssistantMessage {
    pub content: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UsageStats {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub total_tokens: u32,
    #[serde(default)]
    pub prompt_tokens_details: Option<PromptDetails>,
    #[serde(default)]
    pub completion_tokens_details: Option<CompletionDetails>,
    #[serde(default)]
    pub cost: Option<f64>,
}

#[derive(Debug, Default, Clone, Deserialize)]
pub struct PromptDetails {
    #[serde(default)]
    pub cached_tokens: u32,
}

#[derive(Debug, Default, Clone, Deserialize)]
pub struct CompletionDetails {
    #[serde(default)]
    pub reasoning_tokens: u32,
}

impl ChatResponse {
    pub fn first_choice(&self, empty_message: &str) -> anyhow::Result<&Choice> {
        if let Some(choice) = self.choices.first() {
            return Ok(choice);
        }

        if let Some(error) = &self.error {
            let mut parts = Vec::new();
            if let Some(code) = crate::provider_error::known_error_code(error) {
                parts.push(format!("code {code}"));
            }
            if crate::provider_error::provider_text_shown() {
                let (message, code) = crate::provider_error::provider_error_value_fields(error);
                if let Some(message) = message.or(code) {
                    let text = crate::provider_error::sanitize_provider_text(message, 400);
                    if !text.is_empty() {
                        parts.push(format!("provider message \"{text}\""));
                    }
                }
            }
            if parts.is_empty() {
                anyhow::bail!("{empty_message}: provider returned an error without choices");
            }
            anyhow::bail!(
                "{empty_message}: provider returned an error without choices ({})",
                parts.join("; ")
            );
        }

        anyhow::bail!(
            "{empty_message}: response did not contain an OpenAI-compatible `choices` array"
        );
    }

    #[must_use]
    pub fn extract_metadata(&self) -> ProviderMetadata {
        let usage = self.usage.as_ref().map(|usage| ReviewUsage {
            prompt_tokens: usage.prompt_tokens,
            completion_tokens: usage.completion_tokens,
            total_tokens: usage.total_tokens,
            cached_tokens: usage
                .prompt_tokens_details
                .as_ref()
                .map_or(0, |details| details.cached_tokens),
            reasoning_tokens: usage
                .completion_tokens_details
                .as_ref()
                .map_or(0, |details| details.reasoning_tokens),
            cost: usage.cost,
        });
        ProviderMetadata { usage }
    }
}

#[must_use]
pub fn merge_usage(results: &[ChunkResult]) -> Option<ReviewUsage> {
    let mut results = results.iter();
    let mut total = results.next()?.usage.as_ref()?.clone();
    total.cost = total.cost.filter(|cost| cost.is_finite() && *cost >= 0.0);
    for result in results {
        let usage = result.usage.as_ref()?;
        total.prompt_tokens = total.prompt_tokens.checked_add(usage.prompt_tokens)?;
        total.completion_tokens = total
            .completion_tokens
            .checked_add(usage.completion_tokens)?;
        total.total_tokens = total.total_tokens.checked_add(usage.total_tokens)?;
        total.cached_tokens = total.cached_tokens.checked_add(usage.cached_tokens)?;
        total.reasoning_tokens = total.reasoning_tokens.checked_add(usage.reasoning_tokens)?;
        total.cost = match (total.cost, usage.cost) {
            (Some(previous), Some(next))
                if next.is_finite() && next >= 0.0 && (previous + next).is_finite() =>
            {
                Some(previous + next)
            }
            _ => None,
        };
    }
    Some(total)
}

/// Share of the output budget above which a complete answer is reported as
/// close to being cut off.
const OUTPUT_BUDGET_WARNING_PERCENT: u64 = 90;

/// A warning when a complete answer used most of its output budget.
///
/// Reasoning models spend part of `max_tokens` on hidden reasoning, so a
/// small diff can come close to the limit; a larger one is then cut off and
/// retried once with twice the budget before the review fails.
#[must_use]
pub fn output_budget_warning(usage: &ReviewUsage, max_output_tokens: u32) -> Option<String> {
    if max_output_tokens == 0
        || u64::from(usage.completion_tokens) * 100
            < u64::from(max_output_tokens) * OUTPUT_BUDGET_WARNING_PERCENT
    {
        return None;
    }
    let reasoning = if usage.reasoning_tokens > 0 {
        format!(", {} of them hidden reasoning", usage.reasoning_tokens)
    } else {
        String::new()
    };
    Some(format!(
        "the model used {} of its {max_output_tokens} output tokens{reasoning}; larger chunks \
         may be cut off. Raise `provider.max_output_tokens` (reasoning models usually need \
         16000 or more) or lower `review.chunk_bytes`.",
        usage.completion_tokens
    ))
}

#[cfg(test)]
mod tests {
    use super::{ReviewUsage, output_budget_warning};

    fn usage(completion_tokens: u32, reasoning_tokens: u32) -> ReviewUsage {
        ReviewUsage {
            prompt_tokens: 3000,
            completion_tokens,
            total_tokens: 3000 + completion_tokens,
            cached_tokens: 0,
            reasoning_tokens,
            cost: None,
        }
    }

    #[test]
    fn warns_only_near_the_output_budget() {
        assert_eq!(output_budget_warning(&usage(7199, 6000), 8000), None);
        let warning = output_budget_warning(&usage(7867, 6021), 8000).unwrap();
        assert!(
            warning.contains("7867 of its 8000 output tokens"),
            "{warning}"
        );
        assert!(
            warning.contains("6021 of them hidden reasoning"),
            "{warning}"
        );
        assert!(warning.contains("provider.max_output_tokens"), "{warning}");
        let plain = output_budget_warning(&usage(7900, 0), 8000).unwrap();
        assert!(!plain.contains("reasoning,"), "{plain}");
        assert_eq!(output_budget_warning(&usage(10, 0), 0), None);
    }
}
