# Auto-approval (opt-in)

Cururu can approve a pull request on its own when the change is clearly low
risk, and ask for a human reviewer otherwise. It is **disabled by default**.
Run `cururu setup auto-approval` to preview a starting policy and check the
repository requirements; `cururu setup auto-approval --write` appends it to
`.cururu.toml` after an interactive confirmation. `cururu status` lists what is
enabled. The policy can be defined once for an organization through the shared
configuration (`[config] base`).

```toml
[auto_approval]
enabled = true
allowed_paths = ["docs/**", "**/*.md"]          # every changed file must match (empty = any)
blocked_paths = ["**/payments/**", ".github/**"] # any match needs a human
max_changed_files = 20
max_changed_lines = 400
block_on = "low"                                  # findings at or above this block
```

## Per-path rules

`allowed_paths`, `blocked_paths` and `block_on` apply to the whole PR. Rules
say what changes to some paths need, so a large PR that only touches low-risk
code can still be approved while one sensitive file always needs a person:

```toml
[auto_approval]
enabled = true
allowed_paths = []            # any path, subject to the rules below
max_changed_files = 120       # large PRs are in scope
max_changed_lines = 4000
block_on = "low"

[[auto_approval.rules]]
purpose = "Auth, billing and CI take a person"
paths = ["src/auth/**", "src/billing/**", ".github/**"]
approve = false               # never approved by Cururu

[[auto_approval.rules]]
purpose = "Docs: only medium or worse blocks"
paths = ["docs/**"]
block_on = "medium"
```

- `approve = false`: a change to any matching path (including the source of a
  rename or deletion) needs a human. The reason names the rule's `purpose`, the
  first path and how many more matched, once per rule.
- `block_on`: findings in matching paths block at or above this severity
  instead of the global `block_on`. When several rules match a path, the
  strictest wins. `policy.fail_on` still applies everywhere.
- A rule must set `approve = false` or `block_on`; unknown keys are rejected.
- Rules from a shared base (`[config] base`) are kept, and a repository's own
  rules are added to them: a repository cannot drop an organization's rule
  (it can still disable auto-approval).

For PRs this large also raise `review.max_diff_bytes` (a diff over it is not
reviewed and never approved) and consider `rereview = "changed_files"` below.

## Start in observe mode

```toml
[auto_approval]
enabled = true
mode = "observe"   # default "enforce"
```

In observe mode Cururu evaluates the policy on every review and reports what it
**would** decide (the `Cururu triage` check, the notice on the PR and the
`auto_approval_verdict` output) but approves nothing; every PR keeps needing
its usual reviewers. `cururu setup auto-approval` writes a policy in observe
mode. After a week or two, compare the recorded decisions with what your
reviewers did on the merged PRs: pay most attention to PRs the policy would
have approved that a reviewer had to change, and tighten the rules for those
before you switch to `mode = "enforce"`. Switching modes does not discard the
reviews already recorded.

## Cost across pushes

Auto-approval decides on the whole PR at the current head, so by default every
push whose patches changed pays a complete review. Two things lower that:

- **Pushes that change no patch** (merging the base branch, a rebase) carry the
  last verified review over without a model call; see *New commits* below.
  This is always on.
- **Verification re-reviews** (opt-in): after the author fixes what Cururu
  asked for, only the files whose patch changed are sent again.

```toml
[auto_approval]
rereview = "changed_files"   # default "full"
full_review_every = 5        # every 5th review is complete (default 5)
```

A verification re-review can approve only on top of a **verified** review: one
recorded under the same policy, whose state lists only the files it covered
without a blocking finding (at or above `block_on`, or `policy.fail_on` when it
is stricter), analyzer finding, dropped finding or cut patch. Every file
outside that list (new, changed, or flagged before) is sent again; every rule
is still evaluated on the whole PR. Each sent file carries a note with the
places where the names it defines appear in the files that were not sent, so a
change that breaks a caller elsewhere can still be reported. The model does
not see the unchanged files themselves, so keep CI and analyzers required in
branch protection: a semantic break in an unchanged file that no test catches
can go unnoticed until the next complete review. A complete review still runs
on the first review, when the policy changed, every `full_review_every`
reviews, when every file changed, and on `/cururu review --full`.

On a PR with 60 files where the author fixes 3 of them, a re-review sends those
3 files instead of the whole diff (several chunks).

