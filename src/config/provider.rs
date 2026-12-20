#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlmProvider {
    OpenAI,
    OpenRouter,
    Groq,
    DeepSeek,
    Zai,
    Anthropic,
    Bedrock,
}

impl LlmProvider {
    /// Bedrock's endpoint depends on `AWS_REGION`, so this is not `const`.
    pub fn default_base_url(self) -> String {
        match self {
            Self::OpenAI => "https://api.openai.com/v1",
            Self::OpenRouter => "https://openrouter.ai/api/v1",
            Self::Groq => "https://api.groq.com/openai/v1",
            Self::DeepSeek => "https://api.deepseek.com",
            Self::Zai => "https://api.z.ai/api/paas/v4",
            Self::Anthropic => "https://api.anthropic.com/v1",
            Self::Bedrock => return crate::bedrock::default_base_url(),
        }
        .to_owned()
    }

    pub const fn default_model(&self) -> &str {
        match self {
            Self::OpenAI => "gpt-6-luna",
            Self::OpenRouter => "openai/gpt-6-luna",
            Self::Groq => "openai/gpt-oss-120b",
            Self::DeepSeek => "deepseek-flash",
            Self::Zai => "glm-5.3",
            Self::Anthropic => "claude-sonnet-4-6",
            Self::Bedrock => "global.anthropic.claude-sonnet-4-6",
        }
    }

    /// Whether the provider uses its own wire format instead of the
    /// OpenAI-compatible chat completions API.
    pub const fn has_native_transport(self) -> bool {
        matches!(self, Self::Anthropic | Self::Bedrock)
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "openai" => Some(Self::OpenAI),
            "openrouter" => Some(Self::OpenRouter),
            "groq" => Some(Self::Groq),
            "deepseek" => Some(Self::DeepSeek),
            "zai" | "z.ai" => Some(Self::Zai),
            "anthropic" => Some(Self::Anthropic),
            "bedrock" | "amazon-bedrock" | "aws-bedrock" => Some(Self::Bedrock),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LlmConfig {
    pub provider: LlmProvider,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub temperature: f32,
    pub max_output_tokens: u32,
    /// `reasoning_effort` for OpenAI-compatible providers; `None` keeps the
    /// provider default.
    pub reasoning_effort: Option<String>,
}

/// Values accepted for `reasoning_effort` by OpenAI-compatible APIs.
pub const REASONING_EFFORTS: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh"];

impl LlmConfig {
    /// Native transports have no `reasoning_effort` parameter; refusing it
    /// keeps a configured effort from being silently dropped.
    pub fn ensure_reasoning_effort_supported(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.reasoning_effort.is_none() || !self.provider.has_native_transport(),
            "reasoning_effort is only supported on OpenAI-compatible providers, not {:?}; unset LLM_REASONING_EFFORT or [provider].reasoning_effort",
            self.provider
        );
        Ok(())
    }
}

/// Normalizes a configured reasoning effort; empty means the provider default.
pub fn parse_reasoning_effort(raw: &str) -> anyhow::Result<Option<String>> {
    let value = raw.trim().to_ascii_lowercase();
    if value.is_empty() {
        return Ok(None);
    }
    anyhow::ensure!(
        REASONING_EFFORTS.contains(&value.as_str()),
        "unsupported reasoning_effort {value:?}; expected one of: {}",
        REASONING_EFFORTS.join(", ")
    );
    Ok(Some(value))
}
