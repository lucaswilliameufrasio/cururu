//! Incremental review by changed files (`policy.incremental = "changed_files"`).
//!
//! Every published summary records, in a hidden marker, the SHA-256 of each
//! file's patch on the PR diff that the review fully covered. On the next
//! push only the files whose patch changed (or that were not fully covered)
//! are sent to the model, each with its whole PR patch, so findings stay
//! anchored on the PR diff. Comparing patches instead of commits works across
//! force-pushes and rebases and ignores changes merged from the base branch.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

/// Marker prefix in a Cururu summary comment.
const PREFIX: &str = "<!-- cururu:files:v1 ";
/// Hex characters kept of each patch hash (128 bits).
const HASH_CHARS: usize = 32;
/// Largest marker written. A larger state is not recorded, so the next
/// review is complete.
pub const MAX_MARKER_CHARS: usize = 32_000;

/// The files a published review saw, by path, with the patch hashes of those
/// it fully covered, and the head it reviewed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReviewedFiles {
    pub head: String,
    pub patches: BTreeMap<String, String>,
    /// Paths the review saw that `patches` does not list: files with a
    /// blocking finding or incomplete coverage, which a later run reviews
    /// again. Recorded so a file leaving the diff is detected even when it
    /// was never eligible to be carried over.
    pub uncovered: Vec<String>,
    /// Set when the state was recorded for auto-approval or a quality gate:
    /// the fingerprint of the policy it was checked against. Such a state
    /// lists only files the review covered without a blocking finding, so a
    /// later run may carry them over without sending them again.
    pub verified: Option<String>,
    /// Hash of the repository context the verified review sent to the model.
    /// A state whose context no longer matches is not carried over: the
    /// model would see different evidence now.
    pub context: Option<String>,
    /// Verification re-reviews (only changed files sent) since the last
    /// complete review, for `auto_approval.full_review_every`.
    pub incremental_runs: u32,
    /// The model the review used, recorded with `[review.model_routing]`: a
    /// later review with another model reviews everything again.
    pub model: Option<String>,
}

/// What an incremental review sends again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selection {
    /// Head of the review the comparison is based on.
    pub since_head: String,
    /// Files whose patch changed or that were not fully covered.
    pub changed: Vec<String>,
    /// Files with the same patch as in that review, not sent again.
    pub unchanged: Vec<String>,
    /// Files the earlier review saw that are no longer in the diff, including
    /// files it could not carry over. A verified state is not carried over
    /// when this is not empty: removing a file can change how the remaining
    /// patches relate to each other.
    pub removed: Vec<String>,
    /// Verification re-reviews recorded by that review's state.
    pub previous_runs: u32,
}

fn short(hash: &str) -> &str {
    hash.get(..HASH_CHARS).unwrap_or(hash)
}

/// The hidden marker for `state`, or None when it would exceed
/// [`MAX_MARKER_CHARS`]. Every `-` in the JSON is written as `-`, so a
/// path cannot close the HTML comment.
pub fn render_marker(state: &ReviewedFiles) -> Option<String> {
    let patches: BTreeMap<&str, &str> = state
        .patches
        .iter()
        .map(|(path, hash)| (path.as_str(), short(hash)))
        .collect();
    // Always recorded, even when empty: a marker without it is from before the
    // uncovered set existed and is rejected by [`parse_marker`], so omitting
    // the empty case would make every new marker look like a legacy one.
    let mut json = serde_json::json!({
        "head": state.head,
        "files": patches,
        "uncovered": state.uncovered,
    });
    if let Some(verified) = &state.verified {
        json["verified"] = serde_json::Value::String(verified.clone());
    }
    if let Some(context) = &state.context {
        json["context"] = serde_json::Value::String(context.clone());
    }
    if state.incremental_runs > 0 {
        json["runs"] = serde_json::Value::from(state.incremental_runs);
    }
    if let Some(model) = &state.model {
        json["model"] = serde_json::Value::String(model.clone());
    }
    let json = json.to_string();
    let mut marker = String::from(PREFIX);
    let _ = write!(marker, "{} -->", json.replace('-', "\\u002d"));
    (marker.len() <= MAX_MARKER_CHARS).then_some(marker)
}

