use globset::GlobSet;

pub use cururu_core::{FailOn, Severity};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommentMode {
    Inline,
    Summary,
}

impl CommentMode {
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "inline" => Some(Self::Inline),
            "summary" => Some(Self::Summary),
            _ => None,
        }
    }
}

/// Which resolved review threads enter the prior feedback sent to the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PriorFeedbackResolved {
    /// Resolved threads with at least one human reply, as recorded decisions.
    /// The PR author's replies count: the decision is theirs and on record.
    #[default]
    WithHumanReply,
    /// Like `WithHumanReply`, but only replies from people other than the PR
    /// author count, so an author cannot record a decision alone.
    WithReviewerReply,
    /// No resolved thread (the behavior before 6.3.0).
    None,
}

impl PriorFeedbackResolved {
    pub const NAMES: &'static [&'static str] = &["with_human_reply", "with_reviewer_reply", "none"];

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "with_human_reply" => Some(Self::WithHumanReply),
            "with_reviewer_reply" => Some(Self::WithReviewerReply),
            "none" => Some(Self::None),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ReviewConfig {
    pub max_diff_bytes: usize,
    pub chunk_bytes: usize,
    pub ignore: GlobSet,
    pub language: String,
    pub tone: String,
    pub technical_level: String,
    pub suggestion_detail: String,
    pub comment_mode: CommentMode,
    pub recommendations: bool,
    pub prior_feedback_resolved: PriorFeedbackResolved,
    /// Resolved threads with a human reply sent in full compact form, files
    /// in the current diff and newer threads first.
    pub prior_feedback_max_resolved: usize,
    /// Bytes for one-line summaries of the resolved threads beyond
    /// `prior_feedback_max_resolved` or the prior-feedback byte budget; 0
    /// drops them instead.
    pub prior_feedback_summary_bytes: usize,
    /// Automatic reviews that call the model, per PR; 0 means no limit.
    /// Past it, pushes are not reviewed automatically and a human is asked
    /// instead; `/cururu review` still runs.
    pub max_reviews_per_pr: usize,
    /// `[review.model_routing]`, when configured: the models a review may
    /// use and the rules that pick one per PR.
    pub model_routing: Option<crate::model_routing::ModelRouting>,
    /// `[review].strategy` and the extra models it uses.
    pub strategy: crate::review_strategy::ReviewStrategy,
    pub policy: ReviewPolicy,
}

pub use cururu_engine::review_policy::ReviewPolicy;

pub(super) use cururu_engine::config::validate_confidence;

pub(super) use cururu_engine::review_policy::profile_defaults;
