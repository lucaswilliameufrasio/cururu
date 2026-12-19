//! Per-review and per-PR usage accounting.
//!
//! Each hosted review run records its usage in a hidden marker on its
//! `Cururu review` check. Totals are summed from those checks across the PR's
//! commits, so reviews whose candidate was never approved still count.

use crate::provider::ProviderUsage;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

const MARKER_PREFIX: &str = "<!-- cururu:usage:v1 ";
const MARKER_SUFFIX: &str = " -->";

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct UsageRecord {
    pub run: String,
    pub head: String,
    /// The change request that paid for this run. Records written before this
    /// field existed have 0 and are accepted by any change request on the
    /// same commit; newer records are filtered to their own change request.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub pr: u64,
    /// Whether the provider reported token usage for every model call.
    pub known: bool,
    pub prompt: u64,
    pub completion: u64,
    pub total: u64,
    pub cached: u64,
    pub reasoning: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
    /// The run carried an earlier review over without calling the model.
    /// Records written before this field existed count as paid.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_model_call: bool,
}

impl UsageRecord {
    pub fn new(run: &str, head: &str, usage: Option<&ProviderUsage>) -> Self {
        Self {
            run: run.into(),
            head: head.into(),
            pr: 0,
            known: usage.is_some(),
            prompt: usage.map_or(0, |usage| u64::from(usage.prompt_tokens)),
            completion: usage.map_or(0, |usage| u64::from(usage.completion_tokens)),
            total: usage.map_or(0, |usage| u64::from(usage.total_tokens)),
            cached: usage.map_or(0, |usage| u64::from(usage.cached_tokens)),
            reasoning: usage.map_or(0, |usage| u64::from(usage.reasoning_tokens)),
            cost: usage
                .and_then(|usage| usage.cost)
                .filter(|cost| cost.is_finite() && *cost >= 0.0),
            no_model_call: false,
        }
    }

    pub fn marker(&self) -> String {
        format!(
            "{MARKER_PREFIX}{}{MARKER_SUFFIX}",
            serde_json::to_string(self).unwrap_or_default()
        )
    }
}

// `skip_serializing_if` requires a reference argument.
#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// Whether a record belongs to `pr_number`. Legacy records without an owner
/// are accepted for any change request on the same commit.
#[must_use]
pub const fn belongs_to(record: &UsageRecord, pr_number: u64) -> bool {
    record.pr == 0 || record.pr == pr_number
}

/// Whether a comment is nothing but one usage marker, so it is bookkeeping
/// and not discussion for the next review.
#[must_use]
pub fn is_usage_only(text: &str) -> bool {
    let trimmed = text.trim();
    trimmed.starts_with(MARKER_PREFIX) && trimmed.ends_with(MARKER_SUFFIX)
}

/// Parse every usage marker in a check summary. Malformed markers are ignored.
pub fn parse_markers(text: &str) -> Vec<UsageRecord> {
    let mut records = Vec::new();
    for line in text.lines() {
        let line = line.trim_end();
        let Some(rest) = line.strip_prefix(MARKER_PREFIX) else {
            continue;
        };
        let Some(json) = rest.strip_suffix(MARKER_SUFFIX) else {
            continue;
        };
        if let Ok(record) = serde_json::from_str::<UsageRecord>(json) {
            records.push(record);
        }
    }
    records
}

/// Usage records found for a PR, and whether the search covered every commit.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageHistory {
    pub records: Vec<UsageRecord>,
    pub complete: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct PrUsage {
    pub reviews: usize,
    pub reviews_with_usage: usize,
    pub reviews_with_cost: usize,
    pub prompt: u64,
    pub completion: u64,
    pub total: u64,
    pub cost: f64,
    /// False when older history could not be read; totals are then a floor.
    pub complete: bool,
}

/// Sum the PR's recorded runs plus the current one, counting each run once.
pub fn pr_total(history: &UsageHistory, current: &UsageRecord) -> PrUsage {
    let mut runs: BTreeMap<&str, &UsageRecord> = history
        .records
        .iter()
        .map(|record| (record.run.as_str(), record))
        .collect();
    runs.insert(current.run.as_str(), current);
    let mut total = PrUsage {
        complete: history.complete,
        ..PrUsage::default()
    };
    for record in runs.values() {
        total.reviews += 1;
        if record.known {
            total.reviews_with_usage += 1;
            total.prompt = total.prompt.saturating_add(record.prompt);
            total.completion = total.completion.saturating_add(record.completion);
            total.total = total.total.saturating_add(record.total);
        }
        if let Some(cost) = record.cost {
            total.reviews_with_cost += 1;
            total.cost += cost;
        }
    }
    total
}

/// Recorded runs that called the model, each run counted once.
pub fn paid_reviews(history: &UsageHistory) -> usize {
    history
        .records
        .iter()
        .filter(|record| !record.no_model_call)
        .map(|record| record.run.as_str())
        .collect::<std::collections::BTreeSet<_>>()
        .len()
}

/// Observes the model calls of one review run so a run that paid for a call
/// and then failed is still recorded. Without it, a failed response or a
/// change during the run would leave no marker and the limit and the PR
/// totals would ignore a real cost.
#[derive(Debug, Default)]
pub struct ReviewUsageTracker {
    state: Mutex<ReviewUsageTrackerState>,
}

#[derive(Debug, Default)]
struct ReviewUsageTrackerState {
    head: String,
    run_id: String,
    /// One entry per provider call: its usage, or `None` when it was unknown.
    attempts: Vec<Option<ProviderUsage>>,
}

