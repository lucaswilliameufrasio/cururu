# Changelog

All notable changes to this project will be documented in this file.

## [6.13.1] - 2026-12-28

### Bug Fixes

- *(output)* Say what each model's cost paid for

### Chores

- Pin v6.13.0 OCI digest

## [6.13.0] - 2026-12-27

### Upgrade notes

- New `[review].strategy`: `independent` adds a second model that reviews the
  same change and merges the findings both share, so more problems are
  reported in the first review. Its model goes in
  `[review.reviewers].secondary`; choose another model family. Opt-in: the
  default stays `single` and nothing changes without it.
- `adversarial` and `consensus`, which also try to refute findings, are
  experimental: they refuted nothing in the benchmark
  (`docs/review-quality.md`).

### Chores

- Pin v6.12.1 OCI digest

### Documentation

- Open the README with what the project is and why
- Tell where the Cururu name comes from
- *(agents)* Find the existing business rule before coding

### Features

- *(review)* Add independent, adversarial and consensus strategies
- *(api-review)* Report the review strategy in the JSON receipt

## [6.12.1] - 2026-12-23

### Bug Fixes

- *(summary)* Split usage by model and clarify the model choice
- *(analyzers)* Exact paths no longer fail with the 20000-entry limit in a large working tree

### Chores

- Pin v6.12.0 OCI digest

## [6.12.0] - 2026-12-21

### Upgrade notes

- New `critical_model` and `critical_paths` in `[review.model_routing]`: the
  chunks of a PR that touch critical paths are reviewed with `critical_model`
  and the rest with the review's model, in one review. Opt-in; nothing
  changes without them. The route also applies with auto-approval or
  `fail_on`, and is skipped with an explicit `LLM_MODEL`/`llm_model`.


### Chores

- Pin v6.11.2 OCI digest

### Features

- *(routing)* Review critical paths with a stronger model in the same review

## [6.11.2] - 2026-12-20

### Upgrade notes

- A response with no content that hit the output-token limit (a reasoning
  model spending the whole budget) is no longer repeated up to five times at
  the same limit. It now counts as cut off: the review retries once with twice
  the limit, so fewer calls are billed and such reviews can succeed.


### Bug Fixes

- *(openai)* Treat empty output at the token limit as cut off, not transient

### Chores

- Pin v6.11.1 OCI digest

## [6.11.1] - 2026-12-20

### Upgrade notes

- The review summary now shows `**Reasoning effort:**` below the model when
  `reasoning_effort` is configured. Nothing changes when it is not set.


### Chores

- Pin v6.11.0 OCI digest

### Features

- *(summary)* Show the configured reasoning effort next to the model

## [6.11.0] - 2026-12-20

### Upgrade notes

- New optional `reasoning_effort` for OpenAI-compatible providers:
  `[provider].reasoning_effort`, `LLM_REASONING_EFFORT` or the Action input
  `llm_reasoning_effort` (`none`, `minimal`, `low`, `medium`, `high`, `xhigh`).
  When unset nothing is sent, so existing reviews are unchanged. `anthropic`
  and `bedrock` reject the setting instead of ignoring it.


### Chores

- Pin v6.10.1 OCI digest

### Features

- *(provider)* Configure reasoning effort for OpenAI-compatible providers

## [6.10.1] - 2026-12-19

### Upgrade notes

- CLI clarity release: prefer `--codebase-path` (old `--path` still works as an
  alias), hide the retired `agent-review` command from `--help`, and update
  command help for the shared source flags. No runtime behavior changes.


### Chores

- Pin v6.10.0 OCI digest

### Refactor

- *(cli)* Clarify source flags and hide retired command

## [6.10.0] - 2026-12-19

### Upgrade notes

- `prepare-review`, `api-review` and `review-local` now share one source
  selector: `--local`, `--files PATH...`, `--stdin`, `--codebase` (+ `--path`)
  and `--pr` (`api-review`/`review-local` default to local changes;
  `prepare-review` still requires an explicit source).
- `review-local` and `api-review` accept `--files` and `--stdin`, so a file or
  pasted snippet outside Git can be reviewed directly with
  `cururu review-local --files ./main.rs`. `--base`/`--head` remain local-only
  commit ranges.

### Chores

- Pin v6.9.0 OCI digest

### Features

- *(cli)* Share source flags across local review commands

## [6.9.0] - 2026-12-19

### Upgrade notes

- New global `--base-file <FILE>` flag and `CURURU_SHARED_CONFIG_FILE` let
  `print-config`, `status`, `prepare-review`, `review-local` and local
  `api-review` compose and validate a shared configuration TOML from a local
  checkout, without a token or network. `cururu status` also loads and
  validates the shared base when a token is available, reporting when it was
  not loaded.

