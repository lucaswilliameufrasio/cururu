use super::Severity;

/// Opt-in policy for approving a change request without a human reviewer.
/// Every rule must pass; any doubt means a human review is required.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct AutoApprovalConfig {
    pub enabled: bool,
    /// `observe` reports what the policy would decide without approving.
    /// Not part of the policy fingerprint: switching modes keeps the
    /// recorded reviews usable.
    #[serde(skip)]
    pub mode: AutoApprovalMode,
    /// When non-empty, every changed path must match one of these globs.
    pub allowed_paths: Vec<String>,
    /// Any changed path matching one of these globs requires human review.
    pub blocked_paths: Vec<String>,
    pub max_changed_files: usize,
    pub max_changed_lines: usize,
    /// Findings at or above this severity block approval.
    pub block_on: Severity,
}

impl Default for AutoApprovalConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: AutoApprovalMode::Enforce,
            allowed_paths: Vec::new(),
            blocked_paths: Vec::new(),
            max_changed_files: 20,
            max_changed_lines: 400,
            block_on: Severity::Low,
        }
    }
}

/// Whether the auto-approval policy approves or only reports its decision.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AutoApprovalMode {
    /// Approve when every rule passes (the behavior before modes existed).
    #[default]
    Enforce,
    /// Report what would be decided, in the triage check, the notice and the
    /// workflow outputs, and never approve.
    Observe,
}

impl AutoApprovalMode {
    pub fn from_name(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "enforce" => Some(Self::Enforce),
            "observe" => Some(Self::Observe),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Enforce => "enforce",
            Self::Observe => "observe",
        }
    }
}