impl ReviewUsageTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Tie this tracker to a run for `head`, returning the run id used by
    /// both a failed attempt and the completed review.
    pub(crate) fn start(&self, head: &str) -> String {
        let mut state = self.lock();
        if state.run_id.is_empty() {
            state.head = head.to_string();
            state.run_id = new_run_id(head);
        }
        state.run_id.clone()
    }

    /// Record one provider call, whether it returned usage or failed.
    pub(crate) fn note_call(&self, usage: Option<&ProviderUsage>) {
        self.lock().attempts.push(usage.cloned());
    }

    /// A record for a run that called the provider and then failed. Every
    /// attempted call counts as paid; unknown token counts keep the totals a
    /// floor instead of hiding the run.
    #[must_use]
    pub fn failed_record(&self) -> Option<UsageRecord> {
        let state = self.lock();
        if state.attempts.is_empty() {
            return None;
        }
        let usage = merge_attempt_usage(&state.attempts);
        let mut record = UsageRecord::new(&state.run_id, &state.head, usage.as_ref());
        drop(state);
        record.no_model_call = false;
        Some(record)
    }

    fn lock(&self) -> MutexGuard<'_, ReviewUsageTrackerState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Sum the usage of every attempt; any call without metrics makes the total
/// unknown instead of partial.
fn merge_attempt_usage(attempts: &[Option<ProviderUsage>]) -> Option<ProviderUsage> {
    let mut attempts = attempts.iter();
    let mut total = attempts.next()?.as_ref()?.clone();
    total.cost = total.cost.filter(|cost| cost.is_finite() && *cost >= 0.0);
    for attempt in attempts {
        let usage = attempt.as_ref()?;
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

/// A unique identifier for one review run.
pub fn new_run_id(head: &str) -> String {
    use sha2::{Digest, Sha256};
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let digest = Sha256::digest(format!("{head}:{nanos}:{}", std::process::id()).as_bytes());
    hex::encode(digest)[..24].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(prompt: u32, cost: Option<f64>) -> ProviderUsage {
        ProviderUsage {
            prompt_tokens: prompt,
            completion_tokens: 10,
            total_tokens: prompt + 10,
            cached_tokens: 0,
            reasoning_tokens: 0,
            cost,
        }
    }

    #[test]
    fn markers_round_trip_and_ignore_malformed_or_foreign_text() {
        let record = UsageRecord::new("run1", "head", Some(&usage(100, Some(0.5))));
        let text = format!(
            "instructions\n{}\n<!-- cururu:usage:v1 {{not json}} -->\n{}",
            record.marker(),
            UsageRecord::new("run2", "head", None).marker()
        );
        let parsed = parse_markers(&text);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0], record);
        assert!(!parsed[1].known);
        // A marker quoted inside text does not count as a usage record.
        let forged = format!("finding title says `{}`", record.marker());
        assert_eq!(parse_markers(&forged), [] as [UsageRecord; 0]);
    }

    #[test]
    fn totals_count_each_run_once_and_track_missing_cost_and_usage() {
        let first = UsageRecord::new("a", "h1", Some(&usage(100, Some(0.25))));
        let unknown = UsageRecord::new("b", "h1", None);
        let current = UsageRecord::new("c", "h2", Some(&usage(50, None)));
        let history = UsageHistory {
            records: vec![first.clone(), first, unknown, current.clone()],
            complete: true,
        };
        let total = pr_total(&history, &current);
        assert_eq!(total.reviews, 3);
        assert_eq!(total.reviews_with_usage, 2);
        assert_eq!(total.reviews_with_cost, 1);
        assert_eq!(
            (total.prompt, total.completion, total.total),
            (150, 20, 170)
        );
        assert!((total.cost - 0.25).abs() < f64::EPSILON);
        assert!(total.complete);
        let first_review = pr_total(&UsageHistory::default(), &current);
        assert_eq!(first_review.reviews, 1);
        assert!(!first_review.complete);
    }

    #[test]
    fn tracker_records_a_run_only_after_a_call_and_sums_metered_calls() {
        let tracker = ReviewUsageTracker::new();
        assert!(tracker.failed_record().is_none());
        let run_id = tracker.start("head");
        assert_eq!(tracker.start("other"), run_id);

        tracker.note_call(Some(&usage(100, Some(0.5))));
        let record = tracker.failed_record().unwrap();
        assert_eq!(record.run, run_id);
        assert_eq!(record.head, "head");
        assert!(record.known);
        assert!(!record.no_model_call);
        assert_eq!(
            (record.prompt, record.completion, record.total),
            (100, 10, 110)
        );
        assert_eq!(record.cost, Some(0.5));
    }

    #[test]
    fn tracker_keeps_a_paid_run_when_any_call_lacks_metrics() {
        let tracker = ReviewUsageTracker::new();
        tracker.start("head");
        tracker.note_call(Some(&usage(10, Some(0.1))));
        tracker.note_call(None);

        let record = tracker.failed_record().unwrap();
        assert!(!record.known);
        assert!(!record.no_model_call);
        assert_eq!(record.total, 0);

        let history = UsageHistory {
            records: vec![record],
            complete: true,
        };
        assert_eq!(paid_reviews(&history), 1);
    }

    #[test]
    fn invalid_costs_are_not_recorded() {
        assert_eq!(
            UsageRecord::new("r", "h", Some(&usage(1, Some(f64::NAN)))).cost,
            None
        );
        assert_eq!(
            UsageRecord::new("r", "h", Some(&usage(1, Some(-1.0)))).cost,
            None
        );
    }
}