### Bug Fixes

- *(status)* Validate shared base models when available

### Chores

- Pin v6.8.0 OCI digest

### Features

- *(config)* Test a local shared base file without tokens

### Testing

- *(review-input)* Cover a single chunk model in assemble_review

## [6.8.0] - 2026-12-19

### Bug Fixes

- *(bedrock)* Require https, skip cache points on older Claude, never retry a billed timeout
- *(github)* Do not retry comment and published check creation
- *(routing)* Enforce allowed_models on every model call
- *(output)* Neutralize model markers and verify comment ownership
- *(provider)* Stop echoing free provider error text by default
- *(cli)* Stop auto-loading .env for all commands
- *(publication)* Recheck head before inline comments and page review list
- *(usage)* Trust only Cururu-owned check runs
- *(review-local)* Pass prompt via private file and bound runner output
- *(files)* Bound directory walks and never follow symlinks
- *(config)* Merge local layers without shared base instead of failing

### Chores

- Pin v6.7.0 OCI digest

### Documentation

- *(env)* Show the Bedrock settings in .env.example

### Features

- *(provider)* Add Amazon Bedrock through the Converse API
- *(bedrock)* Mark prompt-cache points for Amazon Ergo

### Upgrade notes

- Adds Amazon Bedrock as a provider (`CURURU_PROVIDER=bedrock`) through the
  native Converse API, with bearer API key or SigV4 credentials, prompt-cache
  points for supported model families, and credential redaction. No live
  Bedrock account call has been verified yet.
- Security and reliability fixes: neutralize model-written `<!--` markers and
  enforce bot-login comment ownership; enforce `allowed_models` before every
  model call; stop auto-loading `.env`; attempt comment/check creation once;
  recheck the PR head before inline publication and paginate review lists; count
  only Cururu-owned check runs; harden `review-local` (private prompt file,
  bounded output, last valid JSON); bound directory walks and skip symlinks;
  and merge local config layers when a shared base is unavailable.

## [6.7.0] - 2026-12-19

### Upgrade notes

- Review sources `local`, `codebase` and the new `files` source never require
  or inspect a GitHub token, network or the `origin` remote; only `source: pr`
  uses GitHub. A configured shared base is loaded only with an explicit
  `CURURU_SHARED_CONFIG_TOKEN`; otherwise the local `.cururu.toml` is used and
  a warning is reported. Unavailable repository/hosted context (prior
  feedback, resolved threads, repository URL) is skipped with a warning.
- `cururu prepare-review --files <path>...`/`--stdin` and MCP
  `source: "files"` review standalone files, directories, globs or a pasted
  snippet as existing code; `cururu review-local` runs a local review through
  `opencode run` without publishing.
- A repository `.cururu.toml` with only `[[review.model_routing.rules]]`
  inherits `allowed_models` from the shared base; `print-config` and `status`
  validate models before CI; `assemble_review` preserves chunk models (`mixed`
  when chunks differ).
- Local preparation refuses unmerged Git index entries and reports conflict
  markers in added lines in `warnings`. Unparseable model responses log the
  failure kind, field, size, finish reason, output tokens and effective model
  without echoing response content.

### Bug Fixes

- Harden auto-approval, incremental review and publication
- Address cururu review of the hardening patch
- Fail closed on legacy incremental markers
- *(review-input)* Load local range context from the base tip
- *(review-input)* Pin local context to the prepared revision
- *(review-input)* Keep findings that also fail non-anchor validation
- *(review-input)* Bind codebase exclusions to the snapshot
- *(review-input)* Count both attempts when a chunk is retried
- *(review-input)* Report cut-off retry usage as incomplete
- *(review-input)* Do not cut a reviewable line for optional notes
- *(output)* Say when the partial-review lists are abbreviated
- *(setup)* Reject --sample above one API page
- *(setup)* Stop claiming every sampled PR fits when some do not
- *(setup)* Do not present an inherited policy as disabled in status
- *(setup)* Compare sampled PRs with the effective shared limits
- *(review-scenarios)* Fail on an unknown --only scenario
- *(review-scenarios)* Require the multi-chunk fixture to split
- *(review-scenarios)* Require a successful assemble_review result
- *(app)* Re-present a candidate whose check was never created
- *(app)* Let an expired pending candidate be presented again
- *(prior-feedback)* Keep findings when the resolved thread's code changed
- *(github)* Do not reuse an older schedule state after a state-less summary
- *(github)* Count a human reply from the account that published the finding
- *(github)* Honor an explicitly requested check name from another app
- *(github)* Keep usage totals within their change request
- *(github)* Page through candidate checks before reporting totals
- *(hosted-approval)* Only offer the candidate of the requested change request
- *(hosted-publication)* Keep the published check within GitHub's text limit
- *(review-limit)* Fail when the escalation notice cannot be posted
- *(prior-feedback)* Keep an oversized thread's root and newest reply
- *(ci)* Stop a delayed publication from cancelling a newer review
- *(action)* Pin the container image by its manifest digest
- *(engine)* Keep the canonical prompts inside the library crate
- *(app)* Bind a codebase candidate to the issue it answers
- *(analysis)* Mark a failing check even when it only emits notices
- *(ci)* Check the commenter's write access before the concurrency group
- *(ci)* Recheck the PR state before reviewing and publishing
- *(ci)* Propagate the write-access denial to the gate output
- *(ci)* Keep a transient API failure from looking like a closed PR
- *(hosted)* Identify the candidate by its header, not any preview line
- *(codebase)* Read blobs within the remaining codebase.max_bytes budget
- *(codebase)* List submodule gitlinks as not reviewed
- *(review-usage)* Persist paid runs per change request
- *(review-usage)* Only trust Cururu's own marker comments
- *(app)* Record paid review runs even when the review fails
- *(cli)* Record paid review runs on error paths
- *(review-usage)* Keep the usage tracker clippy-clean
- *(review-input)* Preserve chunk models in assemble_review
- *(review-input)* Refuse unmerged conflicts or warn on marker lines
- *(provider)* Describe unparseable model responses safely
- *(config)* Inherit model routing allowed_models from the shared base
- *(config)* Check routed models in print-config and status

