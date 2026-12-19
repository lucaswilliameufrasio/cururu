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
}
