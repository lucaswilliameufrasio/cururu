//! `review.max_reviews_per_pr`: a ceiling on automatic reviews that call the
//! model on one PR. Past it, a push is not reviewed: Cururu withdraws its own
//! earlier approval, asks for a human in the PR notice and in the outputs, and
//! `/cururu review` (an explicit request) still runs.

use crate::auto_approval::{self, Decision, Veto};
use crate::config::AppConfig;
use crate::scm::ScmProvider;
use anyhow::Context;
use std::fmt::Write as _;

/// Why an automatic review must not run, when the limit applies: it was
/// reached, or the earlier reviews could not be counted (the cap holds).
pub async fn reached(
    config: &AppConfig,
    source_control: &dyn ScmProvider,
) -> anyhow::Result<Option<Veto>> {
    reached_with(config, source_control, &[]).await
}

/// Like [`reached`], also counting runs persisted outside the checks API (the
/// App store) so a rebase or force-push does not reset the count.
pub async fn reached_with(
    config: &AppConfig,
    source_control: &dyn ScmProvider,
    persisted: &[crate::review_usage::UsageRecord],
) -> anyhow::Result<Option<Veto>> {
    let max = config.review.max_reviews_per_pr;
    if max == 0 {
        return Ok(None);
    }
    let history = match source_control.review_usage_history().await {
        Ok(history) => history,
        Err(error) => {
            tracing::warn!(%error, "could not read earlier Cururu reviews; holding review.max_reviews_per_pr");
            return Ok(Some(Veto::ReviewHistoryUnavailable {
                detail: error.to_string().chars().take(300).collect(),
            }));
        }
    };
    let mut history = history;
    history.records.extend_from_slice(persisted);
    let count = crate::review_usage::paid_reviews(&history);
    if count >= max {
        return Ok(Some(Veto::ReviewLimitReached { count, max }));
    }
    // Past GitHub's listed commits the count is only a floor: the limit may
    // already be reached, so the cap holds (fail closed).
    Ok((!history.complete).then(|| Veto::ReviewHistoryUnavailable {
        detail: format!(
            "the PR has more commits than GitHub lists; at least {count} earlier review(s) were counted"
        ),
    }))
}

/// Ask for a human instead of reviewing: dismiss Cururu's earlier approval
/// (it was for another head), post the notice and report the triage check.
/// Returns the decision when auto-approval is enabled.
pub async fn escalate(
    config: &AppConfig,
    source_control: &dyn ScmProvider,
    veto: Veto,
) -> anyhow::Result<Option<Decision>> {
    let head = source_control.fetch_head_sha().await?;
    let language = &config.review.language;
    let mut decision = auto_approval::needs_human_without_review(config, &head, veto);
    if config.auto_approval.enabled
        && let Err(error) = source_control.dismiss_stale_auto_approvals(&head).await
    {
        tracing::warn!(%error, "could not dismiss stale Cururu auto-approvals");
        decision.vetoes.push(Veto::StaleApprovalNotDismissed {
            detail: error.to_string().chars().take(300).collect(),
        });
    }
    if let Err(error) = source_control
        .upsert_auto_approval_notice(&render_notice(&decision, language))
        .await
    {
        tracing::warn!(%error, "could not post the review-limit notice");
        // Without auto-approval there is no triage check either: failing here
        // is the only way a person learns that this push was not reviewed.
        if !config.auto_approval.enabled {
            return Err(error).context(
                "could not post the review-limit notice and no other channel would notify a human",
            );
        }
    }
    if !config.auto_approval.enabled {
        return Ok(None);
    }
    auto_approval::report_without_review(source_control, &decision, language).await;
    Ok(Some(decision))
}