### Chores

- Pin v6.6.0 OCI digest
- *(workflows)* Adopt Cururu v6.6.0

### Features

- *(files)* Review standalone files without token, network or origin
- *(cli)* Add review-local with an opencode runner

## [6.6.0] - 2026-12-04

### Upgrade notes

- New opt-in `[review.model_routing]` picks the review model per PR from
  `allowed_models` and ordered rules (`all_paths`, `max_changed_files`,
  `max_changed_lines`), for advisory reviews only. Without the section nothing
  changes. With it, `LLM_MODEL` / `llm_model` must be one of `allowed_models`,
  and summaries record the model in their hidden state, so the first review
  after enabling it is complete. See "Model routing" in the README.
- A rejected provider request (HTTP 400/401/402/403/404/413) now names the
  likely cause and the setting to change: a 402 or 403 on OpenRouter usually
  means missing credit for `provider.max_output_tokens` or a key spending
  limit, not an incompatible model. The provider's own error text is no longer
  quoted, because it can name internal hosts and reaches logs and check runs;
  only documented public error codes (such as `invalid_request_error`) are
  added. For a local diagnosis, `dry-run` and `api-review` repeat the text with
  `CURURU_SHOW_PROVIDER_ERRORS=1` outside CI.
- When an answer uses 90% or more of `provider.max_output_tokens`, the log
  warns with the reasoning share: reasoning models (Gemini, Kimi, GLM and
  others) usually need `16000` or more.
- MCP `source: pr` and the read-only CLI commands (`prepare-review --pr`,
  `api-review --pr`, `print-diff`, `dry-run`) now work with an existing
  GitHub CLI login: without `CURURU_SCM_TOKEN` or `GITHUB_TOKEN`, Cururu runs
  `gh auth token --hostname github.com`. Only for github.com (GitHub
  Enterprise or a custom API URL still needs an explicit token) and only for
  reading; publishing, approvals and auto-approval still require an explicit
  token. A `gh` call is stopped after 15 seconds.
- Analyzer evidence no longer reads Cururu's own `Cururu review` and
  `Cururu triage` checks, and `notice` annotations no longer mark the check
  runs as failed.
- The notification examples in docs/auto-approval.md now trigger on
  `auto_approval_verdict == 'needs_human'`. In observe mode `auto_approval` is
  `needs_human` on every PR, so a job copied from the 6.5.0 docs (which tested
  `auto_approval`) messages your channel for every PR while observing: switch
  it to `auto_approval_verdict`.
- Built with Rust 1.100.1; `jsonwebtoken` 12 and current minor dependency
  updates.

### Bug Fixes

- *(provider)* Explain rejected requests instead of a bare HTTP status
- *(review)* Warn when an answer nearly fills the output budget
- *(analysis)* Keep Cururu's checks and notices out of analyzer status
- *(provider)* Bound rejected-response reads and report only documented public error codes
- *(auth)* Use the gh token only for github.com, name the host and time out gh

### CI / Build

- Update setup-node, install-action and rust-toolchain pins
- *(dependabot)* Also update Cargo and docs-site dependencies

### Chores

- Pin v6.5.0 OCI digest
- *(workflows)* Adopt Cururu v6.5.0
- *(toolchain)* Move to Rust 1.100.1
- *(docs-site)* Update Astro to 7.4.14, pnpm to 12.25.1 and Node to 26.14.0