/// The state recorded in a summary body, if it has a valid marker.
///
/// A marker that does not record `uncovered` (written before that set existed)
/// is rejected: it cannot say which files the review failed to cover, so
/// treating it as complete could carry over a file that still had a blocking
/// finding. Rejecting it makes the first review after an upgrade complete.
pub fn parse_marker(body: &str) -> Option<ReviewedFiles> {
    // Marker must be a single line of its own at the start of a line. Text
    // that merely mentions the prefix (or a second forged marker) is rejected.
    let mut marker_line = None;
    for line in body.lines() {
        if line.contains(PREFIX) {
            if marker_line.is_some() || !line.starts_with(PREFIX) {
                return None;
            }
            marker_line = Some(line);
        }
    }
    let line = marker_line?;
    let rest = line.strip_prefix(PREFIX)?.strip_suffix(" -->")?;
    let value: serde_json::Value = serde_json::from_str(rest).ok()?;
    let head = value.get("head")?.as_str()?.to_owned();
    let patches = value
        .get("files")?
        .as_object()?
        .iter()
        .map(|(path, hash)| Some((path.clone(), hash.as_str()?.to_owned())))
        .collect::<Option<BTreeMap<_, _>>>()?;
    let verified = match value.get("verified") {
        None => None,
        Some(verified) => Some(verified.as_str()?.to_owned()),
    };
    // Fail closed: without the uncovered set the marker cannot distinguish a
    // fully covered review from one that skipped files, so it is not reused.
    let uncovered = value
        .get("uncovered")?
        .as_array()?
        .iter()
        .map(|path| path.as_str().map(str::to_owned))
        .collect::<Option<Vec<_>>>()?;
    let context = match value.get("context") {
        None => None,
        Some(context) => Some(context.as_str()?.to_owned()),
    };
    let incremental_runs = match value.get("runs") {
        None => 0,
        Some(runs) => u32::try_from(runs.as_u64()?).ok()?,
    };
    let model = match value.get("model") {
        None => None,
        Some(model) => Some(model.as_str()?.to_owned()),
    };
    Some(ReviewedFiles {
        head,
        patches,
        uncovered,
        verified,
        context,
        incremental_runs,
        model,
    })
}

/// Split the current files (`current`: path to full patch hash) into those
/// to review again and those unchanged since `previous`.
pub fn select(previous: &ReviewedFiles, current: &BTreeMap<String, String>) -> Selection {
    let (unchanged, changed): (Vec<String>, Vec<String>) =
        current.keys().cloned().partition(|path| {
            previous
                .patches
                .get(path)
                .is_some_and(|hash| hash == short(&current[path]))
        });
    let removed = previous
        .patches
        .keys()
        .map(String::as_str)
        .chain(previous.uncovered.iter().map(String::as_str))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|path| !current.contains_key(*path))
        .map(str::to_owned)
        .collect();
    Selection {
        since_head: previous.head.clone(),
        changed,
        unchanged,
        removed,
        previous_runs: previous.incremental_runs,
    }
}