To cap a PR that keeps going around a fix-and-review loop, set
`[review] max_reviews_per_pr`: after that many automatic reviews that called
the model, a push is not reviewed. Cururu withdraws its own earlier approval,
posts the "needs human review" notice with reason `review_limit_reached`, and
reports it in the outputs (`review_status=skipped_review_limit`,
`auto_approval=needs_human`), so your notification step can ask a person.
`/cururu review` still runs a review.

## How it decides

Every rule must pass on the **whole pull request at the reviewed head**:

- each changed path (including the source of a rename or deletion) is allowed
  and not blocked;
- no changed file was excluded from review (`review.ignore`);
- the file and line limits hold, and the review covered every file;
- no finding is at or above `block_on`; an unknown severity also blocks;
- when analyzer evidence is enabled, it passed.

The model never approves on its own; its findings can only block. Anything
uncertain (diff over the limit, truncated or failed review) means no approval.
If an earlier review commented and the author fixed it, the next review of the
new head approves only when it finds nothing blocking and the change still
meets every rule.

## What it does

- **Approved:** Cururu submits an `APPROVE` review bound to the head, publishes
  its review and summary directly (when `publication.require_approval` is on,
  the repository's auto-approval opt-in replaces that per-review approval), and
  reports a successful `Cururu triage`
  check. It never merges and never bypasses branch protection.
- **Needs a human:** Cururu posts one short notice, in the configured language,
  listing the reasons and no code. On a PR with more files than the reasons
  name, it ends with **Where to look**: the files a person should read first
  (protected paths and rules, files with blocking findings, files not fully
  reviewed) and how many others Cururu reviewed without a blocking finding,
  when that is known. The same list is the `human_review_paths` output. The full review is published as usual:
  directly, or after the separate approval when `publication.require_approval`
  is on. The `Cururu triage` check is neutral.
- **New commits:** Cururu dismisses its own earlier approval and decides again.
  When no file's patch on the PR diff changed since the last review (a push
  that only merged the base branch, or a rebase), that review is carried over
  without a model call: the rules are evaluated again at the new head and the
  approval is renewed or the notice repeated. Only a review recorded for the
  same policy is carried over, and files that had a blocking finding are
  always reviewed again. Comment `/cururu review --full` to review everything.
- **Approval refused by GitHub:** for example when GitHub Actions may not
  approve pull requests. The decision becomes "needs human review" and the
  notice explains the setting to change: *Settings → Actions → General → Allow
  GitHub Actions to create and approve pull requests*, or use the Cururu GitHub
  App with Pull requests (write). Whether an approval by Actions counts toward
  required reviewers depends on your branch protection.

## Workflow outputs

The Action exposes `auto_approval` (`approved`, `needs_human`, `disabled`,
`not_evaluated`: what happened; in observe mode it is never `approved`),
`auto_approval_verdict` (the same values, but what the policy decided, in
either mode), `auto_approval_mode` (`enforce` or `observe`),
`auto_approval_reasons` (JSON array with `code` and a localized `message`; in
observe mode it also has `observe_mode`) and `pr_url`. Cururu does not talk to chat tools; wire the
outputs to the channel you use. The workflow needs `checks: write` and
`pull-requests: write`. Example job for an incoming webhook (Discord-style;
adapt the payload for Slack, Telegram or others):

```yaml
  notify:
    needs: review
    if: ${{ !cancelled() && needs.review.outputs.auto_approval == 'needs_human' }}
    runs-on: ubuntu-latest
    steps:
      - name: Ask for a human review
        env:
          WEBHOOK_URL: ${{ secrets.REVIEW_WEBHOOK_URL }}
          PR_URL: ${{ needs.review.outputs.pr_url }}
          REASONS: ${{ needs.review.outputs.auto_approval_reasons }}
        run: |
          message="$(jq -r --arg url "$PR_URL" \
            '"Human review needed: \($url)\n" + (map("- " + .message) | join("\n"))' <<<"$REASONS")"
          jq -n --arg content "$message" '{content: $content}' \
            | curl --fail --silent --show-error --connect-timeout 10 --max-time 30 \
              -H 'Content-Type: application/json' -d @- "$WEBHOOK_URL"
```

Add `auto_approval`, `auto_approval_verdict`, `auto_approval_reasons` and `pr_url` to the review job's
`outputs:` (as `${{ steps.review.outputs.<name> }}`) to use them in other jobs.
The GitHub App reports the same decision through the `Cururu triage` check,
which a repository workflow can react to with a `check_run` trigger.