### Documentation

- *(auto-approval)* Notify on the verdict so observe mode does not flag every PR
- *(review)* Say that the review cap skips a push when GitHub fails
- *(review)* Only collaborators with write access can force a review

### Features

- *(review)* Opt-in model routing per PR
- *(provider)* Show the provider's error text on opt-in local runs
- *(auth)* Use GitHub CLI credentials for read-only PR reviews

## [6.5.0] - 2026-11-30

### Upgrade notes

- With auto-approval on, a push that changes no file's patch on the PR diff
  (merging the base branch, a rebase) no longer pays a complete review: the
  last review recorded for the same policy is carried over without a model
  call, and the rules are evaluated again at the new head. Summaries now record
  a verified file state for this (it leaves out files with a blocking finding,
  which are reviewed again). The first review after upgrading is complete.
  `fail_on` with `incremental = "changed_files"` gets the same carry-over.
  `/cururu review --full` still reviews everything. The new base code is not
  reviewed with the PR in that case: make CI checks required before relying
  on auto-approval.
- New `[auto_approval] mode = "observe"` evaluates the policy and reports what
  it would decide (triage check, notice, new `auto_approval_verdict` output)
  without approving. The default stays `"enforce"`, so existing policies keep
  approving; `cururu setup auto-approval` now writes new policies in observe
  mode. New outputs: `auto_approval_verdict`, `auto_approval_mode`.
- New `[auto_approval] rereview = "changed_files"` (opt-in, default `"full"`):
  after a verified review, a push re-reviews only the files whose patch
  changed, each with notes on where its names are used in the files not sent,
  and can still approve; every `full_review_every` reviews (default 5) is
  complete. Incremental reviews (`incremental = "changed_files"`) now carry the
  same notes.
- New `[[auto_approval.rules]]`: per-path `approve = false` (always a human,
  with the rule's `purpose` in the reasons) or `block_on` (strictest matching
  rule wins). Rules from a shared base are kept and the repository's are
  added. New reason code `rule_requires_human`.
- New `[review] max_reviews_per_pr` (default `0`, no limit): past that many
  automatic paid reviews on a PR, a push is not reviewed; Cururu withdraws its
  earlier approval and asks for a human (`review_status=skipped_review_limit`,
  reason `review_limit_reached`). When the earlier reviews cannot be counted,
  the push is not reviewed either (reason `review_history_unavailable`).
  `/cururu review` still runs. Usage markers now flag runs that made no model
  call.
- The "needs human review" notice and triage check now end with **Where to
  look** on large PRs: the files a person should read first and how many others
  were reviewed without a blocking finding. New output `human_review_paths`.
- docs/auto-approval.md documents the Action outputs as a stable contract (all
  reason codes), with notification examples for Discord, Slack and Telegram,
  the App's `check_run` route, and how approvals interact with rulesets and
  auto-merge.

### Bug Fixes

- *(auto-approval)* Hold the review cap on partial history and count guide files once
- *(auto-approval)* Address Cururu review of the large-PR changes
- *(auto-approval)* Fingerprint the findings policy and name an unknown review count
- *(auto-approval)* Keep re-review settings out of the fingerprint

### Chores

- Pin v6.4.0 OCI digest
- *(workflows)* Adopt Cururu v6.4.0

### Documentation

- *(auto-approval)* Document outputs as an integration contract
- *(auto-approval)* State whose recorded state carry-over trusts
- *(auto-approval)* Require CI before relying on carried-over approvals
- *(readme)* Explain how fail_on applies to a verification re-review

### Features

- *(auto-approval)* Carry over a verified review when no patch changed
- *(auto-approval)* Add observe mode
- *(auto-approval)* Re-review only changed files after a verified review
- *(auto-approval)* Add per-path rules
- *(review)* Cap automatic paid reviews per PR
- *(auto-approval)* Tell humans where to look on large PRs

### Performance

- *(review)* Build no chunks for a carry-over and bound the guide count

### Testing

- *(config)* Serialize environment readers with env-changing tests
- *(config)* Take the environment guard in every temp_env test

## [6.4.0] - 2026-11-26

### Upgrade notes

- Resolved threads beyond the prior-feedback budget are now sent as one-line
  summaries instead of being dropped, so the model stops reopening decisions
  already answered. This is on by default and adds up to 16 KB of input to
  every model call (each chunk) on PRs with many resolved threads. Tune it with
  `[review].prior_feedback_summary_bytes` (`0` drops them as in 6.3) and
  `[review].prior_feedback_max_resolved` (default and maximum 20).
