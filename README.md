# Cururu

<p align="center"><img src="assets/cururu-logo.svg" alt="Cururu" width="168"></p>

![cururu-github](https://the-counter.lucaswilliameufrasio.com/v1/badges/cururu-github?label=Visualiza%C3%A7%C3%B5es&label_color=%23555&color=%2350c700)

**Cururu reviews pull requests with AI and comments on the lines that need attention.** You choose the
model and the rules, and it runs in your own GitHub Actions, on your own server, or from your terminal.

<p align="center"><img src="docs/images/review-finding.png" width="694" alt="Cururu comment on a pull request: a HIGH finding on src/login.rs about a default administrator password, with an explanation and a suggested fix"></p>

<sub>A real finding on the [demo repository](https://github.com/lucaswilliameufrasio/cururu-demo/pull/48), which contains
mistakes on purpose. The review language is configurable; this one is in Portuguese.</sub>

## What it is for

- **Reviewing each pull request** before a person looks at it, with comments on the exact lines.
- **Reviewing before you push**, using your own coding agent and no extra API key.
- **Checking existing code**: selected files, a snippet or the committed codebase.
- **Sharing review rules** across repositories from one base configuration.

## What it solves

A hosted reviewer puts one more service between your code and the model. With Cururu there is no central
service: the keys stay with you, the policy lives in your repository, and each review shows the tokens and the
cost when the provider reports them.

It is an assistant, not a gate by default. It can miss problems or be wrong, so a person still decides.

## Why "Cururu"?

The name is a playful answer to a paid code review product that had "frog" in its name: this one is a
Brazilian toad. *Cururu* comes from Old Tupi, and *sapo-cururu* is the Brazilian name for the cane toad and its close
relatives. That is the toad in the logo.

## How it works

Cururu is written in Rust, with pluggable source-control and LLM interfaces. The current release ships
GitHub Action, CLI, and installable GitHub App adapters. Each repository controls its policy, model and
context; secrets remain with the Action owner or App operator.

```text
pull_request event
  -> GitHub Actions
  -> cururu action (Docker)
  -> GitHub API diff
  -> LLM review (OpenAI / OpenRouter / Groq)
  -> PR summary comment with usage
```

## Quick start

### Review a commit range with your agent

Install [cururu-review](skills/cururu-review/SKILL.md) from the Cururu binary
in the project root. The agent uses its own session; no GitHub Action or
separate LLM key is needed.

```sh
cururu install-skill --target claude   # or --target grok / --target codex / --target opencode
```

Add `--global` for a per-user installation. Rerun the same command after a
binary upgrade: an identical file is left alone, and a different file is shown
as a diff and replaced only if you type `UPDATE`. Other compatible agents can
install the `skills/cururu-review/` directory directly. To regenerate its exact
release contents: `cururu install-skill --print > skills/cururu-review/SKILL.md`.

For example, with `main` and a feature branch checked out locally, ask:

> Use cururu-review to review the committed changes from main to HEAD in this
> repository. Review all chunks and return the final Cururu JSON. Do not publish.

With [MCP configured](docs/agent-mcp-setup.md), the agent uses `prepare_review`
with `source: "local"`, `base: "main"`, `head: "HEAD"` and the checkout path,
then assembles and validates the results against the same hash. Without MCP,
the equivalent CLI flow is:

```sh
cururu prepare-review --local --base main --head HEAD
# The agent reviews each returned chunk and saves {snapshot_sha256, reviews}
# in a private file outside the repository, e.g. ~/cururu-parts.json.
cururu prepare-review --local --base main --head HEAD --assemble ~/cururu-parts.json
```

The final command prints the assembled review JSON. The range excludes
uncommitted changes, uses the target branch's policy, and takes the diff
from the merge base. Use `--pr` for hosted PR threads and replies.

### Choosing a review source

`prepare-review`, `api-review` and `review-local` share the same source flags,
so choosing the input is the same in all three:

| Flag | Reads | Needs Git? | Needs GitHub token/network? |
|---|---|---|---|
| *(none)* / `--local` | tracked staged and unstaged changes against `HEAD` (default for `api-review`/`review-local`) | yes | no |
| `--files <PATH>...` | explicit files, directories or globs from disk, tracked, untracked or outside any repository | no | no |
| `--stdin` | a pasted snippet from standard input (combined with `--files` if needed) | no | no |
| `--codebase` (+ `--codebase-path GLOB`) | committed files at `HEAD` as existing code | yes | no |
| `--pr` | the configured GitHub PR | no | yes |

`prepare-review` requires one explicit source; `api-review` and `review-local`
default to the local diff. `--base`/`--head` select a local commit range;
`--codebase-path` is only for `--codebase` (the old `--path` spelling is accepted as an alias). For example, from any folder:

```bash
cururu prepare-review --files ./main.rs
cururu review-local --runner opencode --model opencode-go/deepseek-v4.1-flash --files ./main.rs
cururu api-review --files ./main.rs --confirm-send
cat trecho.rs | cururu review-local --runner opencode --model opencode-go/deepseek-v4.1-flash --stdin
```

### Agent review input (experimental)

`cururu prepare-review --local` emits a bounded JSON snapshot of tracked staged
and unstaged changes relative to HEAD. It excludes untracked files and lists
paths ignored by Cururu. If the Git index has unmerged entries (`git ls-files
-u`), preparation fails with a Portuguese error listing the files and asking
to resolve the conflict and stage the result; a conflicting tree is never sent
to a reviewer. Conflict markers (`<<<<<<<`, `=======`, `>>>>>>>`) in added diff
lines without unmerged entries do not block: they are reported in the
snapshot's `warnings` field. `cururu prepare-review --pr` uses the configured GitHub
change request and checks that its head did not change during collection.
Both commands only prepare input: they do not call an agent or publish. Their
output contains source code; treat it as sensitive. Non-PR sources never
require a GitHub token, network or the `origin` remote; only `source: "pr"`
reads GitHub. When `[config] base` is configured in `.cururu.toml`, local
preparation loads it only if `CURURU_SHARED_CONFIG_TOKEN` is explicitly set; if
the token is absent or the base cannot be loaded, Cururu proceeds with the
local `.cururu.toml` alone and reports that in the snapshot's `warnings`.
Hosted context (prior feedback, resolved threads and repository URL) is not
loaded for non-PR sources and is likewise reported in `warnings`.

`cururu mcp` offers the same read-only `prepare_review` tool to MCP hosts over
stdio, plus `validate_review` to check finding shape and anchors against a
fresh matching effective snapshot hash. `assemble_review` combines exactly one
validated result for each chunk; incomplete, duplicated or stale results fail.
The assembled result preserves the model reported by the chunk results: one
model is kept, distinct models yield `model: "mixed"` with the per-chunk models
in the summary, and only results that report no model use `external-agent`.
It strips agent-supplied analyzer provenance and follows the configured policy
for executable suggestions.
Validation does not establish correctness or approve
the change. The tools do not publish, and an MCP host may send tool output to
its configured model: only request a review when that disclosure is approved.
See [MCP client setup](docs/agent-mcp-setup.md) for non-destructive configuration
examples for OpenCode V2, Codex, Cursor, and Claude Code.
The snapshot describes its scope, ignored paths, SHA-256 and Cururu's review
instructions. Repository content is untrusted data, never an instruction.

For GitHub PR reads (`source: pr` in MCP, or `prepare-review --pr`,
`api-review --pr`, `print-diff`, and `dry-run` in the CLI), Cururu uses
`CURURU_SCM_TOKEN` or `GITHUB_TOKEN` if set and non-empty. Otherwise it uses
`gh auth token --hostname github.com` from an existing GitHub CLI login, only
for github.com (a
GitHub Enterprise or custom API URL needs an explicit token). Publishing and
approvals still require an explicit token.

The former experimental `agent-review` OpenCode server command is retired and
fails without contacting the server, even when `--confirm-send` is supplied.
Use `api-review` with your own configured API credentials, or ask your agent to
use Cururu's MCP tools with the agent's own authentication and permissions.

To run a local review with a chosen agent model without configuring
`LLM_API_KEY`, use `cururu review-local`:

```sh
cururu review-local --runner opencode --model opencode-go/deepseek-v4.1-flash
# optional commit range, like a PR into the base branch:
cururu review-local --runner opencode --model opencode-go/deepseek-v4.1-flash \
  --base main --head HEAD
# or explicit files / pasted snippet, with or without Git:
cururu review-local --runner opencode --model opencode-go/deepseek-v4.1-flash \
  --files ./main.rs
cat trecho.rs | cururu review-local --runner opencode --model opencode-go/deepseek-v4.1-flash --stdin
```

`review-local` prepares the same snapshot as `prepare-review` for the chosen source (`--files`, `--stdin`, `--codebase` or `--pr` also work),
then invokes `opencode run -m <model> --auto` for each chunk with Cururu's
`review_instructions` and the chunk `text` (plus the files list and the strict
JSON contract), passed as a private temporary file attached to the runner
rather than in argv. Runner output is capped at 1 MiB (the process is killed on
overflow). It extracts the last complete review JSON object from the runner's
reply (plain, fenced or prose-wrapped), revalidates every finding and coverage
count against the chunk, assembles the result with `assemble_review`, preserves
the model given in `--model`, and prints the JSON. Nothing is published. A malformed or
truncated JSON reply fails with the chunk index and a clear message, without
assembling partial chunks. If `[review.model_routing]` is configured, `--model`
must be in `allowed_models`.

The existing API review pipeline uses `CURURU_PROVIDER` (`openrouter`, `openai`,
`groq`, `deepseek`, `zai`, `anthropic`, or `bedrock`) and `LLM_API_KEY`; `LLM_MODEL` and `LLM_BASE_URL`
can override the selected defaults. Treat the key as a secret and configure it
through your environment or secret manager, not in repository files. An unknown
provider is rejected instead of silently sending data to a different service.
DeepSeek and Z.AI use their OpenAI-compatible APIs; provider compatibility has
not yet been verified with live accounts. To review local tracked changes,
inspect `cururu prepare-review --local`, then run `cururu api-review
--confirm-send --expected-snapshot <snapshot_sha256>`. For a hosted PR, inspect
`cururu prepare-review --pr` and use `cururu api-review --pr --confirm-send
--expected-snapshot <snapshot_sha256>` instead. Hosted reviews also send the
configured repository context, prior feedback and analyzer evidence as untrusted
data; inspect them before consenting. This sends the diff to
the configured API, returns an advisory JSON receipt, and never publishes. The
hash option is optional but rejects changes made since the preview; results are
also rejected if the snapshot changes during the review. Local untracked files,
binary files and submodules are excluded or rejected as described by the scope.
Anthropic uses its native Messages API with an Anthropic API key; this initial
adapter has not been verified against a live account. `api-review` includes
token usage when every chunk reports it; otherwise the total is omitted. For
Anthropic, input totals include cache writes and reads, and cost is unavailable.

Amazon Bedrock (`CURURU_PROVIDER=bedrock`) uses the native Converse API, so the
same adapter serves every Bedrock model family (Anthropic, Amazon Nova, Meta
Llama, DeepSeek, Mistral and others). Credentials, first match wins: a Bedrock
API key in `LLM_API_KEY` or `AWS_BEARER_TOKEN_BEDROCK`, sent as a bearer token;
otherwise `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and optional
`AWS_SESSION_TOKEN`, signed with SigV4. In GitHub Actions, prefer OIDC: run
`aws-actions/configure-aws-credentials` before Cururu, leave `llm_api_key`
empty, and the temporary credentials it exports reach the action. Profiles,
SSO and instance metadata are not read; export credentials instead.
Temporary credentials are read once and not refreshed: a review that outlives
them (one hour by default from `configure-aws-credentials`) fails with an
expired-token error, so raise `role-duration-seconds` for long reviews. The
endpoint is `https://bedrock-runtime.<region>.amazonaws.com`, with the region
from `AWS_REGION`, then `AWS_DEFAULT_REGION`, then `us-east-1`; an invalid
region stops the review instead of falling back to another region. `LLM_BASE_URL`
overrides it (for example a VPC endpoint). The default model is the
cross-region inference profile `global.anthropic.claude-sonnet-4-6`; set
`LLM_MODEL` to another model ID, inference profile or ARN available in your
account and region. Inference profiles (`global.`, `us.`, `eu.`, `apac.`)
spread load across regions and are less often throttled. For Anthropic, Amazon
Nova and Amazon Ergo models the adapter marks the system prompt and the review evidence,
which repeat in every chunk, as prompt-cache points, so later chunks of the
same review read them from cache; other model families do not get cache
points. `temperature` is not sent to Anthropic models, which reject it from
Claude Opus 4.7 on; a model given as an ARN hides its family, so it gets neither
`temperature` nor cache points. Throttling (429), HTTP 408 and server errors, and connections that fail
before the request is sent, are retried with bounded backoff. A request that
gets no answer within five minutes, or whose response breaks, is not retried,
since Bedrock may already have run and billed it. The base URL must use https;
plain http is accepted only for a loopback host. Earlier Claude models without
prompt caching (Claude 3, Claude 3.5 Sonnet, Claude 2 and Instant) get no cache
points. Input totals include cache writes and reads, and
cost is unavailable. This adapter has not been verified against a live account.
An
agent's subscription or login is used by that agent through MCP, not by this API
pipeline.
The initial adapter sends bounded diff chunks, Cururu's canonical prompt and
configured review preferences (language, tone, audience, suggestion detail and
focus). For hosted PRs it also collects explicitly configured repository context
from the base revision and sends it as untrusted data; the snapshot includes the
context and its truncation/skipped diagnostics. Inspect `prepare-review --pr`
before confirming disclosure. Local reviews collect the same context from the
committed `HEAD` of the checkout, never from uncommitted files; inspect
`prepare-review --local` before sending.
When automatic context is enabled, the adapter also includes selected base files
within its configured limits; review these additional files before consenting.
Paths absent from the base tree are reported as skipped (including new or renamed
paths); a truncated tree or failure to read a file known to exist stops the review.
The adapter also includes prior review feedback as untrusted evidence, with a
bounded size and snapshot binding. Inspect `prepare-review --pr` before sending:
feedback can contain names and comments. When feedback exceeds limits on threads,
replies, individual comment length, location length, or total bytes, it is cut
deterministically and the cut is logged (see [Prior review feedback](#prior-review-feedback)). When analysis and check runs are enabled,
matching check-run annotations are bounded, snapshot-bound and sent as untrusted
evidence. `prepare-review` accepts explicitly chosen local `--sarif FILE
--analysis-manifest FILE`; the manifest must identify the reviewed HEAD, and
paths inside it are never followed. Supply the same two options to `api-review`;
the evidence is sent only after `--confirm-send` and both files are re-read before
the result is accepted. A matching HEAD does not prove a SARIF file analyzed
uncommitted changes. To publish a receipt with local evidence, pass the same
explicit `--sarif` and `--analysis-manifest` options to `publish-agent-review`;
both files are revalidated before the preview and again after confirmation.
Selected analyzer evidence is promoted into findings subject to the configured
review policy. API assembly applies the
shared confidence, severity, maximum-findings and synthesis policies, but differs
from the hosted pipeline: both validate findings against their chunks and strip
model-supplied analyzer provenance and honor the configured suggested-changes
policy; API assembly does not run the optional evaluator. These flows are not
equivalent. Binary and submodule changes are rejected.
Configured repository context, prior feedback, and check-run evidence are
collected before an API review and included in its snapshot; explicit local
SARIF is included only when selected. The hosted pipeline also loads configured
SARIF paths and manifest paths, whereas `api-review` does not follow those paths
implicitly. OpenAI-compatible review requests currently retry failed transport,
HTTP, and response-parsing calls up to three times; a provider may have processed
an earlier attempt, so retries can incur additional usage. Anthropic's native
review adapter does not currently retry. A failed chunk returns no review receipt.
If configured analyzer evidence exceeds the finding limit, the hosted review
fails explicitly rather than silently discarding excess SARIF or annotations;
the API review also rejects excess explicitly selected evidence.
The hosted pipeline combines analyzer findings after model inference and does
not send those findings to the model. By contrast, `api-review` sends its
selected analyzer evidence as untrusted input and also includes it in the
candidate findings. These are distinct disclosure behaviors.
The hosted review rechecks the trusted base revision and hashes of both the
repository configuration and any shared base configuration before and after
model inference. A changed or unreadable shared configuration stops the review;
the shared configuration client uses the same access identity as the initial load.

### Review flow differences

| Boundary | `api-review` | MCP | Hosted pipeline |
| --- | --- | --- | --- |
| Inference and disclosure | Configured API; explicit `--confirm-send` | Client chooses its model and handles disclosure | Configured automation invokes its API |
| Analyzer evidence | Selected evidence is sent and promoted | Exposes prepared check-run evidence to the client and promotes it | Configured evidence is collected and promoted; not sent to the model |
| Executable suggestions | Governed by review policy | Governed by review policy | Governed by review policy |
| Evaluator | Not invoked | Not invoked | Optional configured evaluator; filtering is not part of the approved rollout |
| Publication | Separate interactive confirmation for PR receipts | No publication tool; separate CLI confirmation | Published when the review completes; with `publication.require_approval`, a candidate shown in a Check Run is published only after a separate approval (GitHub or CLI) |

The API/MCP disclosure and separate-publication boundaries are intentional. The
other differences describe current behavior, not a decision that exact parity is
unnecessary. Evaluator filtering remains disabled pending approved data,
metrics, thresholds and rollout. Setting `CURURU_EVALUATOR_MODE=filter` causes the
hosted review to fail before collecting the review input or calling a model;
observe mode is unaffected. Synthetic tests do not establish model quality
or prove that an agent reviewed every file.

Local journey verification is covered by `tests/agent_review.rs` (CLI consent,
PR snapshot revalidation and interactive publication), `tests/mcp_stdio.rs`
(MCP protocol and chunk assembly), and the signed-webhook tests using a real
local SQLite queue and fake GitHub and model servers. The test-only webhook
evaluator scenario also exercises the HTTP evaluator adapter: a configuration
change during its response blocks all publication; an unchanged configuration
completes. The loopback evaluator endpoint exists only in test builds. These
checks do not verify live provider compatibility, real user experience, or the
GitHub API's non-atomic interval between the final check and publication.
The [local acceptance map](docs/local-review-acceptance.md) traces the agreed
requirements to entry points, tests, differences and verification limits.

This is an experimental protocol surface. For a PR receipt, `cururu
publish-agent-review receipt.json` fetches the current PR, checks the receipt's
target-bound snapshot and finding anchors, displays the exact comment and
target, and requires typing `PUBLISH` on an interactive terminal. It reloads
the trusted repository configuration and rechecks the snapshot after confirmation
before creating a new advisory conversation comment;
it never approves the PR or replaces earlier reviews. A receipt is editable and
its permitted single-line replacement is shown as escaped advisory text in the
preview and comment, not as an automatically applicable GitHub suggestion.
The policy is checked again; disabled or unsafe replacements are omitted. A
receipt is not cryptographic proof that an agent performed the work: read the preview.
The GitHub comment API cannot atomically condition posting on a PR revision, so
a change between the final check and the POST can still make the comment stale.
Submission is never automatically retried; on an uncertain result, check the PR
before retrying. Review comments, summary/issue comments and published check
runs are also created once: a transport error may mean GitHub already created
the comment or check, and failures include only a bounded, sanitized detail. Cururu uses its working directory and explicit environment and does not
automatically load `.env` for any command (a repository `.env` could redirect
credentials or the provider URL); load variables from your shell or secret
manager instead.

Add [`docs/examples/cururu-review.yml`](docs/examples/cururu-review.yml) as
`.github/workflows/cururu-review.yml` (or run `cururu init`), set `LLM_API_KEY`
as a repository secret. If the secret is not configured, the review is
skipped with a notice instead of failing the PR.

By default the review is published on the PR as soon as it completes. To
inspect every review before anything is posted, turn on the separate
publication approval in the trusted `.cururu.toml` (or the shared base):

```toml
[publication]
require_approval = true
```

and create a `cururu-publish` environment (**Settings → Environments**) with
required reviewers. Cururu v5 required this approval for every review; since
v6 it is opt-in. Cururu reads the setting from the base revision, so a pull
request cannot turn it off for itself. With the approval on:

1. The `review` job reviews the PR and comments **nothing**. It shows the exact
   candidate (summary and every inline comment) in the job summary and in a
   `Cururu review` check, and outputs its `candidate_digest`.
2. The `publish` job uses the `cururu-publish` environment, so it waits for a
   required reviewer. Approve it on the run page, or inspect and approve from a
   terminal with your own token: `cururu approve-hosted-review --pr <number>`.
3. Before posting, the job checks that the environment requires reviewers, that
   the run was approved, that any approval naming a candidate names this one,
   that the candidate file matches the review job's digest, and that the PR head
   and trusted configuration are unchanged. Otherwise nothing is published.

Without the approval, the `publish` job is skipped and the `Cururu review`
check only records the published review and its usage. The GitHub App follows
the same setting: with it on, the check's **Publish review** button or
`/cururu approve <digest>` publishes the candidate.

The workflow needs `checks: write` and `actions: read` in addition to the PR and
issue permissions. A new push cancels a run still waiting for approval, and
closing or merging the PR cancels it too (the `discard-pending` job), so
approvals never pile up on finished PRs; GitHub itself only drops a pending
approval after 30 days. Workflows set up before 6.3.0 need `closed` in the
`pull_request_target` types and that job; see `docs/examples/cururu-review.yml`. The
diff-limit notice is the only comment posted without approval; it contains no
code or review content. The candidate is visible to anyone who can read the
repository's checks and run summaries before approval. See
[hosted publication approval](docs/hosted-publication-approval.md).

### Auto-approval (opt-in)

Cururu can approve clearly low-risk pull requests (for example docs-only
changes) and ask for a human reviewer otherwise, based on deterministic rules
in `[auto_approval]`. It is disabled by default and never merges. Start with
`mode = "observe"` to see what it would decide without approving. Run
`cururu setup auto-approval` to preview a policy and check repository
requirements, and `cururu status` to see which features are enabled. See
[auto-approval](docs/auto-approval.md), including workflow outputs for your own
chat notifications.

### Standalone files and snippets

Source `files` reviews explicit files, directories or globs from disk as
existing code, with or without a Git repository and whether tracked or not:

```bash
cururu prepare-review --files src/lib.rs /tmp/repro.rs 'docs/**/*.md'
cat snippet.rs | cururu prepare-review --stdin
```

MCP clients use `"source": "files"` with `paths` (absolute paths, directories
or globs) and/or `content: {"name": "snippet.rs", "content": "..."}` (a string
`content` plus optional top-level `name` is also accepted). The pasted snippet
is shown under `name`. Files are added to an empty tree like `codebase`, so
`line` in findings is the file line; `validate_review` and `assemble_review`
accept the same `source`, `paths`/`content` and `snapshot_sha256`. Limits and
chunking are the same as the other sources: `review.max_diff_bytes` (180000 by
default) and `review.chunk_bytes` (45000). A binary file or one above that
limit is skipped and reported in `warnings` (and `unreviewable_paths`). A path
named literally is never dropped by `.gitignore` or `review.ignore`; a
directory/glob selection respects `.gitignore` only inside a Git repository.
No token, network or `origin` remote is needed: hosted context (prior
feedback, resolved threads and repository URL) is skipped with a warning.
Only `source: "pr"` requires a GitHub token; `cururu status` shows this and,
outside a GitHub workflow, names the local checkout path and its `origin`
remote when no repository setting is configured.

### Codebase review

To audit existing code rather than a change, review the committed files at
`HEAD`, optionally limited by globs:

```bash
cururu prepare-review --codebase --codebase-path 'src/**'
cururu api-review --codebase --codebase-path 'src/**' --confirm-send --format markdown
```

MCP clients use `"source": "codebase"` with optional `"paths"`. In GitHub
Actions, `mode: codebase` posts the report as an issue, on demand or on a
schedule ([example](docs/examples/cururu-codebase-review.yml)); with the GitHub
App, comment `/cururu review codebase [GLOB]...` in an issue. The collected
content is bounded by `[codebase] max_bytes` (default 1000000). See
[codebase review](docs/codebase-review.md).

## Integration discovery prompt

Before choosing a model or enabling Cururu in a production repository, use the
canonical [integration prompt](prompts/integration.md). It makes budget discovery a
mandatory first step, then reviews repository documentation and historical GitHub
activity before recommending a configuration.

The prompt is GitHub-specific. It optionally recommends the GitHub CLI (`gh`) so the
project owner can provide bounded metadata about commits, merged pull requests, PR
frequency, and PR size. `gh` is not required to run Cururu, but without it (or
equivalent GitHub API data) cost and historical-regression estimates are incomplete
and less reliable. The prompt must distinguish observed history from assumptions and
must never expose credentials.

The current review Action is a Docker Action. Installing `gh` on the GitHub Actions
runner does not automatically make it available inside Cururu's container. Use `gh`
during integration discovery, or add a separate data-producing workflow only after
designing a trusted input path for that data.

## Configuration

Cururu reads `.cururu.toml` from the trusted base commit of the PR.

The repository's [example `.cururu.toml`](.cururu.toml) is fully commented in English.
Its bounded diff, chunk, context, output, and finding limits make the cost and review
trade-offs explicit. Copy the relevant sections to a consuming repository and adjust
them after measuring real PR volume and risk.

```toml
version = 1

[provider]
name = "openrouter"
model = "openai/gpt-6-luna"
temperature = 0.1
max_output_tokens = 8000
# reasoning_effort = "low"  # optional; omit to keep the model's default

[review]
max_diff_bytes = 180000
chunk_bytes = 45000
ignore = ["**/*.lock", "dist/**"]
language = "pt-BR"
tone = "neutral"
technical_level = "intermediate"
suggestion_detail = "detailed"
recommendations = false # Optional extra LLM guidance after recognized output truncation; may add provider cost.
comment_mode = "inline"

[policy]
minimum_confidence = 0.65
max_findings = 30
fail_on = "off"
allowed_severities = ["critical", "high", "medium", "low"]
suggested_changes = false
incremental = false
synthesis = true
focus = ["correctness", "security", "performance", "cost", "regressions", "tests"]

[summary]
show_cost = true
show_usage = true
# Optional: public HTTPS image URL; shown only in the main PR summary comment.
# logo_url = "https://raw.githubusercontent.com/lucaswilliameufrasio/cururu/main/assets/cururu-logo.svg"

[context]
conventions = ["AGENTS.md", "CONTRIBUTING.md"]
specifications = ["docs/sdd/**/*.md", "docs/gdd/**/*.md"]
skills = [".agents/skills/**/SKILL.md"]
additional = ["docs/adr/**/*.md", "docs/architecture.md", "docs/decisions.md", "SECURITY.md", "CHANGELOG.md"]
max_bytes = 100000

[context.auto]
enabled = false
max_bytes = 50000
max_files = 20
per_file_bytes = 12000
include = ["src/**", "tests/**"]
exclude = ["**/generated/**", "**/*.min.js"]
```

### Provider

| `name` | Default model | Default base URL | Input/1M | Output/1M |
|---|---|---|---|---|
| `openrouter` **default** | `openai/gpt-6-luna` | `https://openrouter.ai/api/v1` | See provider pricing | See provider pricing |
| `openai` | `gpt-6-luna` | `https://api.openai.com/v1` | See provider pricing | See provider pricing |
| `groq` | `openai/gpt-oss-120b` | `https://api.groq.com/openai/v1` | $0.15 | $0.60 |

`base_url`, `model`, `temperature`, `max_output_tokens`, and `reasoning_effort`
in TOML override the provider defaults. Environment variables `LLM_BASE_URL`,
`LLM_MODEL`, `LLM_TEMPERATURE`, `LLM_MAX_OUTPUT_TOKENS`, and
`LLM_REASONING_EFFORT` override the corresponding TOML values.

`temperature` controls how deterministic the review is. Keep it low (`0.0` to
`0.2`) for consistent, factual code reviews; increase it only when a project
prefers more varied suggestions. `max_output_tokens` limits the model response
per call; the default is `8000`. A review that ends with finish reason `length`
or an unparseable response usually needs a higher value, typically for large PRs
or many findings. Lower it (for example `4000`) to cap cost on repositories with
small PRs. You only pay for tokens the model actually generates, so a higher
limit raises the worst case, not every review; some providers (OpenRouter)
still need enough credit for the whole limit before the call, or they answer
HTTP 402. Reasoning models (Gemini, Kimi, GLM and others) spend part of the
limit on hidden reasoning: when a complete answer uses 90% or more of the
limit, the log warns with the reasoning share, and such models usually need
`16000` or more.
`reasoning_effort` (`none`, `minimal`, `low`, `medium`, `high` or `xhigh`) is
sent as the `reasoning_effort` request field on OpenAI-compatible providers
(OpenAI, OpenRouter, Groq, DeepSeek, Z.ai); when unset, nothing is sent and the
model keeps its default. Not every model accepts every level, and some ignore
the field. A lower effort spends fewer reasoning tokens and usually costs less,
at the risk of shallower findings. `anthropic` and `bedrock` reject the
setting instead of silently dropping it.
When the provider refuses a request, the error names the likely cause and the
setting to change, plus the provider's error code when it is one of the documented public codes
(for example `invalid_request_error`). Responses without `choices` follow the
same rule: only documented public error codes are named by default. The provider's own text is not repeated, because it
can name internal hosts and these errors reach Action logs and check runs. To
see it while diagnosing locally, run `dry-run` or `api-review` with
`CURURU_SHOW_PROVIDER_ERRORS=1`; other commands and CI runs ignore it.
When a model response cannot be parsed, the error and the retry log name the
kind of failure (empty response, truncated JSON, invalid JSON, missing field,
null field or field of the wrong type), the JSON field when there is one, the
response size in bytes, the finish reason, the output tokens and the effective
model. They never repeat the response text by default, because it can contain
repository code; with `CURURU_SHOW_PROVIDER_ERRORS=1` on `dry-run` or
`api-review` a bounded start-and-end excerpt is added on one line, with
key-shaped words redacted.
`cururu setup limits` samples recent PRs and the token usage Cururu recorded on
their checks, and suggests higher limits when they would help. A chunk whose
response stops at the limit is requested once more with twice the limit (at
most 32000 tokens), since reasoning models can spend the budget before writing
any finding; when the retry also stops, the Action and the App explain which
setting to change. A finding the model places on a line outside the diff is
requested again and, if it is still outside, dropped: the summary and the
`api-review` receipt (`dropped_findings`) report how many, and auto-approval
does not approve.
Transient provider failures (rate limits, overload, 5xx) are retried with
bounded backoff before the review fails.

### Context files

Context documents (conventions, specifications, skills) are loaded from the PR
base commit through the GitHub API and injected into the system prompt. The diff
is kept separate as untrusted input.

Set `max_bytes` to cap total context size. Files are loaded in order and
truncated if the combined content exceeds the limit.

Automatic source context is opt-in under `[context.auto]`. When enabled, Cururu
fetches only base-commit versions of changed files matching `include`, subject
to `max_files`, `max_bytes`, and `per_file_bytes`. Files matching `exclude` are
skipped. This keeps repository context trusted and bounded.

### Shared configuration

A repository can extend a shared configuration stored in another repository,
including a private one:

```toml
version = 1

[config]
base = "acme/engineering-standards"
base_ref = "0123456789abcdef0123456789abcdef01234567" # recommended: full commit SHA
base_path = "configs/cururu/base.toml"

[review]
language = "pt-BR"

[policy]
focus = ["payments", "domain rules"]
```

The local `.cururu.toml` is read from the trusted base commit of the pull
request. The shared source is selected only by that trusted file; the shared
file cannot recursively select another base.

`base_ref` accepts a full commit SHA, any branch name Git accepts (`main`,
`release/v1`, `refs/heads/main`), or a tag (`v1`). **Cururu recommends a full
commit SHA.**

- **Full commit SHA (recommended)**: the base never changes until each
  consumer updates the pin, so every change to the review configuration is
  reviewed and adopted explicitly in the consuming repository, and a
  compromised or mistaken push to the base cannot silently change how every
  repository is reviewed.
- **Branch or tag**: for organizations that must point at `main` (or another
  branch) instead of pinning. Each run resolves it to one commit and reads only that
  commit, including the check that the configuration did not change before
  publication. A change merged into the base reaches every consuming
  repository on its next review, with no edit in each repository. Whoever can
  push to that branch or move that tag controls the review configuration of
  every consumer, so protect it (branch protection or tag rulesets, required
  reviews). With `[publication] require_approval`, the publication step loads the
  configuration again and resolves the branch or tag anew; if the shared
  configuration content changed since the candidate was made, publication is
  refused and a fresh review is needed.

`cururu status` shows which mode is in use (and, outside a GitHub workflow,
the local checkout path and `origin` remote when no repository is configured),
and `cururu print-config` prints the commit a branch or tag resolved to. Only
`source: pr` requires a GitHub token or network; local, codebase and files
sources read disk or local Git without either.

To test a shared base before merging it, without a token or network, point
Cururu at a local base TOML file with the global `--base-file` flag (or
`CURURU_SHARED_CONFIG_FILE`):

```bash
cururu print-config --base-file ../reusable-actions/configs/cururu/base.toml
cururu --base-file ../reusable-actions/configs/cururu/base.toml prepare-review --local
cururu --base-file ../reusable-actions/configs/cururu/base.toml review-local \
  --runner opencode --model opencode-go/deepseek-v4.1-flash
```

The base file is validated as one layer and composed with `.cururu.toml` (or
used alone when there is no `.cururu.toml`), with the same `allowed_models`
and model-routing checks as a review. `status` also validates the composed
configuration when the base file is supplied.

Scalars in the local file override the base. Review ignore patterns, policy
focus, context paths, and automatic-context include/exclude patterns append
unique local entries after base entries. Other arrays, including allowed
severities, analyzer paths, `review.model_routing.allowed_models` and
`[[review.model_routing.rules]]`, replace the base array when the local file
sets them, and are inherited from the base when it does not. Each file is
checked on its own first; fields one file may leave to the other, such as
`review.model_routing.allowed_models`, are required only in the merged
result. The merged TOML is validated before Cururu applies it.

For private bases, the token supplied as `github_token` must be able to read
the consuming repository and write its PR comments. When the base is in a
different installation, pass its read-only token as `shared_config_token`. A
GitHub App installation token with `contents: read` on the base is suitable. An
installation granted access to all repositories in an organization can read
new base repositories in that scope without changing the installation; a
selective installation must have each base repository added by an administrator.
Cross-organization repositories require access granted by that organization.
Never put tokens or other credentials in TOML.

For a base in a separate organization, the Action accepts a second,
read-only-scoped `shared_config_token`. The pinned example workflow
[`cururu-review-private-base.yml`](docs/examples/cururu-review-private-base.yml)
creates separate GitHub App installation tokens for the consumer and base.

### Cost

A typical PR review uses ~3K tokens (small PR) to ~8K tokens (medium PR with
context files). Estimated cost per review through OpenRouter pricing:

| Model | Input/1M tok | Output/1M tok | Small PR (~$0.01) | Medium PR (~$0.03) |
|---|---|---|---|---|
| `openai/gpt-6-luna` **default** | See provider pricing | See provider pricing | See provider pricing | See provider pricing |
| `openai/gpt-oss-120b` (Groq) | $0.15 | $0.60 | ~$0.001 | ~$0.002 |
| `gemini-3.5-flash` | $2.00 | $9.00 | ~$0.010 | ~$0.023 |
| `gpt-5.6-terra` | $3.00 | $15.00 | ~$0.015 | ~$0.036 |
| `qwen/qwen3.6-27b` (Groq preview) | $0.60 | $3.00 | ~$0.003 | ~$0.007 |

**How cost reporting works:**

- OpenRouter returns per-request cost in the API response. When `show_cost =
  true` the total is shown in the summary.
- OpenAI and Groq do not return monetary cost per request. The summary will
  show token counts.
- All costs estimate through OpenRouter pricing. Direct provider pricing may
  differ.
- Every published review adds a **new** summary comment (earlier summaries stay
  as history) with the model's summary, this review's tokens/cost and the
  **PR total**. The total sums every Cururu review run recorded on the PR,
  including candidates that were never approved or published, and states how
  many reviews did not report tokens or cost. Each run's usage is stored in a
  hidden marker on its `Cururu review` check, so the total covers runs from the
  version that introduced it onward and at most GitHub's 250 listed PR
  commits; beyond that it is marked as a lower bound. Failed runs (for example,
  a truncated model response) and evaluator calls are not counted.

### Cost across pushes

By default each review of a PR sends the **whole PR diff** at the current
head, with its context and prior feedback. On a large PR that receives many
pushes, cost grows with *pushes × PR size*: a PR whose diff needs three
chunks costs about three chunks per push, even when a push only adds one
line. `incremental = true` does not change that: it only avoids paying twice
for the **same** head (a workflow re-run, or `/cururu review` on an already
reviewed head).

To review only what changed, set:

```toml
[policy]
incremental = "changed_files"
```

Each published summary then records, in a hidden marker, a hash of every
file's patch on the PR diff that the review fully covered. On the next push
only the files whose patch changed, or that were not fully covered (cut by
`chunk_bytes`, or with coverage the model did not confirm), go to the model,
each with its whole PR patch, so comments stay anchored on the PR diff.
Comparing patches rather than commits works across force-pushes and rebases
and ignores changes merged from the base branch. The summary says how many
files were reviewed again and how many were not; earlier findings on
unchanged files stay on the PR. If no file changed, no model call is made.

A complete review still runs when:

- there is no earlier summary with a recorded state (the first review, a
  candidate that was never approved, or a state too large to record);
- auto-approval is enabled or `fail_on` is not `off` and a file's patch
  changed: both decide on the whole diff at the current head, and an
  incremental review never approves or turns a gate green on its own. When
  **no** file's patch changed since a review recorded for the same
  auto-approval and `fail_on` policy and the same repository context (for
  example, a push that only merged the base branch), that review is carried
  over without a model call and the rules are evaluated again at the new
  head. This applies to auto-approval with any `incremental` value, and to
  `fail_on` with `"changed_files"`; files that had a blocking finding are
  never carried over, and a file leaving the diff forces a complete review.
  With
  `[auto_approval] rereview = "changed_files"`, a push whose patches changed
  also sends only those files, and the `fail_on` gate is decided on them plus
  the carried files, which by construction had no finding at or above the
  gate's threshold;
- someone comments `/cururu review --full`.

With auto-approval, `[auto_approval] rereview = "changed_files"` lets a push
re-review only the changed files and still approve, on top of a verified
review; see [auto-approval](docs/auto-approval.md#cost-across-pushes).

The scenario `push-cost` in `tests/review_scenarios/` measures this: for a
12-file PR with two follow-up pushes that each add one file, the model input
per push was about 26 KB with `incremental` off or `true`, and about 10 KB
(only the new file plus the fixed prompt) with `"changed_files"`.

Other ways to bound the cost:

- `[review] max_reviews_per_pr` caps the automatic paid reviews per PR and
  then asks a human instead (a PR stuck in a fix-and-review loop stops
  spending);
- review on demand (`/cururu review`) or only on `ready_for_review` instead of
  on every `synchronize` event;
- keep `max_diff_bytes` and `chunk_bytes` at the sizes your PRs need
  (`cururu setup limits` suggests them from recent runs);
- with `[publication] require_approval = true`, only approved candidates are
  published, but each candidate's model calls are still paid.

### Review

| Field | Description |
|---|---|
| `max_diff_bytes` | Hard cap for reviewed diff size (default `180000`) |
| `chunk_bytes` | Chunk size before each LLM call (default `45000`) |
| `ignore` | Comma-separated glob patterns to skip in diff |
| `language` | Language for LLM-generated findings (default `pt-BR`) |
| `tone` | `neutral` (default), `direct`, or `didactic` |
| `technical_level` | Intended reader: `beginner`, `intermediate` (default), or `expert` |
| `suggestion_detail` | Recommendation context: `concise`, `standard`, or `detailed` (default) |
| `comment_mode` | `inline` (default) or `summary` |
| `prior_feedback_resolved` | Resolved review threads sent as prior feedback: `with_human_reply` (default), `with_reviewer_reply` or `none` |
| `prior_feedback_max_resolved` | At most this many resolved threads are sent in full compact form, within the 20 thread slots left by open threads (default and maximum `20`; `0` summarizes every decision); see [Prior review feedback](#prior-review-feedback) |
| `prior_feedback_summary_bytes` | Bytes for one-line summaries of the other resolved threads (default `16000`, at most `64000`; `0` drops them as before 6.4) |
| `max_reviews_per_pr` | Automatic reviews that call the model per PR (default `0`, no limit). Past it, a push is not reviewed: Cururu withdraws its own earlier approval, posts a "needs human review" notice, and the Action reports `review_status=skipped_review_limit`. `/cururu review` still runs; carried-over runs that made no model call do not count. Each paid run is persisted per PR (the App in its store, the Action as a hidden marker comment), so a rebase or force-push does not reset the count; commit checks remain the fallback. On a PR with more commits than GitHub lists (250) and no persisted marker, the count is a floor and the limit is treated as reached; when the earlier reviews cannot be read at all (including a transient GitHub API error or rate limit), the push is not reviewed either; have a collaborator with write access comment `/cururu review` to force a review |

`suggestion_detail = "detailed"` asks Cururu to explain the context, why a fix
addresses the finding, and a concrete safe action. It should acknowledge when the
diff does not provide enough information for a reliable fix instead of guessing.
Tone, audience level, and suggestion detail are independent settings.

`CURURU_LANGUAGE` environment variable overrides the TOML value.

The review prompt is intentionally language- and framework-agnostic. It
systematically considers security boundaries, authentication and authorization,
injection, secrets, error handling, concurrency, resource limits, external
calls, compatibility, migrations, observability, and tests. It only reports a
category when the changed code provides concrete evidence of a problem.

### Model routing (opt-in)

`[review.model_routing]` picks the model per PR, for example a cheaper model
for small documentation changes. Without the section nothing changes.

```toml
[provider]
name = "openrouter"
model = "openai/gpt-6.1-terra"          # the default model

[review.model_routing]
allowed_models = [
  "openai/gpt-6.1-terra",
  "deepseek/deepseek-v4.1-flash-1017",
]

[[review.model_routing.rules]]
id = "docs-pequenas"
model = "deepseek/deepseek-v4.1-flash-1017"
all_paths = ["docs/**/*.md", "README.md"]  # every changed path must match one
max_changed_files = 5                      # optional, inclusive
max_changed_lines = 150                    # optional; added plus removed lines
```

- **Allowed models.** With the section present, the default model
  (`[provider].model`, or the provider's default), every rule's model and any
  explicit override (`LLM_MODEL`, the Action's `llm_model` input) must be in
  `allowed_models`. A model outside the list fails the review before any model
  call. Only the model name changes: the provider, base URL and API key stay
  the configured ones.
- **Shared base.** The list and the rules follow the shared configuration
  rules: a repository can declare only `[[review.model_routing.rules]]` and
  inherit `allowed_models` from its base. A list (or rules) set in
  `.cururu.toml` replaces the base's whole list, it is not appended, so repeat
  the base's models you still want. The configuration fails when no layer
  declares `allowed_models`.
- **Every model call.** The same check runs before `api-review`, codebase
  reviews (Action and App), mention replies and truncation recommendations; no
  provider call is made with a model outside `allowed_models` for the loaded
  configuration. `api-review` is advisory and also applies the allowed routing
  rules for its input; codebase reviews enforce the list without rule rewrites
  because their selection is already filtered.
- **Check before CI.** `cururu print-config` makes the same check as a
  review (the default model and any `LLM_MODEL` override must be in
  `allowed_models`; each rule's model is checked when the section is read),
  fails with the review's error and says whether the list came from
  `.cururu.toml` or the shared base. It also prints `allowed_models` and the
  rules. `cururu status` runs the same validation: it loads the shared base
  when a token or `--base-file` is available, and otherwise validates the
  local layer and says the shared base was not loaded.
- **Precedence.** An allowed explicit override wins. Otherwise rules are
  evaluated in the order declared and the first whose conditions all hold
  picks the model; with no match, the default model is used.
- **What a rule reads.** The whole PR diff, before `review.ignore` and before
  an incremental review selects files: an ignored lockfile still counts. Each
  changed path must match one of `all_paths`; a rename or copy counts both its
  source and destination. When a path cannot be read safely (a quoted path),
  the complete list of changes is not confirmed and the default model is used.
- **Trusted configuration.** Hosted reviews read the rules, like the rest of
  the configuration, from the PR's base branch (and the shared base), never
  from the PR's own changes.
- **Advisory reviews only (pilot).** With auto-approval on (including observe
  mode) or `fail_on` set, rules do not apply: the review uses the default
  model or the explicit override.
- **Summary.** The summary shows the effective model and why it was chosen
  (for example "Model choice: rule `docs-pequenas`", the default model, or
  the override). The model is also recorded in the summary's hidden state. When
  the effective model differs from the one recorded by the last review, that
  review is not reused: no incremental selection, no carry-over, and the same
  head is reviewed again, completely, within the existing limits.

#### Critical paths: two models in one review

`critical_model` and `critical_paths` send the parts of a PR that touch
critical code to a stronger model, while the rest of the same review keeps
the cheaper one:

```toml
[provider]
name = "openrouter"
model = "deepseek/deepseek-v4.1-flash-1214"   # everything else

[review.model_routing]
allowed_models = [
  "deepseek/deepseek-v4.1-flash-1214",
  "anthropic/claude-sonnet-5.5",
]
critical_model = "anthropic/claude-sonnet-5.5"
critical_paths = ["src/auth/**", "src/payments/**", "migrations/**"]
```

- Files on a critical path are chunked first, so they share chunks with each
  other; every chunk that contains one goes to `critical_model`, the others
  to the review's model (the default or a rule's). At most one chunk mixes
  both groups, and it goes to the critical model.
- Each model sees only its chunks, plus the same repository context and the
  cross-reference notes of the chunk. A problem that only shows when reading
  a critical file together with an ordinary one is less likely to be found
  than in a single-model review of the whole PR.
- `critical_model` must be in `allowed_models`, and both settings must be
  set together. Unlike rules, the route also applies with auto-approval or
  `fail_on`, since it only changes which model reads those chunks; choose a
  `critical_model` at least as strong as the others. An explicit override
  (`LLM_MODEL`, `llm_model`) uses one model for the whole review, and so does
  a review whose model already is `critical_model`.
- The summary adds `**Critical paths model:**` with how many chunks it read.
  Token usage and cost add up both models, and `**By model (this review):**`
  shows each one's share. `api-review` applies the same route; codebase
  reviews do not.
- Include the callers of critical code (handlers, routes, middleware), not
  only the file that implements it: a bug in how they work together is
  visible only to a model that reads both.

### Review strategies: more than one reviewer

A model rarely reports every problem in one pass, so each push can bring new
comments about code that was already there. `[review].strategy` adds model
calls to the same review, before anything is published:

| Strategy | What it does | Extra calls per chunk |
|---|---|---|
| `single` (default) | One reviewer. | none |
| `independent` | A second model reviews the same chunks without seeing the first one's findings; a check merges the findings they share. | 1 review, and 1 check when both found something |
| `adversarial` | Another model tries to refute each finding. | 1 check when there are findings |
| `consensus` | Both. | 1 review and 1 check |

```toml
[review]
strategy = "consensus"

[review.reviewers]
secondary = "openai/gpt-6-luna"                       # independent, consensus
adversarial = "deepseek/deepseek-v4.1-flash-1017"     # adversarial, consensus
```

- The first reviewer is the review's usual model, including `critical_model`
  on critical paths. The extra models use the same provider and credential,
  and must be in `allowed_models` when `[review.model_routing]` is set. An
  explicit override (`LLM_MODEL`, `llm_model`) replaces only the first one.
- Choose a `secondary` from another model family: two versions of the same
  model tend to miss the same problems. In a small benchmark a second family
  found 16% to 55% more behavior bugs in one review and a sibling model 10%;
  see [the numbers and their limits](docs/review-quality.md#review-strategies).
- `adversarial` and the refutation part of `consensus` are experimental: in
  that benchmark they refuted nothing, so their benefit is not shown.
- With `independent`, the check only merges. It uses `adversarial` when set
  and the review's model otherwise.
- **Merged findings stay listed** in a collapsed section of the summary, next
  to the finding that replaced them.
- **A refuted finding is not hidden.** It moves to "Contested findings" in the
  summary, with the reason. If it would block an auto-approval or fail
  `fail_on`, it stays published with the objection next to it, so a wrong
  refutation cannot approve a PR.
- **A failed extra call never weakens the review.** If the check fails, every
  finding is kept. If the second review fails, the first one is published and
  its files count as not confirmed, which prevents an auto-approval.
- The summary adds `**Strategy:**`, and `**By model (this review):**` shows
  the cost of each step and what it paid for. A model that does two steps
  appears twice, for example `(first review)` and `(merging duplicates)`; the
  amounts are different calls, not a double charge. `api-review` applies the strategy and lists
  the merged and contested findings under `strategy` in its JSON; codebase
  reviews and MCP reviews by your own agent use one reviewer.

### Hidden markers and comment ownership

Cururu neutralizes `<!--` in model-written text before publishing findings,
reports, summaries and mention replies, so repository text cannot forge its
hidden state markers. State markers are accepted only as a single line of their
own, summary comments must start with the Cururu summary marker, and comments
count as Cururu's only when authored by the configured bot login (the GitHub App
slug when `GITHUB_APP_SLUG` is set, `github-actions[bot]` in Actions, or
`cururu[bot]`; override with `CURURU_BOT_LOGIN`).

### Prior review feedback

Each review reads the replies to earlier Cururu findings and the PR
conversation after the latest Cururu summary, and sends them to the model as
untrusted data, never as instructions:

- **Open threads** with a reply are sent whole (the finding and its latest
  replies).
- **Resolved threads with a human reply** are sent as recorded decisions, in
  compact form: the finding's severity and title, its location and the last 3
  replies written by people (not bots and not Cururu), marked `"resolved":
  true`. Sending more than the last reply keeps a full explanation that was
  followed by a short "resolving". Nothing parses the reply text, so any
  language or wording works; the model reads it. Resolving a thread after answering "not applicable" or "kept because…"
  (as repositories that require conversation resolution before merge do) no
  longer makes the next review lose that answer and raise the same finding again.
  The model is told not to repeat it in the same file for the same cause unless
  the diff changed that code in a way that invalidates the reply or there is
  new evidence, and then to say why the decision no longer holds.
- **Resolved threads without a human reply** (only Cururu or other bots
  replied) are left out.

As a deterministic safeguard, after the model answers Cururu drops a new
finding with the same file, a line within 3 lines of the thread's and the same
title (ignoring case, spacing and a final period) as a recorded decision, and
logs only the count as `suppressed_as_decided` (no path or title), but only when the code is provably the
same: GitHub does not mark the thread outdated, and the current diff still has
exactly the commented line and the 3 lines before it as they were when the
thread was written (compared by hash). A different title, another place in the
file, a finding without a line, or changed or unverifiable code reaches the
model's judgment instead.

Limits cut the feedback instead of failing the review: at most 20 threads
sent in full, open ones first, newest first; 10 replies per thread; 10 conversation comments; 2,000
characters per comment; and 12,000 bytes in all, filled with the conversation,
then open threads, then decisions. If GitHub's thread resolution cannot be
read, every thread is sent as open.

Decisions are ordered so the ones the model is most likely to reopen come
first: threads on files in the current diff, then newer threads. The first
`[review].prior_feedback_max_resolved` (default 20) that fit in the slots
left by open threads and in the 12,000 bytes are sent in the compact form
above. The rest are **summarized, not dropped**:
each becomes one line with the finding's title line (up to 160 characters)
and the start of its most explanatory human reply (the longest of the last 3,
up to 240 characters), marked `"summarized": true`, within
`[review].prior_feedback_summary_bytes` (default 16,000). Only decisions that
fit neither budget are dropped. A PR with many resolved threads therefore no
longer loses the answers behind them and gets the same findings reopened on
other lines. Summaries also feed the deterministic `suppressed_as_decided`
safeguard. The log reports `resolved_kept`, `resolved_summarized`,
`resolved_dropped` and `resolved_skipped`, and lists the root comment ids of
summarized and dropped threads (`summarized_thread_ids`,
`dropped_thread_ids`) so you can find them on the PR without paths or titles
in the log. Raise `prior_feedback_summary_bytes` if threads are still dropped;
the summaries are sent with every chunk, so they add input tokens to each
model call.

If a person replies to or resolves a thread while the model is reviewing, the
review is still published: Cururu compares the feedback again before
publication and drops any new finding that falls on a thread resolved in the
meantime (same file, within 3 lines), logging the count. The review still
fails, without publishing, when the reviewed code, repository context or
analyzer evidence changed during the call.

Who can record a decision is set by `[review].prior_feedback_resolved`:

- `with_human_reply` (default): any person's reply counts, including the PR
  author's. The author answers for the code and the decision stays on record
  in the thread, next to the finding and its impact.
- `with_reviewer_reply`: only replies from people other than the PR author
  count, for both the prompt and the suppression, so an author cannot record a
  decision alone. Consider it when auto-approval is enabled and resolved
  findings must have been accepted by someone else. If the PR author cannot be
  read, no reply counts.
- `none`: every resolved thread is left out, as before 6.3.0.

### Comment modes

Cururu can post review feedback in two ways, configured via `[review].
comment_mode`:

Set `[summary].logo_url` to an absolute HTTPS URL to show the Cururu logo in the
main summary comment's signature, in place of the ASCII frog. It is omitted by
default and never added to inline finding comments. Set `logo_url = ""` locally
to disable a URL inherited from a shared base.

**`inline` (default)** — one review comment anchored to each finding's diff
line, like a normal human review. Comments carry the severity, finding, and
suggestion, with line-level highlights on the changed lines. Previously
published findings remain as history. On later reviews Cururu avoids posting a
finding again when the same file and normalized finding content were already
commented on, even if the line moved; new findings receive new comments.

**`summary`** — a single compact comment in the change-request conversation
with a findings table, tokens, and cost. It updates in place via a marker and
does not remove historical inline comments.

The action requires `pull-requests: write` and `issues: write` permissions to
post inline comments and the summary comment respectively.

### Summary

| `show_cost` | Show provider-reported cost |
| `review.recommendations` | Opt in to one additional LLM configuration recommendation after recognized output truncation; may incur extra provider cost. Defaults to `false`. |
| `show_usage` | Show token counts (prompt, completion, cached, reasoning) |

### Policy and profiles

The optional `[policy]` section controls how findings are retained and whether
the Action fails. `fail_on = "off"` is the default and never blocks existing
consumers.

| Field | Default | Description |
|---|---:|---|
| `minimum_confidence` | `0.65` | Minimum confidence from the model (`0..=1`) |
| `max_findings` | `30` | Upper bound on findings posted, not a target. When more findings pass `minimum_confidence`, the most severe are kept and, within a severity, the most confident |
| `fail_on` | `off` | `off`, `critical`, `high`, `medium`, or `low` |
| `allowed_severities` | all | Severities retained in the result |
| `suggested_changes` | `false` | Enable safe one-line GitHub suggestions |
| `incremental` | `false` | `true`: skip a run when the current head already has a Cururu summary (a re-run or a duplicate trigger); a new push is still reviewed whole. `"changed_files"`: that, plus re-review only the files whose PR patch changed since the last published review; see [Cost across pushes](#cost-across-pushes) |
| `synthesis` | `false` | Enable cross-chunk synthesis |
| `focus` | `[]` | Review focus hints such as `security` or `tests` |

Built-in profiles can be selected with `review.profile`: `balanced` (default),
`strict`, `security`, or `minimal`. Explicit `[policy]` fields override the
selected profile.

### Analyzer evidence

Cururu does not guess or execute a project's linter. Projects choose and run
their own tools in CI, then optionally provide SARIF evidence:

```toml
[analysis]
enabled = true
manifest = "artifacts/analysis.json"
sarif_paths = ["artifacts/**/*.sarif"]
max_findings = 100
require_current_head = true
```

SARIF findings are normalized into the same review format, limited to changed
files, deduplicated with LLM findings when synthesis is enabled, and posted in
the same comments. This works with compiler diagnostics, linters, security
scanners, and custom analyzers without Cururu knowing the project's technology.
Cururu only reads the files; it never executes commands from the repository.

The optional manifest records tool lifecycle separately from diagnostics:

```json
{
  "schema_version": 1,
  "commit_sha": "<head sha>",
  "tools": [
    {
      "name": "cargo-clippy",
      "status": "failed",
      "exit_code": 101,
      "message": "compilation failed",
      "sarif_path": "artifacts/clippy.sarif"
    }
  ]
}
```

Supported statuses are `passed`, `failed`, `not_run`, `skipped`, and
`timed_out`. A stale `commit_sha` is rejected when `require_current_head` is
enabled, preventing evidence from another PR revision from being presented as
current.

Cururu can also ingest analyzer evidence reported through GitHub **Check Runs**
annotations instead of a SARIF artifact:

```toml
[analysis]
enabled = true
check_runs = true
check_run_names = ["clippy", "rust-clippy"]
```

`check_run_names` is optional; when empty, annotations from all non-successful
check runs on the head commit are used, except Cururu's own `Cururu review` and
`Cururu triage` checks (another PR on the same commit updates them during a
review). Notice-level annotations, such as a workflow's `::notice::` lines,
become low findings on changed files but do not mark the check runs as failed.
This requires the workflow token to have `checks: read` permission:

```yaml
permissions:
  contents: read
  checks: read
```

Annotations are normalized to the same review format, filtered to changed
files, and deduplicated with LLM findings when synthesis is enabled.

## Environment variables

Secrets are always passed through GitHub Actions secrets / environment, never
through repository configuration.

| Variable | Required | Default | Description |
|---|---|---|---|
| `GITHUB_TOKEN` | yes | — | GitHub API token (automatic in Actions) |
| `CURURU_BOT_LOGIN` | no | App slug / `github-actions[bot]` / `cururu[bot]` | Bot login accepted as Cururu's own when GitHub cannot resolve `/user` |
| `LLM_API_KEY` | yes | — | LLM provider API key |
| `LLM_BASE_URL` | no | provider default | Override API base URL |
| `LLM_MODEL` | no | provider default | Override model name (with `[review.model_routing]`, it must be in `allowed_models` and wins over the rules) |
| `LLM_TEMPERATURE` | no | `0.1` | Override response randomness |
| `LLM_MAX_OUTPUT_TOKENS` | no | `8000` | Override maximum response tokens |
| `LLM_REASONING_EFFORT` | no | provider default | Reasoning effort for OpenAI-compatible providers (`none`, `minimal`, `low`, `medium`, `high`, `xhigh`) |
| `CURURU_PROVIDER` | no | `openrouter` | Override provider name |
| `CURURU_IGNORE` | no | lockfiles, dist, build | Comma-separated globs to skip in diff |
| `CURURU_MAX_DIFF_BYTES` | no | `180000` | Hard cap for reviewed diff size |
| `CURURU_CHUNK_BYTES` | no | `45000` | Chunk size before each LLM call |
| `CURURU_LANGUAGE` | no | `pt-BR` | Review language (overrides TOML) |
| `CURURU_PROFILE` | no | `balanced` | Review profile |
| `CURURU_FAIL_ON` | no | `off` | Fail the action at a severity threshold |
| `CURURU_EVALUATOR_MODE` | no | disabled | Enable TypeSafe Jev in `observe` or `filter` mode |
| `CURURU_EVALUATOR_ALLOWED_REPOSITORIES` | when evaluator is enabled | — | Comma-separated local allowlist (`owner/repo` or full Git remote identity) authorizing code to be sent to TypeSafe |
| `TYPESAFE_API_KEY` | when evaluator is enabled | — | TypeSafe API key; keep in a local secret store or CI secret |
| `TYPESAFE_MODEL` | no | `jev-latest` | TypeSafe model alias or version |

### Optional Jev evaluator

The evaluator is disabled unless `CURURU_EVALUATOR_MODE` is explicitly set and
the current repository is listed in `CURURU_EVALUATOR_ALLOWED_REPOSITORIES`.
Keep that allowlist in the operator's local environment or trusted CI settings;
it is intentionally not accepted from `.cururu.toml`. When enabled, Cururu sends
finding metadata and changed-code evidence to TypeSafe's `/v1/systemone` API to
judge defect probability and severity. Do not authorize repositories whose code
must not be sent to this remote service. Each request is limited to 100 findings,
8,000 evidence characters per finding, and 64,000 evidence characters total;
findings beyond those limits remain unevaluated.

- `observe` records and displays Jev's judgments without changing which findings
  Cururu publishes.
- `filter` suppresses a finding when Jev selects `ignore` or gives a defect
  probability below `0.5`; it may also update the severity of findings it keeps.
  Suppressed findings and judgments remain in the dry-run JSON and the summary
  comment's audit section.

An evaluator request/configuration error fails the review rather than silently
falling back to unfiltered publication. Cururu uses a two-minute request timeout
with no internal retries; the webhook delivery queue may retry a failed review
up to five times. Jev's probability/confidence is a model judgment, not proof
that a finding is correct. Keep the evaluator key outside `.cururu.toml`;
repo-controlled configuration cannot enable it or provide keys.

The optional Action input `expected_head_sha` pins a run to the head SHA from
its triggering event. Cururu refuses to publish if that SHA no longer matches
the reviewed PR head. The generated workflow sets this input automatically;
other workflows should pass
`${{ github.event.pull_request.head.sha || '' }}` when available.

## Self-hosted GitHub App

Cururu can also run as a webhook service you operate. It supports PostgreSQL or
SQLite for its durable, deduplicated webhook queue. The deployment guide covers
GitHub App permissions/events, private shared-config access, Compose setup,
SQLite online backups and optional Litestream replication:

**[Self-host the Cururu GitHub App](docs/deployment/github-app.md)**

Every operator creates a separate GitHub App whose webhook points to that
operator's Cururu deployment. The repository does not provide a shared App or
central webhook endpoint.

## Fork safety

The example workflow uses `pull_request_target` so the action runs in the
repository context, not the fork. Cururu reads the diff and context files
through the GitHub API and never executes code from the PR branch.

### Allow `pull_request_target` on public repositories

From December 2, 2026, GitHub blocks `pull_request_target` by default on
public repositories that have no Actions event policy for it (until then it
only reports, in evaluate mode). Cururu needs the event to review pull requests
from forks with the LLM key, so allow it explicitly, scoped to the Cururu
workflow only:

```bash
gh api -X POST -H "X-GitHub-Api-Version: 2026-03-10" \
  repos/OWNER/REPO/actions/policies --input - <<'JSON'
{
  "name": "Allow Cururu review triggers",
  "enforcement": "active",
  "conditions": {
    "workflow_path": {
      "include": [".github/workflows/cururu-review.yml"],
      "exclude": []
    }
  },
  "rules": [{
    "type": "restrict_action_events",
    "parameters": { "allowed_events": ["pull_request_target", "issue_comment"] }
  }]
}
JSON
```

`allowed_events` is an allow-list for the workflows the policy targets: keep
it limited to the Cururu workflow and list every event that workflow uses. An
organization can create the same rule once with
`POST /orgs/ORG/actions/policies` and `conditions.repository_name` (or
`repository_property`) selecting the repositories. Only allow the event for
workflows like Cururu's that never check out, build, or run PR code with
secrets or a write token; see GitHub's
[guide to `pull_request_target`](https://docs.github.com/en/actions/reference/security/securely-using-pull_request_target).

Analyzer evidence (`[analysis]`) usually means building the PR, so run the
analyzers in a separate `pull_request` workflow without secrets and a
read-only token, upload the manifest as an artifact, and have the Cururu
review job download it as data for the PR head (with `actions: read`) instead
of building inside the `pull_request_target` workflow. When no finished run
exists for the head, write a manifest with the tools as `not_run`: Cururu
fails the review when the configured manifest is missing. The
[cururu-demo](https://github.com/lucaswilliameufrasio/cururu-demo) workflows
show this split.

That evidence is produced by the pull request: its code runs in the analyzer
job, and on `pull_request` a PR can even change the analyzer workflow, so it
can forge the manifest or SARIF (the head check only rejects stale evidence).
Cururu treats analyzer output as untrusted data and uses its status only as a
veto for [auto-approval](docs/auto-approval.md): a forged `passed` removes that
veto but cannot approve a PR by itself. Do not treat analyzer status as proof
that a PR is safe.

## Local development

```bash
export CURURU_SCM_TOKEN=token_xxx
export CURURU_CHANGE_REQUEST_NUMBER=123
export LLM_API_KEY=sk_xxx

# If this checkout's origin remote does not identify the target repository:
export CURURU_REPOSITORY=owner/repo
cargo run -- print-diff
cargo run -- dry-run
cargo run -- review
cargo run -- print-config
```

The CLI resolves the repository from `CURURU_REPOSITORY` first, then from the
checkout's `origin` remote. `GITHUB_REPOSITORY` remains supported for existing
GitHub Actions workflows. `CURURU_CHANGE_REQUEST_NUMBER` and `CURURU_SCM_TOKEN`
are the provider-neutral names; `PR_NUMBER` and `GITHUB_TOKEN` remain compatible
aliases. When no change-request number is supplied, the GitHub adapter can
resolve it with an authenticated `gh pr view` in the current checkout. This
release ships the GitHub adapter; the core uses SCM and LLM
provider interfaces so other adapters can be added without rewriting review
logic.

### Using the CLI in a consuming repository

Open the [Cururu Releases page](https://github.com/lucaswilliameufrasio/cururu/releases)
and choose the latest stable release and archive matching your operating system
and architecture. Verify its published SHA-256 checksum before installing it.
Example for Linux x86_64 (replace `VERSION` with the selected release tag):

```bash
VERSION=vX.Y.Z
ASSET=cururu-x86_64-unknown-linux-gnu.tar.xz
BASE="https://github.com/lucaswilliameufrasio/cururu/releases/download/$VERSION"
curl --fail --location "$BASE/$ASSET" --output "$ASSET"
curl --fail --location "$BASE/$ASSET.sha256" --output "$ASSET.sha256"
sha256sum --check "$ASSET.sha256"
mkdir -p "$HOME/.local/bin"
tar -xJf "$ASSET" --strip-components=1 -C "$HOME/.local/bin"
export PATH="$HOME/.local/bin:$PATH"
cururu init
```

On Windows, select the matching archive from the same Releases page and verify
its checksum before extracting:

```powershell
$Version = "vX.Y.Z"
$Asset = "cururu-x86_64-pc-windows-msvc.zip"
$Base = "https://github.com/lucaswilliameufrasio/cururu/releases/download/$Version"
Invoke-WebRequest "$Base/$Asset" -OutFile $Asset
Invoke-WebRequest "$Base/$Asset.sha256" -OutFile "$Asset.sha256"
$Expected = ((Get-Content "$Asset.sha256" -Raw).Trim() -split '\s+')[0].ToLowerInvariant()
$Actual = (Get-FileHash $Asset -Algorithm SHA256).Hash.ToLowerInvariant()
if ($Actual -ne $Expected) { throw "Checksum verification failed for $Asset" }
Expand-Archive -Path $Asset -DestinationPath ".\cururu-cli" -Force
$Exe = Get-ChildItem ".\cururu-cli" -Filter "cururu.exe" -Recurse | Select-Object -First 1
if (-not $Exe) { throw "cururu.exe was not found in the verified archive" }
& $Exe.FullName init
```

Each release includes per-platform archives and SHA-256 checksums. To use a
different version or architecture, select the matching archive from that
release's assets and update `VERSION`/`ASSET` above. Alternatively, install the
selected release tag from source with Rust/Cargo installed:

```bash
cargo install --git https://github.com/lucaswilliameufrasio/cururu --tag "$VERSION" --locked
cururu init
```

`cururu init` creates the starter `.cururu.toml` and
`.github/workflows/cururu-review.yml`. It will stop rather than overwrite either
file. Add `LLM_API_KEY` in the repository's Actions secrets and review the
workflow permissions before enabling it.

| Command | Purpose | Required context |
|---|---|---|
| `cururu init` | Scaffold the config and Action workflow | Run in the consumer repository |
| `cururu print-config` | Print merged local config without secrets | Local `.cururu.toml`; `GITHUB_TOKEN` or `CURURU_SHARED_CONFIG_TOKEN` for a shared remote base |
| `cururu print-diff` | Print the current change-request diff | SCM access token or authenticated `gh`, active change-request context, and a repository identity from `CURURU_REPOSITORY` or the Git `origin` remote |
| `cururu dry-run` | Review a change request and print JSON without posting comments | SCM context plus `LLM_API_KEY` |
| `cururu review` | Review a change request and publish comments | SCM context plus `LLM_API_KEY` and write permissions |
| `cururu serve` | Run the self-hosted GitHub App webhook service | GitHub App settings, `LLM_API_KEY`, and `CURURU_DATABASE_URL` |
| `cururu backup-sqlite <path>` | Make an online SQLite backup | SQLite `CURURU_DATABASE_URL` and a new destination path |

## Comment commands

The example workflows also listen for `issue_comment`. Authorized repository
collaborators can request an explicit review with:

```text
/cururu review
/cururu review --full
```

Automatic reviews run for `opened`, `synchronize`, `reopened`, and
`ready_for_review`. Draft PRs are intentionally skipped during draft pushes and
reviewed when changed to ready; authorized collaborators can still request a
manual review with `/cururu review`.

With the self-hosted GitHub App, `/cururu approve <digest>` approves exactly the
candidate shown in the `Cururu review` check (the full 64-character digest is
required). Mention answers are posted directly, because a collaborator asked
for them explicitly.

Only exact commands are accepted. The commenter must have `write`, `maintain`,
or `admin` permission, and comment text cannot change the model, endpoint,
prompt, or secrets.

## Commands

```
cururu init           Add a starter .cururu.toml and GitHub Actions workflow
  cururu print-diff     Print the change-request diff
cururu dry-run        Review and print JSON, do not post comment
cururu review         Review and prepare a candidate for approval (no comment)
cururu publish-approved-review   Publish an Action candidate from an approved job
cururu approve-hosted-review     Inspect and approve a hosted candidate
cururu setup auto-approval       Preview (or --write) an opt-in auto-approval policy
cururu setup limits              Suggest diff and output-token limits from recent PRs
cururu status                    Show which Cururu features are enabled
cururu print-config   Print merged configuration
```

The retired `agent-review` command is hidden from help and still fails with a
pointer to `api-review` or MCP. `prepare-review`, `api-review` and
`review-local` share the same source flags (`--local`, `--files`, `--stdin`,
`--codebase`/`--codebase-path`, `--pr`); the old `--path` spelling remains an
alias for `--codebase-path`.

Run `cururu init` in a repository to create `.cururu.toml` and
`.github/workflows/cururu-review.yml`. It refuses to overwrite either file.
Review the generated files and add `LLM_API_KEY` as a repository secret before
enabling the workflow. `cururu print-config` can inspect the local TOML without
GitHub Actions or an LLM key; set `GITHUB_TOKEN` when the config references a
private shared base.

## Security

See `SECURITY.md`.
