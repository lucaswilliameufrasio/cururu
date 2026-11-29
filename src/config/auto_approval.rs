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
    /// What a new push re-reviews before deciding again. Like `mode` and
    /// `full_review_every`, not part of the policy fingerprint.
    #[serde(skip)]
    pub rereview: Rereview,
    /// With `rereview = "changed_files"`, every Nth review is complete.
    #[serde(skip)]
    pub full_review_every: u32,
    /// Per-path rules; when several match, the strictest wins.
    pub rules: Vec<AutoApprovalRule>,
}

/// What changes to some paths need, on top of the global policy.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct AutoApprovalRule {
    /// Shown in the reasons, so reviewers know why the rule exists.
    pub purpose: String,
    pub paths: Vec<String>,
    /// False: a change to any of these paths always needs a human.
    pub approve: bool,
    /// Findings in these paths at or above this severity block, instead of
    /// the global `block_on`.
    pub block_on: Option<Severity>,
}

/// What a push re-reviews when auto-approval decides again.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Rereview {
    /// The whole PR diff whenever a file's patch changed.
    #[default]
    Full,
    /// Only files whose patch changed since a verified review; the others
    /// are carried over. A complete review still runs every
    /// `full_review_every` reviews.
    ChangedFiles,
}

impl Rereview {
    pub fn from_name(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "full" => Some(Self::Full),
            "changed_files" => Some(Self::ChangedFiles),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::ChangedFiles => "changed_files",
        }
    }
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
            rereview: Rereview::Full,
            full_review_every: 5,
            rules: Vec::new(),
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