- A hosted review whose prior feedback changed during the model call (someone
  replied to or resolved a thread) is now published, without findings on
  threads resolved meanwhile, instead of failing after the paid calls. It still
  fails when the reviewed code, context or analyzer evidence changed.
- `[policy] incremental = "changed_files"` (opt-in) re-reviews only the files
  whose PR patch changed since the last published review. `true` keeps its
  meaning: it only skips a head that was already reviewed and does not reduce
  the cost of new pushes. Auto-approval, `fail_on` and `/cururu review --full`
  always run a complete review.
- When more findings pass the policy than `max_findings`, the most severe and
  then most confident are kept (previously the first paths alphabetically).
- `prepare-review --local` and MCP local reviews now support `[config] base`
  (with `CURURU_SHARED_CONFIG_TOKEN` or the source-control token) and commit
  ranges (`--base`/`--head`; MCP `repository_path`, `base`, `head`). MCP
  refusals name the chunk, finding and field that failed.
- New `cururu install-skill` installs the cururu-review Agent Skill for Claude
  Code, Codex, opencode or Grok.

### Bug Fixes

- *(review)* Keep the strongest findings when max_findings cuts
- *(review)* Summarize resolved threads instead of dropping them

### Chores

- Pin v6.3.0 OCI digest
- *(workflows)* Adopt Cururu v6.3.0

### Features

- *(skill)* Distribute the Cururu review workflow to coding agents
- *(review)* Re-review only files whose patch changed

### Testing

- *(mcp)* Cover repository_path, commit ranges and detailed refusals
- Add review scenarios for reported failure modes

## [6.3.0] - 2026-11-23

### Upgrade notes

- Resolved review threads with a human reply now reach the model as recorded
  decisions (`[review].prior_feedback_resolved`, default `with_human_reply`).
  Set `with_reviewer_reply` to count only replies from people other than the
  PR author, or `none` to keep the 6.2 behavior.
- Workflows that require publication approval: add `closed` to the
  `pull_request_target` types and the `discard-pending` job from
  `docs/examples/cururu-review.yml`, so closing or merging a PR cancels a
  publication still waiting for approval. `cururu setup` writes the workflow
  only once, so existing workflows must be updated by hand. Runs already
  waiting on merged PRs can be cancelled with `gh run cancel <run id>`.

### Bug Fixes

- *(deps)* Update url to 2.5.9 for RUSTSEC-2026-0592
- *(review)* Suppress a decided finding only near the thread's line
- *(review)* Suppress a decided finding only when its code is provably unchanged
- *(review)* Anchor a decision at the comment's original line
- *(review)* Log only the count of suppressed findings

### CI / Build

- *(workflows)* Cancel pending Cururu work when the PR closes

### Chores

- Pin v6.2.2 OCI digest
- *(workflows)* Adopt Cururu v6.2.2

### Documentation

- Explain resolved threads as recorded decisions in prior feedback
- *(agents)* Keep private repository identifiers out of the public project

### Features

- *(github)* Send resolved threads with a human reply as recorded decisions
- *(config)* Let only non-author replies record a decision

### Testing

- *(review-quality)* A resolved decision is not reported again

## [6.2.2] - 2026-11-19

### Bug Fixes

- *(github)* Cut prior review feedback instead of failing the review
- *(github)* Count comment authors in the prior feedback budget
- *(github)* Keep truncate_chars within limits smaller than the mark
- *(github)* Query thread resolution only when a thread could be sent

### Chores

- Pin v6.2.1 OCI digest
- *(workflows)* Adopt Cururu v6.2.1

### Documentation

- Explain allowing pull_request_target for the Cururu workflow
- Run analyzers outside the pull_request_target workflow
- Analyzer evidence from PR builds is forgeable by the PR

## [6.2.1] - 2026-11-18

### Bug Fixes

- *(github)* Read PR discussion after the latest Cururu summary

### Chores

- Pin v6.2.0 OCI digest
- *(workflows)* Adopt Cururu v6.2.0

### Testing

- *(github)* A later Cururu notice does not replace the summary anchor

## [6.2.0] - 2026-11-17

### Bug Fixes

- *(release)* Attach dist-manifest.json without an artifact round trip
- *(config)* Reject any base_ref component ending in .lock

### Chores

- Pin v6.1.0 OCI digest
- *(workflows)* Adopt Cururu v6.1.0

### Features

- *(config)* Accept a branch or tag as the shared base_ref
- *(config)* Accept any Git branch name as base_ref and recommend a SHA

## [6.1.0] - 2026-11-17

### Bug Fixes

- *(release)* Stop the changelog generator from rewriting past releases
- *(review)* Index identifiers once and tighten definition detection
- *(review)* Count added lines that start with ++ in cross-chunk references
- *(review)* Close the known gaps of cross-chunk references

