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

## Before you enable it: require CI

Make your CI checks **required** on the default branch (branch protection or a
ruleset) before switching to `mode = "enforce"`. When a push only merges the
base branch (or rebases) and the PR's patches are unchanged, Cururu carries its
earlier review over and approves again **without** a model call: nobody, not
Cururu and not a person, reviews the PR together with the code that just
arrived from the base. If that code renamed something the PR uses or changed a
behavior it relies on, only your tests catch it, and only a required check
keeps the PR from merging meanwhile. The same holds for files carried over by
`rereview = "changed_files"`. Keep `Cururu triage` and CI both required, or
comment `/cururu review --full` when a base update is risky.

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

Notifications: in observe mode the `auto_approval` output is `needs_human` on
every PR, because nothing is approved. Base chat notifications on
`auto_approval_verdict`, as the examples under *Integrations* do; a job that
tests `auto_approval == 'needs_human'` messages your channel for every PR
during the observation.

## Cost across pushes

Auto-approval decides on the whole PR at the current head, so by default every
push whose patches changed pays a complete review. Two things lower that:

- **Pushes that change no patch** (merging the base branch, a rebase) carry the
  last verified review over without a model call when the review context is
  also unchanged; see *New commits* below. This is always on.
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
`auto_approval=needs_human`), so your notification step can ask a person. A
rebase or force-push rewrites the commits and drops their checks, so each paid
run is also persisted per PR: the App keeps it in its store and the Action posts
a hidden marker comment. Checks remain the fallback for runs recorded before
this. When the earlier reviews cannot be counted at all (the checks API fails
and there is no persisted marker, or the PR has more commits than GitHub lists
and no marker), the limit holds too, with reason `review_history_unavailable`.
This favors the budget over coverage: a
transient GitHub API failure (an error or an exhausted rate limit) also turns
that push into a "needs human review" notice instead of a review. A collaborator
with write access can comment `/cururu review` to force one; it skips the
cap check. The cap is checked before each run, so two
automatic runs that start at the same time on one PR can both pass it; the
Action's per-PR `concurrency` group prevents that, and with the App the excess
is bounded by simultaneous deliveries.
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
  when that is known. The same list is the `human_review_paths` output. The
  full review is published as usual: directly, or after the separate approval
  when `publication.require_approval` is on. The `Cururu triage` check is
  neutral.
- **New commits:** Cururu dismisses its own earlier approval and decides again.
  When no file's patch on the PR diff changed since the last review (a push
  that only merged the base branch, or a rebase) and the repository context
  the model saw is unchanged, that review is carried over without a model
  call: the rules are evaluated again at the new head and the approval is
  renewed or the notice repeated. Only a review recorded for the same policy
  is carried over, files that had a blocking finding are always reviewed
  again, and a file that leaves the diff or a context file that changed at the
  base forces a complete review. The new base code is not reviewed with the
  PR, so this relies on required CI (see *Before you enable it*). Comment
  `/cururu review --full` to review everything.
- **Approval refused by GitHub:** for example when GitHub Actions may not
  approve pull requests. The decision becomes "needs human review" and the
  notice explains the setting to change: *Settings → Actions → General → Allow
  GitHub Actions to create and approve pull requests*, or use the Cururu GitHub
  App with Pull requests (write). Whether an approval by Actions counts toward
  required reviewers depends on your branch protection.

## Integrations: notifications and merge gates

Cururu does not talk to chat tools. It exposes its decision as Action outputs
and, for the GitHub App, as the `Cururu triage` check; wire them to the channel
you use.

### Action outputs

These outputs are a stable contract: values are only added, never renamed,
within a major version. Every review run writes all of them.

| Output | Values | Meaning |
|---|---|---|
| `auto_approval` | `approved`, `needs_human`, `disabled`, `not_evaluated` | What happened. Never `approved` in observe mode. `not_evaluated` when the diff was over the limit. |
| `auto_approval_verdict` | same | What the policy decided, in enforce or observe mode. |
| `auto_approval_mode` | `enforce`, `observe` | The mode read from the trusted configuration. |
| `auto_approval_reasons` | JSON array | One `{code, message, ...}` per reason, `message` in the configured language. Codes: `blocked_path`, `rule_requires_human`, `outside_allowed_paths`, `not_reviewed`, `unreviewable`, `unparsed_path`, `unconfirmed_coverage`, `truncated_diff`, `dropped_findings`, `too_many_files`, `too_many_lines`, `incomplete_coverage`, `finding`, `analysis_not_passed`, `quality_gate_failed`, `approval_not_permitted`, `stale_approval_not_dismissed`, `review_limit_reached`, `review_history_unavailable`, `observe_mode`. Empty when approved. |
| `human_review_paths` | JSON array of paths | The files a person should read first; empty when approved. |
| `pr_url` | URL | The pull request. |
| `review_status` | `completed`, `pending_approval`, `not_approvable`, `skipped_diff_limit`, `skipped_review_limit`, `incomplete` | Whether a review was published, is waiting for publication approval, or did not run. |
| `quality_gate`, `quality_gate_passed` | `disabled`/`passed`/`failed`/`not_run`, `true`/`false` | The `policy.fail_on` gate. |
| `findings_count`, `critical_count` … `low_count`, `highest_severity` | numbers, severity | Published findings. |