/// The state to record after a review at `head`: every current file the
/// review covered, or that an earlier review covered with the same patch,
/// minus the files this review did not fully cover.
pub fn next_state(
    head: &str,
    current: &BTreeMap<String, String>,
    not_covered: &[String],
) -> ReviewedFiles {
    ReviewedFiles {
        head: head.to_owned(),
        patches: current
            .iter()
            .filter(|(path, _)| !not_covered.contains(path))
            .map(|(path, hash)| (path.clone(), short(hash).to_owned()))
            .collect(),
        uncovered: current
            .keys()
            .filter(|path| not_covered.contains(path))
            .cloned()
            .collect(),
        verified: None,
        context: None,
        incremental_runs: 0,
        model: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hashes(items: &[(&str, &str)]) -> BTreeMap<String, String> {
        items
            .iter()
            .map(|(path, hash)| ((*path).to_owned(), hash.repeat(64)))
            .collect()
    }

    #[test]
    fn marker_round_trips_and_cannot_be_closed_by_a_path() {
        let state = next_state("abc", &hashes(&[("a-->b.rs", "1"), ("src/x.rs", "2")]), &[]);
        let marker = render_marker(&state).unwrap();
        assert!(!marker[PREFIX.len()..marker.len() - 4].contains("--"));
        let body = format!("summary\n{marker}\nmore");
        assert_eq!(parse_marker(&body), Some(state.clone()));
        assert_eq!(parse_marker("no marker"), None);
        assert_eq!(parse_marker("<!-- cururu:files:v1 {bad -->"), None);
        // A marker must be a line of its own and appear only once.
        assert_eq!(parse_marker(&format!("prefix {marker}")), None);
        assert_eq!(parse_marker(&format!("- {marker}")), None);
        assert_eq!(parse_marker(&format!("{marker}\n{marker}")), None);
        assert_eq!(parse_marker(&format!("text\n{marker}\ntext")), Some(state));
    }

    #[test]
    fn verified_fingerprint_round_trips_and_old_markers_stay_unverified() {
        let mut state = next_state(
            "abc",
            &hashes(&[("src/x.rs", "2"), ("src/y.rs", "3")]),
            &["src/y.rs".into()],
        );
        assert_eq!(state.uncovered, ["src/y.rs"]);
        let old = render_marker(&state).unwrap();
        assert_eq!(parse_marker(&old).unwrap().verified, None);
        state.verified = Some("policy-1".into());
        state.context = Some("context-1".into());
        state.incremental_runs = 3;
        state.model = Some("vendor/model-1".into());
        let marker = render_marker(&state).unwrap();
        assert_eq!(parse_marker(&marker), Some(state));
        // A marker written before the uncovered set was recorded is rejected:
        // it cannot say which files the review left uncovered.
        assert_eq!(
            parse_marker(r#"<!-- cururu:files:v1 {"head":"h","files":{"a":"x"}} -->"#),
            None
        );
        assert_eq!(
            parse_marker(r#"<!-- cururu:files:v1 {"head":"h","files":{},"verified":7} -->"#),
            None
        );
        assert_eq!(
            parse_marker(r#"<!-- cururu:files:v1 {"head":"h","files":{},"context":7} -->"#),
            None
        );
        assert_eq!(
            parse_marker(r#"<!-- cururu:files:v1 {"head":"h","files":{},"uncovered":7} -->"#),
            None
        );
    }

    #[test]
    fn a_marker_without_the_uncovered_set_forces_a_complete_review() {
        // A marker written before the uncovered set existed cannot be told
        // apart from a review that skipped files, so it is not reused: the
        // first review after the upgrade is complete.
        assert_eq!(
            parse_marker(r#"<!-- cururu:files:v1 {"head":"h","files":{"src/x.rs":"2"}} -->"#),
            None
        );
        // The current format always records the set, even when it is empty.
        let state = next_state("h", &hashes(&[("src/x.rs", "2")]), &[]);
        let marker = render_marker(&state).unwrap();
        assert!(marker.contains(r#""uncovered":[]"#));
        assert_eq!(parse_marker(&marker), Some(state));
    }

    #[test]
    fn only_changed_or_uncovered_files_are_selected() {
        let previous = next_state(
            "old",
            &hashes(&[("a", "1"), ("b", "2"), ("c", "3")]),
            &["c".into()],
        );
        let current = hashes(&[("a", "1"), ("b", "9"), ("c", "3"), ("d", "4")]);
        let selection = select(&previous, &current);
        assert_eq!(selection.since_head, "old");
        assert_eq!(selection.unchanged, ["a"]);
        // b changed, c was not covered last time, d is new.
        assert_eq!(selection.changed, ["b", "c", "d"]);
        assert_eq!(selection.removed, Vec::<String>::new());
    }

    #[test]
    fn a_file_that_left_the_diff_is_reported_removed() {
        let previous = next_state("old", &hashes(&[("a", "1"), ("b", "2")]), &[]);
        let current = hashes(&[("a", "1")]);
        let selection = select(&previous, &current);
        assert_eq!(selection.changed, Vec::<String>::new());
        assert_eq!(selection.unchanged, ["a"]);
        assert_eq!(selection.removed, ["b"]);
    }

    #[test]
    fn a_file_that_could_not_be_carried_over_is_still_reported_removed() {
        // `b` had a blocking finding, so the verified state lists only `a`,
        // but the review still saw `b` in the diff.
        let previous = next_state("old", &hashes(&[("a", "1"), ("b", "2")]), &["b".into()]);
        assert_eq!(previous.patches.keys().collect::<Vec<_>>(), ["a"]);
        assert_eq!(previous.uncovered, ["b"]);
        let selection = select(&previous, &hashes(&[("a", "1")]));
        assert_eq!(selection.unchanged, ["a"]);
        assert_eq!(selection.removed, ["b"]);
    }

    #[test]
    fn an_oversized_state_is_not_recorded() {
        let many: BTreeMap<String, String> = (0..2_000)
            .map(|index| (format!("src/module_{index:05}.rs"), "f".repeat(64)))
            .collect();
        assert!(render_marker(&next_state("h", &many, &[])).is_none());
    }
}