### Chores

- Pin v6.0.0 OCI digest
- *(workflows)* Adopt Cururu v6.0.0

### Documentation

- *(changelog)* Remove release commits and restore spacing in past entries

### Features

- *(review)* List where each chunk's definitions are used in other chunks

### Performance

- *(review)* Classify cross-reference mentions in one bounded pass

## [6.0.0] - 2026-11-16

### Breaking Changes

- [**breaking**] Make the per-review publication approval opt-in. Hosted
  reviews (Action and App) are now published as soon as they complete. To keep
  the v5 behaviour, set `[publication] require_approval = true` in the trusted
  `.cururu.toml` (or the shared base) and keep the `cururu-publish` environment
  with required reviewers.

### Bug Fixes

- Retry recording a published review's usage check
- Keep unsafe paths out of the codebase diff and bound the file count
- Show paths excluded by review.ignore in reports
- List review.ignore exclusions in the codebase issue
- Keep file names from redirecting report links
- Count characters, not bytes, against GitHub's body limit
- Explain the glob limit of a codebase command

### Chores

- Pin v5.2.0 OCI digest
- Adopt Cururu v5.2.0

### Features

- Review the committed codebase from the CLI and MCP
- Review the committed codebase and post the report as an issue
- Review the committed codebase from an issue command

### Refactor

- Extract the configured-API chunk review

### Testing

- Release the recorded checks lock before asserting

## [5.2.0] - 2026-11-15

### Bug Fixes

- Run git asynchronously with time and output bounds
- Validate context paths by component, allowing names with dots
- Keep removals with their replacement when splitting files
- Retry cut-off chunks with more output and drop unanchored findings

### Chores

- Pin v5.1.1 OCI digest
- Adopt Cururu v5.1.1

### Documentation

- Describe repository context in local reviews
- Record the first real-model quality runs
- Record the ReviewBench rerun of the cut-off pull requests
- Record the ReviewBench rerun with the fallbacks

### Features

- Load repository context for local reviews
- Ask for actionable, evidence-bound review comments

### Other

- Update Rust to 1.100.0 and compatible crates

### Testing

- Add synthetic review-quality scenarios and a real-model runner

## [5.1.1] - 2026-11-15

### Bug Fixes

- Bound the release download time in the ReviewBench image
- Split files larger than a chunk instead of aborting
- Leave binary and submodule changes out instead of aborting
- Retry inconsistent chunks and keep unconfirmed coverage
- Charge the diff budget per whole file when splitting
- List binary and submodule changes left out in the receipt
- Reserve the longest sub-hunk header when splitting hunks
- Report files cut by an over-long diff line as partially reviewed
- Keep a hunk whole when its line numbers would overflow

### Chores

- Pin v5.1.0 OCI digest
- Adopt Cururu v5.1.0

### Documentation

- Record the first offline ReviewBench run

### Features

- Add a ReviewBench agent adapter for the Cururu CLI

## [5.1.0] - 2026-11-13

### Bug Fixes

- Address review findings on path and line parsing
- Fail closed on analyzer findings and publish errors
- Never approve when an earlier approval stays active
- Revoke on unknown approval outcomes; keep file modes
- Revoke on any failure between approval and publication
- Honor the quality gate, escape model text, report success last
- Address review findings on retries and limit suggestions
- Report unreadable configuration in setup limits

### Chores

- Pin v5.0.1 OCI digest
- Adopt Cururu v5.0.1

### Documentation

- Cover diff, chunk and output-token limits in integration

### Features

- Raise the default model output limit to 8000 tokens
- Opt-in triage that approves low-risk PRs
- Guide auto-approval setup and show enabled features
- Show diff, chunk and model output limits in status
- Retry transient provider failures with bounded backoff
- Explain incomplete reviews with the setting to change
- Suggest diff and output-token limits from recent PRs

### Testing

- Cover approval, escalation, refusal and dismissal

## [5.0.1] - 2026-11-12

### Bug Fixes

- Build aarch64 macOS binaries on macos-15
- Stop unrelated PR comments from cancelling reviews
- Start comment reviews only for exact commands
- Validate comment commands in a gate job
- Create releases for existing tags without a target
- Always verify the existing release tag
- Publish only candidates that were stored
- Make the prepared candidate readable by later steps

### Chores

- Pin v5.0.0 OCI digest
- Adopt Cururu v5.0.0 and its approval flow

## [5.0.0] - 2026-11-11

### Breaking Changes

- [**breaking**] Require separate approval for each hosted publication

### Bug Fixes

- Update Cururu PR review action to v4.9.0
- Pin self-review to latest Cururu commit
- Satisfy CI clippy duration lint
- Bound evaluator calls and audit output
- Preserve SuggestedChange reexport
- Wrap quick start code to prevent scrolling
- Satisfy the pinned Rust 1.97 clippy lints