Expose the ones you use in the review job's `outputs:` (as
`${{ steps.review.outputs.<name> }}`; `docs/examples/cururu-review.yml` already
lists the auto-approval ones) and read them in another job. The workflow needs
`checks: write` and `pull-requests: write`; the notification job needs no
token permissions. Keep webhook URLs and bot tokens in secrets, pass outputs
through `env:` (never `${{ }}` inside `run:`), and build JSON with `jq`:
reasons contain text the model wrote.

### Discord (or any incoming webhook)

```yaml
  notify:
    needs: review
    if: ${{ !cancelled() && needs.review.outputs.auto_approval_verdict == 'needs_human' }}
    runs-on: ubuntu-latest
    permissions: {}
    steps:
      - name: Ask for a human review
        env:
          WEBHOOK_URL: ${{ secrets.REVIEW_WEBHOOK_URL }}
          PR_URL: ${{ needs.review.outputs.pr_url }}
          REASONS: ${{ needs.review.outputs.auto_approval_reasons }}
          PATHS: ${{ needs.review.outputs.human_review_paths }}
        run: |
          message="$(jq -rn --arg url "$PR_URL" --argjson reasons "$REASONS" --argjson paths "$PATHS" '
            "Human review needed: \($url)\n"
            + ($reasons | map("- " + .message) | join("\n"))
            + (if ($paths | length) > 0 then "\nStart with: " + ($paths[:10] | join(", ")) else "" end)')"
          jq -n --arg content "${message:0:1900}" '{content: $content}' \
            | curl --fail --silent --show-error --connect-timeout 10 --max-time 30 \
              -H 'Content-Type: application/json' -d @- "$WEBHOOK_URL"
```

For Slack, send `{text: $content}` to a Slack incoming webhook instead.

### Telegram

Create a bot with @BotFather, add it to the group, and store the bot token and
the chat id as secrets:

```yaml
  notify-telegram:
    needs: review
    if: ${{ !cancelled() && needs.review.outputs.auto_approval_verdict == 'needs_human' }}
    runs-on: ubuntu-latest
    permissions: {}
    steps:
      - name: Ask for a human review
        env:
          TELEGRAM_TOKEN: ${{ secrets.TELEGRAM_BOT_TOKEN }}
          TELEGRAM_CHAT_ID: ${{ secrets.TELEGRAM_CHAT_ID }}
          PR_URL: ${{ needs.review.outputs.pr_url }}
          REASONS: ${{ needs.review.outputs.auto_approval_reasons }}
          PATHS: ${{ needs.review.outputs.human_review_paths }}
        run: |
          message="$(jq -rn --arg url "$PR_URL" --argjson reasons "$REASONS" --argjson paths "$PATHS" '
            "Human review needed: \($url)\n"
            + ($reasons | map("- " + .message) | join("\n"))
            + (if ($paths | length) > 0 then "\nStart with: " + ($paths[:10] | join(", ")) else "" end)')"
          curl --fail --silent --show-error --connect-timeout 10 --max-time 30 \
            --data-urlencode "chat_id=$TELEGRAM_CHAT_ID" \
            --data-urlencode "text=${message:0:4000}" \
            "https://api.telegram.org/bot${TELEGRAM_TOKEN}/sendMessage" > /dev/null
```

Variations:

- The examples test `auto_approval_verdict`, not `auto_approval`. In observe
  mode Cururu approves nothing, so `auto_approval` is `needs_human` on **every**
  PR: a notification on `auto_approval == 'needs_human'` would message the
  channel for all of them. `auto_approval_verdict` is what the policy decided,
  so the same job asks only about the PRs it would have sent to a person, in
  both modes (a refused approval is `needs_human` in both outputs).
- To compare during observation, notify on
  `auto_approval_verdict == 'approved'` instead (the PRs Cururu would have
  approved), or leave notifications off until you switch to `enforce`.
- With auto-approval disabled, `review_status == 'skipped_review_limit'` still
  tells you that a PR reached `review.max_reviews_per_pr`.

### GitHub App

The App reports the same decision through the `Cururu triage` check (title
`Auto-approved`, `Needs human review`, or `Observe mode: …`; the reasons and
the reading guide are in its summary). A repository workflow can react to it:

```yaml
on:
  check_run:
    types: [completed]
jobs:
  notify:
    if: github.event.check_run.name == 'Cururu triage' && github.event.check_run.conclusion == 'neutral'
    # ... send github.event.check_run.output.summary and html_url as above
```

### Merge gates and auto-merge

- Cururu's approval is a real GitHub approval. If a ruleset only requires one
  approval, Cururu's can be enough on its own: read your policy and your branch
  rules together.
- With auto-merge enabled, a PR that Cururu approves can merge without anyone
  doing anything. Decide per path whether that is acceptable, and use
  `approve = false` rules (or `blocked_paths`) for the paths where it is not.
- Make `Cururu triage` (or your own gate on its outputs) a required check only
  after the observe period; until it is required, a PR can merge whatever it
  says. Your CI checks must be required before you enforce: a carried-over
  approval after a base merge is checked against the new base only by CI.
- Text in a pull request can sway the model into not reporting a problem, and
  fewer findings means approval. The model can only block, never approve, but
  keep paths where you always want a person out of reach of the review result:
  `approve = false` rules and `blocked_paths` cannot be lifted by any finding.
- Carry-over and verification re-reviews trust the file state Cururu records
  in its own summary comments. With the GitHub App that identity is the App;
  with the Action it is the workflow token's (`github-actions[bot]`), so treat
  anyone who can run workflows with write permissions in the repository as
  able to approve as that identity, which is true without this feature too.
- Keep your existing tests, analyzers and required reviewers; Cururu can miss
  bugs and security problems.