fn render_notice(decision: &Decision, language: &str) -> String {
    let pt = language.to_ascii_lowercase().starts_with("pt");
    let mut out = format!(
        "{}\n<!-- cururu:auto-approval:head={} -->\n### {}\n\n",
        auto_approval::NOTICE_MARKER,
        decision.head_sha,
        if pt {
            "👀 Precisa de review humano"
        } else {
            "👀 Needs human review"
        }
    );
    for veto in &decision.vetoes {
        let _ = writeln!(out, "- {}", auto_approval::describe(veto, language));
    }
    let _ = write!(
        out,
        "\n{}\n",
        if pt {
            format!(
                "Commit `{}` não foi revisado. Isto não é uma aprovação nem uma reprovação.",
                decision.head_sha
            )
        } else {
            format!(
                "Commit `{}` was not reviewed. This is neither an approval nor a rejection.",
                decision.head_sha
            )
        }
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review_usage::{UsageHistory, UsageRecord};
    use std::sync::Mutex;

    #[derive(Default)]
    struct LimitScm {
        records: Vec<UsageRecord>,
        incomplete: bool,
        history_fails: bool,
        notices_fail: bool,
        notices: Mutex<Vec<String>>,
        dismissed: Mutex<Vec<String>>,
        checks: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl ScmProvider for LimitScm {
        async fn fetch_head_sha(&self) -> anyhow::Result<String> {
            Ok("new-head".into())
        }
        async fn fetch_diff_with_limit(&self, _: usize) -> anyhow::Result<(String, bool)> {
            Ok((String::new(), false))
        }
        async fn review_usage_history(&self) -> anyhow::Result<UsageHistory> {
            anyhow::ensure!(!self.history_fails, "checks unavailable");
            Ok(UsageHistory {
                records: self.records.clone(),
                complete: !self.incomplete,
            })
        }
        async fn dismiss_stale_auto_approvals(&self, head: &str) -> anyhow::Result<usize> {
            self.dismissed.lock().unwrap().push(head.into());
            Ok(1)
        }
        async fn upsert_auto_approval_notice(&self, body: &str) -> anyhow::Result<()> {
            anyhow::ensure!(!self.notices_fail, "notice API unavailable");
            self.notices.lock().unwrap().push(body.into());
            Ok(())
        }
        async fn create_status_check(
            &self,
            _name: &str,
            _head: &str,
            _conclusion: &str,
            title: &str,
            _summary: &str,
        ) -> anyhow::Result<()> {
            self.checks.lock().unwrap().push(title.into());
            Ok(())
        }
    }

    fn record(run: &str, no_model_call: bool) -> UsageRecord {
        let mut record = UsageRecord::new(run, "h", None);
        record.no_model_call = no_model_call;
        record
    }

    #[tokio::test]
    async fn persisted_runs_count_even_when_the_checks_are_gone() {
        let mut config = AppConfig::from_local_env().unwrap();
        config.review.max_reviews_per_pr = 2;
        let scm = LimitScm::default();
        let one = [record("persisted-1", false)];
        assert_eq!(
            reached_with(&config, &scm, &one).await.unwrap(),
            None,
            "one persisted run is below the limit"
        );
        let two = [record("persisted-1", false), record("persisted-2", false)];
        assert!(matches!(
            reached_with(&config, &scm, &two).await.unwrap(),
            Some(Veto::ReviewLimitReached { count: 2, max: 2 })
        ));
        // A carried-over run did not call the model and does not count.
        let carried = [
            record("persisted-1", false),
            record("carried", true),
            record("carried", true),
        ];
        assert_eq!(reached_with(&config, &scm, &carried).await.unwrap(), None);
    }

    #[tokio::test]
    async fn only_paid_reviews_count_and_the_limit_asks_for_a_human() {
        let mut config = AppConfig::from_local_env().unwrap();
        config.review.language = "en".into();
        let scm = LimitScm {
            // Two paid runs (one recorded twice) and one carried over.
            records: vec![
                record("1", false),
                record("1", false),
                record("2", false),
                record("3", true),
            ],
            ..LimitScm::default()
        };
        assert_eq!(
            reached(&config, &scm).await.unwrap(),
            None,
            "off by default"
        );
        config.review.max_reviews_per_pr = 3;
        assert_eq!(reached(&config, &scm).await.unwrap(), None);
        config.review.max_reviews_per_pr = 2;
        assert_eq!(
            reached(&config, &scm).await.unwrap(),
            Some(Veto::ReviewLimitReached { count: 2, max: 2 })
        );
        // An incomplete history is only a floor: the limit holds.
        let partial = LimitScm {
            records: vec![record("1", false)],
            incomplete: true,
            ..LimitScm::default()
        };
        assert!(matches!(
            reached(&config, &partial).await.unwrap(),
            Some(Veto::ReviewHistoryUnavailable { detail }) if detail.contains("at least 1")
        ));
        // An unreadable history also holds the limit.
        let failing = LimitScm {
            history_fails: true,
            ..LimitScm::default()
        };
        assert!(matches!(
            reached(&config, &failing).await.unwrap(),
            Some(Veto::ReviewHistoryUnavailable { .. })
        ));

        config.auto_approval.enabled = true;
        let veto = reached(&config, &scm).await.unwrap().unwrap();
        let decision = escalate(&config, &scm, veto).await.unwrap().unwrap();
        assert!(!decision.approved);
        assert_eq!(
            decision.vetoes,
            [Veto::ReviewLimitReached { count: 2, max: 2 }]
        );
        assert_eq!(*scm.dismissed.lock().unwrap(), ["new-head"]);
        let notice = scm.notices.lock().unwrap()[0].clone();
        assert!(
            notice.contains("comment `/cururu review` to review again"),
            "{notice}"
        );
        assert!(
            notice.contains("Commit `new-head` was not reviewed"),
            "{notice}"
        );
        assert_eq!(*scm.checks.lock().unwrap(), ["Needs human review"]);
    }

    #[tokio::test]
    async fn a_failed_notice_fails_the_escalation_without_auto_approval() {
        let mut config = AppConfig::from_local_env().unwrap();
        config.review.language = "en".into();
        let scm = LimitScm {
            notices_fail: true,
            ..LimitScm::default()
        };
        let error = escalate(&config, &scm, Veto::ReviewLimitReached { count: 2, max: 2 })
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("could not post the review-limit notice"),
            "{error:#}"
        );
        // With auto-approval, the triage check is a second confirmed channel.
        config.auto_approval.enabled = true;
        assert!(
            escalate(&config, &scm, Veto::ReviewLimitReached { count: 2, max: 2 })
                .await
                .is_ok()
        );
        assert_eq!(*scm.checks.lock().unwrap(), ["Needs human review"]);
    }
}