### CI / Build

- Track latest Cururu for self-review
- Update actions, Node 26.13.0 LTS, pnpm 12.18.0 and images

### Chores

- Pin v4.9.0 OCI digest
- Pin v4.9.0 OCI digest
- Bump the docker-actions group across 1 directory with 2 updates
- Install curated agent skills

### Documentation

- Keep SCM port in application
- Update base branch before creating feature branches

### Features

- Add optional Jev finding evaluator
- Add safe PR merge sequence workflow
- Gate remote reviews and cap evidence
- Share review agent contract
- Share OpenAI review adapter
- Expose canonical review prompt
- Share portable repository config parsing
- Accept bounded host-approved review context
- Carry approved review presentation preferences
- Admit approved normalized analysis evidence
- Add provider API review, MCP tools and diff-limit notice
- Post a summary per review with PR cost totals

### Other

- Update Rust to 1.99.1 and crates to latest majors
- Update astro to 7.4.8 and patch transitive advisories

### Refactor

- Extract review domain types to core crate
- Move diff domain types into core crate
- Move severity domain enums into core
- Move SCM review values into core
- Move quality gate evaluation into core
- Extract evaluator contracts into core
- Move judgment policy into core
- Extract static analysis result types
- Extract review context data types
- Extract finding consolidation helpers
- Extract review head consistency guard
- Extract review diff limit validation
- Move review candidate collection
- Extract diff chunking and anchor helpers
- Move unified diff parser
- Extract check-run finding mapping
- Extract SARIF finding mapping
- Centralize analysis report status
- Unify analysis path normalization
- Expose analysis manifest contract
- Add analysis manifest freshness check
- Map analysis manifests to report data
- Define analysis manifest schema version
- Share context path matching
- Share pure repository toml composition
- Share pure auto-context candidate rules
- Share pure review profile defaults
- Share pure SARIF parsing

### Testing

- Satisfy Rust 1.99 clippy assertions

## [4.9.0] - 2026-09-29

### Bug Fixes

- Harden provider-neutral code review
- Report provider costs accurately

### Chores

- Pin v4.8.0 OCI digest

### Documentation

- Pin v4.8.0 examples to OCI digest
- Use current release instructions
- Link showcase and current releases

### Features

- Add opt-in review recommendations
- Publish safe truncation diagnostics

### Refactor

- Preserve structured output failure reason

## [4.8.0] - 2026-09-27

### Bug Fixes

- Recover artifacts for an existing tag
- Discard pending review on submit failure

### Chores

- Pin v4.7.0 OCI digest
- Use v4.8.0 action in workflows

### Features

- Bind publishing to analyzed head SHA

## [4.7.0] - 2026-09-27

### Bug Fixes

- Deduplicate Cururu review workflow
- Version webhook path and add Tailscale access
- Isolate Tailscale and public Nginx ingress
- Explain responses without choices
- Address Cururu review findings
- Address remaining Cururu findings
- Harden release and proxy behavior
- Address remaining Cururu review findings
- Guard the inactive RSA dependency
- Bound verified artifact downloads
- Clear stale inline comments in summary mode
- Rate-limit collaborator mentions
- Avoid loading context for unrelated replies
- Restrict issue comments to pull requests
- Serialize container publishing
- Skip Dependabot private-base reviews
- Validate stable tags and use glob filters

### CI / Build

- Scope optional RSA advisory exception

### Chores

- Pin v4.6.0 OCI digest
- Bump taiki-e/install-action in the all-actions group

### Documentation

- Clarify private Tailscale validation path
- Explain draft review trigger policy
- Clarify credential sources by deployment mode

### Features

- Add self-hosted Cururu GitHub App and CLI
- Include GitHub discussion in follow-up reviews

## [4.6.0] - 2026-09-17

### Bug Fixes

- Refresh Cargo.lock to replace yanked chacha20 0.10.1
- Update rustls security patch
- Make analyzer evidence opt-in
- Make analyzer evidence opt-in

### CI / Build

- Automate release preparation and digest pinning
- Add sccache and buildx caching to speed up builds

### Chores

- Pin v4.5.0 OCI digest
- Sync Cargo.lock with v4.5.0

### Documentation

- Add Cururu integration guidance

## [4.5.0] - 2026-08-31

### CI / Build

- Skip cururu review when LLM_API_KEY is not configured

### Chores

- Pin v4.4.0 OCI digest
- Bump the all-actions group with 3 updates
- Bump the docker-actions group with 2 updates
- Release v4.5.0

### Documentation

- Add prompt injection threat model for hostile PRs
- Add architecture, glossary and ADR records

### Refactor

- Split module by domain

## [4.4.0] - 2026-08-19

### Features

- Ingest check-run annotations as evidence 

## [4.3.0] - 2026-08-19

### Chores

- Pin v4.3.0 OCI digest

### Features

- Strengthen finding synthesis 

## [4.2.1] - 2026-08-18

### Bug Fixes

- Bump h2 to 0.4.16 

### Chores

- Pin v4.2.0 OCI digest
- Release v4.2.1 
- Pin v4.2.1 OCI digest
- Sync Cargo.lock version to 4.2.1
- Pin v4.2.1 final OCI digest
- Exclude non-runtime files from image context
- Pin stable v4.2.1 OCI digest 

## [4.2.0] - 2026-08-18

### Chores

- Pin v4.1.0 OCI digest

### Features

- Add analyzer execution manifest 

## [4.1.0] - 2026-08-18

### Chores

- Pin v4.0.2 OCI digest

### Features

- Add SARIF analyzer evidence protocol

## [4.0.2] - 2026-08-18

### Chores

- Pin v4.0.1 OCI digest

### Features

- Broaden generic review checklist

## [4.0.1] - 2026-08-17

### Bug Fixes

- Fall back to bot identity when /user is forbidden

### Chores

- Pin v4 OCI digest
- Release v4.0.1

## [4.0.0] - 2026-08-17

### Chores

- Pin v3.0.3 OCI digest in action.yml

### Documentation

- Change Cururu action version to v3
- Add GitHub views badge to README

### Features

- Release Cururu v4

## [3.0.3] - 2026-08-10

### Chores

- Pin v3.0.2 OCI digest in action.yml

### Features

- Keep branded signature only on the summary review comment

## [3.0.2] - 2026-08-10

### Chores

- Pin v3.0.1 OCI digest in action.yml
- Trigger v3.0.1 inline review

### Features

- Add Cururu branded signature to summary and inline comments

## [3.0.1] - 2026-08-10

### Bug Fixes

- Instruct LLM to report new-file line numbers for inline anchors

### Chores

- Pin v3.0.0 OCI digest in action.yml
- Bump internal workflows to @v3

## [3.0.0] - 2026-08-10

### Breaking Changes

- [**breaking**] Inline review comments , with summary mode option

### Chores

- Pin v2.0.3 OCI digest in action.yml

### Documentation

- Require pull-requests write permission for comment posting

## [2.0.3] - 2026-08-08

### Chores

- Pin v2.0.2 OCI digest in action.yml

### Features

- Include GitHub error body in comment failure diagnostics

## [2.0.2] - 2026-08-08

### Bug Fixes

- Resolve base branch head for config instead of stale PR base sha

### Chores

- Pin v2.0.1 OCI digest in action.yml

## [2.0.1] - 2026-07-20

### Bug Fixes

- Absolute ENTRYPOINT in Dockerfile, add smoke test, skip Dependabot

### Chores

- Pin v2.0.0 OCI digest in action.yml
- Bump to v2.0.1

### Documentation

- Update consumer example to @v2, document major tag process

## [2.0.0] - 2026-07-17

### Breaking Changes

- [**breaking**] Change default provider to OpenRouter, update Groq to GPT-OSS 120B

### Chores

- Pin v1.2.0 OCI digest in action.yml

## [1.2.0] - 2026-07-17

### Chores

- Pin v1.1.0 OCI digest in action.yml

### Features

- Upgrade default model to gpt-5.6-luna, add cost estimates to docs

## [1.1.0] - 2026-07-15

### Chores

- Pin v1.0.5 OCI digest in action.yml

### Features

- Language config  via TOML + env + action input

## [1.0.5] - 2026-07-15

### Bug Fixes

- Reset model to provider default when switching via TOML; fix env-precedence tests

### Chores

- Pin image by digest, fix Docker compat, clean dead config, update release docs

### Testing

- 23 unit tests for config parsing 

## [1.0.3] - 2026-07-15

### Features

- Multiarch amd64+arm64, image metrics in release summary

## [1.0.2] - 2026-07-15

### Chores

- Update actions to latest versions, pin by SHA, bump to Rust 1.97.0, use debian:trixie

### Features

- Cargo-chef + distroless Dockerfile, fix rust-toolchain.toml to 1.97.0

## [1.0.1] - 2026-07-15

### Features

- Distribute pre-built Docker image via GHCR

## [1.0.0] - 2026-07-14

### Chores

- Add Makefile with useful dev commands
- Bump to 1.0.0, fix pr-agent.yml fork safety, harden CI audit

### Features

- Add initial code
- Rebrand to cururu, add retry logic with backoff, add Cargo.lock and dependabot

### Refactor

- Public Docker action with TOML config, context files, and multi-provider support
