# Results, scoring, and comparison

What a run produces, how it's scored, and how to diff two runs. For the short
version, see [Scoring](../README.md#scoring) in the README.

## Where results are saved

Runs are saved under a **results root**: a directory with a `.caliper/` in it.
Every command resolves the same one: the nearest `.caliper/` at or above your
working directory, without leaving the git repository. The first run of a
project creates it at the repository root.

```
my-project/            <- .caliper/results/<spec>/<run id>.json lands here
├── .git/
├── .caliper/
└── evals/
    └── my.eval.yaml   <- `caliper run` from here finds the root above
```

So `caliper run evals/my.eval.yaml` and `caliper report my` agree wherever in the
project you run them from. To give a subdirectory its own history, such as a
package in a monorepo with its own eval suite, create the marker yourself:

```bash
mkdir .caliper
```

The nearest root wins, so everything under that directory files its runs there.
See [ADR 0022](adr/0022-saved-runs-live-at-a-discovered-results-root.md).

## Scoring

Every attempt carries a typed **outcome**, so infrastructure and judge noise
aren't scored as task failure:

| Outcome | Meaning | Counts toward the score? |
| --- | --- | --- |
| `pass` | satisfied the task's judge(s) | ✅ success |
| `task_fail` | the skill genuinely failed the task | ✅ attempt |
| `cheat` | a forbidden-file read was detected | ✅ attempt |
| `infra_error` | harness failure: nonzero exit, a detected rate limit or spending cap, or no model call observed (nothing parsed, no tokens) | ❌ unusable |
| `timeout` | exceeded the time budget with no result | ❌ unusable |
| `judge_error` | the judge produced no verdict (unparseable, malformed or errored autorater) | ❌ unusable |
| `not_checked` | the task has no `expect:`/`assert:`, so it's a trigger probe | ⊘ not asked |

An unavailable model or a failed login, for the agent or the judge, isn't an
outcome: either would fail every attempt alike, so it stops the run with exit
`2` instead.

`not_checked` is neither a result nor an error. It leaves the denominator like an
unusable attempt, but nothing went wrong, so it's never reported as an error and
its tokens aren't counted as wasted spend.

The primary metric is the **raw success rate**: how often a *single* run works,
computed over the **usable** attempts (the ones that got a fair shot). Unusable
attempts leave the denominator and are reported as a separate "N unusable"
count:

```
usable  = pass + task_fail + cheat
score   = successes / usable                # raw rate; None if usable == 0
```

Two secondary views are kept for anyone who wants them. They're shown under
`--verbose`, and on every task in the JSON as `pass_at_k` / `pass_hat_k`:

```
pass@k  = 1 - (1 - score) ^ usable   # P(≥1 of k passes)
pass^k  = score ^ usable             # P(all k pass)
```

**Which one to look at** depends on how the skill is used:

| The question you're asking | Metric | For a `1/3` skill (k=3) |
| --- | --- | --- |
| How reliable is a **single** run? *(default)* | **success rate** | `33%` |
| If I **retry** up to k times and keep any win, do I get one? | `pass@k` | `70%` |
| Will it work on **every** run, no exceptions? | `pass^k` | `4%` |

Use **`pass@k`** when retrying is cheap and you keep the winning run. It's the
optimistic view, always **≥** the raw rate. Use **`pass^k`** when the skill runs
unattended and one failure breaks the chain. It's the strict view, always **≤**
the raw rate. Caliper leads with the raw rate because `pass@k` flatters flaky
skills (`1/3 → 70.4%`).

The aggregate is the average task success rate, skipping tasks with no usable
attempts. To get a delta against the bare agent, run the same tasks with
`--ablate` and `caliper compare` the two saved runs.

### Setup and cleanup failures

A failed `setup:` records an `infra_error` attempt without running the agent or
judge, even if a previous attempt left files behind. `cleanup:` is attempted
after setup failure, agent failure, timeout, and interruption. A failed cleanup
doesn't change the measured outcome, but the report highlights it and
`caliper run` exits `2`.

Each hook failure is saved in `AttemptRecord.hook_failures` (when an attempt was
recorded) and in `RunMeta.hook_failures`, with `task_id`, `attempt`, `phase`,
`exit_code`, and captured `output`. The run-level list also keeps cleanup
failures from interrupted attempts that have no attempt record.

### Stopping early with `--fail-fast`

`--fail-fast N` stops scheduling new attempts for a task after N consecutive
`infra_error` or `timeout` outcomes (the default, `0`, runs all k). An
early-stopped task is tagged `aborted`, with `·` marks for the attempts that never
ran. If every completed attempt was unusable,
its `score` stays `null` and it's skipped in the aggregate.

## Parallelism and stopping a run

Each attempt is one agent session, so a 3-task spec at `--k 3` costs 9 sessions,
run 4 at a time by default.

`--workers` counts **attempts**, not tasks. Every (task, attempt) pair is
scheduled independently, so `--k 10 --workers 4` on a one-task spec runs four
attempts at a time. They're ordered round-robin (attempt 1 of every task, then
attempt 2 of every task), so a run that stops early leaves a shallower sample of
*every* task rather than a complete sample of the first few.

The exception is `--fail-fast N`, which keeps each task's attempts in order,
because the streak it counts only means something sequentially. Different tasks
still run side by side.

Raise `--workers` deliberately: concurrent agents share your upstream rate
limit, and a throttled attempt lands as an `infra_error` that costs money and
measures nothing.

An interrupted run is marked wherever it's read: `caliper list` flags its score
with `⊘`, and `caliper compare` warns when either side stopped early, since a
shallower sample can move a delta on its own.

**A throttled attempt is retried, not counted.** When the provider answers 429,
overloaded, or 503, that invocation measured nothing, so Caliper retries it
twice (2s then 4s, jittered) and records the result as **one** attempt with a
`retries` count. The score's denominator is attempts, never spawns. A run that
retried anything says so under its usage summary. Two failures are deliberately
*not* retried: a timeout (nothing says the next spawn is faster) and a bare crash
(retrying would hide a defect that reproduces). `--fail-fast` counts
attempts, not spawns, so a streak of N can cost up to 3N spawns. A retry reuses
the attempt's workdir, so the saved `transcript` holds every spawn's turns in
order: work a throttled spawn left behind is graded, and checked for cheating,
with the rest.

**A spending cap stops the run.** A cap or usage limit won't clear before the
last attempt, so Caliper aborts instead of spending every remaining attempt
hitting the same wall. It saves what already ran and reports the cap as the
cause.

**Ctrl-C stops a run without losing it.** The first interrupt kills the agents in
flight, skips attempts that hadn't started, and saves everything that already
ran as an ordinary run file. It's scored over the attempts it has, with
`interrupted: true` in `RunMeta` and an `interrupted` status row in the report header. The
exit code is `130`. Attempts the interrupt itself killed are dropped rather than
recorded as failures. Press Ctrl-C again to quit immediately without saving. A
fatal backend error mid-run (an expired credential, say) saves the same way
before reporting the error.

## Comparing two runs (`caliper compare`)

`caliper compare <A> <B>` diffs two saved runs of the *same* eval, task by task.
Use it for an ablation (the skill removed vs present), a full skill against a
shortened variant, or the same skill at two points in time.

```bash
# Latest run of each spec (a bare spec name resolves to its latest run)
caliper compare commit-simple-full commit-simple-short

# Pin specific runs by pointing at their results JSON
caliper compare .caliper/results/demo/2026-07-01T10-00-00Z.json \
                .caliper/results/demo/2026-07-02T09-00-00Z.json

# Machine-readable diff for a ship / no-ship decision
caliper compare A B --format json
```

Each positional (`A`, `B`) is addressed exactly like `report`'s argument: a spec
name (which resolves to its latest run) or a path to a results JSON. To pin a
historical run, name its JSON path. `caliper list <spec>` shows each run's ID and
what it ablated.

For a script or an agent, `caliper list <spec> --format json` prints the same
runs, oldest first, one object each:

```json
[
  {
    "run": "2026-11-15T17-02-11Z",
    "path": "/home/me/project/.caliper/results/inbox-triage/2026-11-15T17-02-11Z.json",
    "k": 3,
    "tasks": 5,
    "score": 0.8,
    "ablated": ["inbox-triage"],
    "interrupted": false
  }
]
```

`path` is absolute, and is what `compare` takes. `score` is the success rate as
a fraction, and `null` when the run measured nothing. A file that can't be read
keeps its row, with `null` in every field but `run` and `path`, plus an `error`.

<!-- Terminal output of `caliper compare`, rendered to SVG so the box-drawing
     table stays aligned on every screen. Regenerate with:
       python docs/render_readme_samples.py -->
![caliper compare of two commit-simple runs: commits cleanly holds at 100%, handles conflict regresses 100% to 20% (-80 pp), pushes upstream becomes unmeasured; success 100% (10/10) to 60% (6/10), -40 pp; 1 regression, 1 unmeasured, and unmatched tasks on each side](assets/compare-runs.svg)

How to read the diff:

- **The header compares the two environments.** Each row (engine, CLI, judge,
  judge CLI, skills, MCP servers, setup) shows A and B side by side, and collapses to
  `same` when they match, so the rows that differ are the ones you read. A
  difference that is the experiment (the subject of an ablation pair, or the
  engine in a harness comparison) is cyan; one that confounds the result is
  yellow and has a warning below the table. A different CLI version is yellow
  too, since an upgrade can explain a regression, but it never stops the
  comparison. A run saved before versions were recorded shows `unknown`.
- **The two runs are the column headers**: `before` is A, `after` is B. An
  ablation pair is titled `without <subject>` and `with <subject>`; when the
  removed side is the bare agent, it reads `without any skills or servers`.
- **Each cell is a rate and the attempts behind it**: `60%  ✓ ✗ ✓ ✗ ✓`. Above
  k=5 the marks collapse to a tally (`✓9 ✗1`). `⊘` is an unusable attempt and
  `·` one that never ran.
- **Tasks are matched by name**, so reordering doesn't matter. A task in only one
  run is listed as **unmatched** and left out of the delta.
- **`Δ` is `after − before`, in percentage points** (60% → 100% is `+40 pp`).
  The `Success` footer averages only the tasks measured on both sides, so it
  stays like-for-like, and shows the pooled pass count (`16/20 ✓`) when that
  count agrees with the average. A negative Δ renders red and flags a
  **regression**.
- **Unusable attempts can't fake a loss.** A side with no usable attempts (rate
  limit, timeout, judge error) shows `—` and never counts as a regression.
- **Token, wall-clock, and tool-time deltas are secondary** and relative
  (`-30%`), never a regression: a drop is green (cheaper or faster), a rise red
  (a trade-off to weigh). Each side also shows the cost of one attempt. When
  both runs report tool time, a `Tools` footer row appears below `Wall`
  (`tool_delta` in JSON, `null` when either side lacks tool timing). Only the
  score feeds `has_regression`.
- **Activation is its own table**, shown when a task's activation moved, and a
  single line when nothing did. `--verbose` adds a table of pass@k and pass^k.
- **A different tool environment warns.** Two runs configured with different
  `mcp:` servers, where only one loaded your user customizations, or both did on
  different setups, get a warning below the table saying how to match them: tool
  availability can move the score for reasons unrelated to the skill. Two
  different backends with user customizations warn too, since each CLI loads its
  own setup; isolate both runs (`--no-user-customizations`) for a harness comparison.
- **A different judge warns** (`judge_mismatch`). When an LLM judge graded
  both runs and the judge backend or model differs, part of the delta may be a
  stricter or looser grader. Re-run with the same `--judge-model`. A judge left
  on its CLI's default model shows as `<backend> · default model` in the header
  (`<backend> (default model)` in the warning); when the CLI
  reports the model it ran (claude-code, codex, pi, and opencode do), that model is compared, so the
  warning can fire even when neither run named one. Runs where no LLM judge ran
  (`assert:`-only, or saved before `judge_seconds`) never trigger it.

  Two engines run without `--judge-model`, so each graded itself:

  ```console
  $ caliper run hello.eval.yaml                  # claude-code runs and grades
  $ caliper run hello.eval.yaml --model codex    # codex runs and grades
  $ caliper compare <claude-code run> <codex run>

   CALIPER   compare  hello   k=3
            A                                B
  run       2026-09-27T10-00-00Z             2026-09-27T11-00-00Z
  engine    claude-code · claude-opus-5-5    codex · gpt-5-codex
  judge     claude-code · claude-opus-5-5    codex · gpt-5-codex
  skills    hello                            same
  setup     isolated                         same
  …
   ⚠ judges differ  part of the delta may be a stricter or looser grader rather
     than the agent; re-run with the same --judge-model for a like-for-like
     comparison
  ```

  The judge row turns yellow, and the note keeps the why. `--format json` keeps
  caliper's full warning sentence.


  Pass the same judge to both runs, for example `--judge-model claude-code`, and
  the warning goes away.

`--format json` serializes the full comparison (per-task scores, deltas,
regression flags, unmatched lists, warnings, `skill_drift`, and per-side usage)
for scripting. Each `skill_drift` entry carries the member's `name`,
`source_kind`, and the two sides' `a_ref`/`b_ref`, so a script sees drift for
*every* member, including path sources that don't raise a warning.

`caliper compare` deliberately doesn't set a failing exit code on a regression.
It flags any drop at all, however small, and at small k that fires on noise
about as often as on a real change. Gating a pipeline belongs on a bar you set
*before* the run, which is what `caliper run`'s exit code `3` is reserved for.

## Token and time usage

The success rate tells you *whether* a skill works; usage tells you what it
**costs**. Two runs can score the same while one burns twice the tokens or
spends most of its wall time inside slow tools. Caliper records **token
volume**, **wall-clock time**, and **tool time** (`tool_seconds`) per attempt
and rolls them up per run.

Tool time is the **wall-clock union** of top-level tool execution intervals
during an attempt — a slice of wall-clock time (`part of wall`), never added on
top of it, so parallel tool calls count once over their overlap and nested or
subagent calls are not double-counted
([ADR 0050](adr/0050-tool-time-is-the-wall-clock-union-of-tool-calls.md)). Judge
latency is recorded separately as `judge_seconds` and summarized in its own
`judge time` note; unlike tool time, it isn't part of wall time (`not in wall`),
which stays the agent's own time, and it only appears when a judge ran.

The footer of the results table, then the notes under it:

```
 Overall          100%  28/28 ✓     1.5M  6m 18s
 per attempt                         51K   12.0s

 ⊘ 2 unusable
  2 timeout  excluded from the score · spent 180K tokens, 42s
 · tokens  1.2M in / 340K out
 · tool time  2m 48s · 5.6s per attempt · 44% of wall  part of wall
 · judge time  1m 2s · 3.1s per graded attempt  not in wall
```

- The results table has a per-task `cost` column (tokens, then wall time), so you
  can spot the expensive task at a glance. Its footer totals the run and gives
  the cost of one attempt.
- In the `tokens` note, **`in` = input + cache_read + cache_creation** and **`out` =
  output**. The **unusable** slice (timeout, infra error, judge error) is broken
  out separately, so wasted spend stays visible without distorting the
  per-attempt average.
- In the `tool time` note, total tool time is followed by the per-attempt
  average (over timed usable attempts) and the percentage of timed wall time.
  In task panels, each attempt with recorded tool time shows `(Xs tools)` beside
  its duration.
- **Per-tool and MCP breakdowns:** when transcripts carry per-call tool
  durations, the `MCP servers` table adds a `time` column showing each server's
  cumulative tool time across activation-admissible attempts (matching its
  `called in` denominator), and `--verbose` adds a `Tools` table (`Tool`,
  `calls`, `total`, `avg`, slowest first, subtitled `per-call sums, from
  transcripts`). `--verbose` `Tools` includes timed-out transcripts so hung
  tools surface in diagnostics, and shows `timed/total` (for example `1/3`) in
  `calls` when only a subset of a tool's calls were timed so `avg` stays
  unambiguous. Because parallel tool calls overlap, these per-call sums can
  exceed an attempt's wall-clock union `tool_seconds`.
- **Support:** `claude-code`, `codex`, `pi`, `hermes`, `antigravity` and
  `opencode` all report token usage, and all six report tool time (on `hermes`,
  modern builds that expose `timings.available` do; legacy batch-flushed builds
  leave `tool_seconds` as `null` — see
  [Tool time by backend](backends.md#tool-time-by-backend)). A backend or saved
  run that can't report tokens or tool time leaves the fields `null` and omits
  the note (or renders `—`). `codex` includes cache in its `input_tokens`, so
  it's normalized to the non-cached contract below.
- **Dollar cost is deliberately not tracked**, because it's inconsistent across
  backends. Tokens are the volume signal; derive a dollar figure downstream if
  you need one.
- **An ablated run is an ordinary saved run**, so the ablated-vs-full view is
  `caliper compare` like any other diff: same table, attempt marks, and
  token/wall/tool deltas.

## Results JSON

Saved runs serialize `RunResults`:

- `RunResults` has `run` (`RunMeta`: `spec`, `timestamp`, `k`, plus engine and
  environment metadata below), `skill_snapshots`, `task_results`, and
  `aggregate`.
- Each `TaskResult` records `task_id`, `task_name`, `attempts`, and derived
  `successes`, `usable`, `unusable`, `score`, `pass_at_k`, and `pass_hat_k`.
- Each `AttemptRecord` records `attempt`, `output`, `duration_seconds`,
  `outcome` (with derived `passed` and `cheated`), `cheat_evidence`,
  `assert_passed`/`assert_evidence`, and
  `autorater_passed`/`autorater_reasoning`, alongside `tool_seconds`,
  `judge_seconds`, and `retries`.
- `AggregateScore` records `avg_score`, `scored_tasks`, and `per_task`
  (`TaskScore` entries of `task_id`, `task_name`, `k`, `successes`, `score`),
  alongside the activation fields below.

A results file whose numbers are impossible — a negative count or duration,
a score outside 0–1, `k` below 1, or NaN — is refused as unreadable rather
than rendered.

### Usage and transcript fields

- Each `AttemptRecord` has an optional `usage` object that splits tokens four
  ways:
    - `input_tokens`: prompt, excluding cache
    - `output_tokens`: generated output
    - `cache_read_tokens`: cache hits
    - `cache_creation_tokens`: cache writes

  The four are **disjoint**, so the computed `total_tokens` never double-counts.
  Wall-clock time comes from `duration_seconds`.
- Each `AttemptRecord` has an optional `tool_seconds`: the wall-clock union of
  top-level tool execution intervals during the attempt (a slice of
  `duration_seconds`, never added on top of it). `null` means unmeasured (a
  legacy saved run, older batch-flushed Hermes, or an attempt that failed before
  parsing a stream); `0.0` means measured on a supporting run where zero tools
  ran. On streaming backends (`claude-code`, `codex`, `pi`, `antigravity`),
  in-flight tools on `timeout` close at the timeout (recording both
  `tool_seconds` and a hung `TranscriptTurn`); `opencode` (stdout emits only on
  terminal tool states) and `hermes` (post-run session export without a live
  timeout anchor) time completed tools only. Throttled retries sum
  `tool_seconds` across spawns (staying `null` when none reported it).
- Each `AttemptRecord` also has an optional `transcript` array of ordered turns
  (`role`, `content`, `tool_name`/`tool_input`/`tool_output` when present, and
  per-call `duration_seconds` on `role: "tool_use"` turns when the backend
  exposes individual call durations — `null` on non-tool turns, parallel Hermes
  batches, unpaired or untimed calls, or legacy runs). It preserves the full
  tool-call trace for later inspection. Older JSON without the field still loads
  (`transcript` is `null`).
- Each `SkillSnapshot` records `source_kind` (`"path"` or `"git"`) alongside
  `git_repo`/`git_sha`, so a saved run says how each member of the neighbourhood
  was obtained and, for a git source, the exact commit. Older JSON without the
  field still loads and reads as `"path"`.
- Each `SkillSnapshot.files` entry is one file the install copied, keyed by its
  path in the skill directory: every installed file, not only the ones
  `SKILL.md` names. `hash` is over the file's bytes, and `content` is `null` for
  a file that is not UTF-8 text. Runs saved by v0.17 and earlier captured fewer
  files and hashed their decoded text, so comparing one with a newer run can
  report drift once even when nothing was edited.

### Judge input fields

What the LLM judge saw and ran is kept in the JSON for inspection. The default
report shows only the judge's reasoning. `--verbose` adds each task's `expect`
and any script the judge wrote.

- `TaskResult.expect` is the task's `expect:` as it read when the run was
  judged, so the judge's input survives a later edit to the spec.
- `TaskResult.prompt` is the task's `prompt:` as it read when the run ran: the
  request the judge graded the transcript against. It's `null` for runs saved
  before it was recorded.
- `RunMeta.judge_prompt_version` names how the judge renders its prompt: its
  templates and its transcript formatting. With `expect`, `prompt` and an
  attempt's `transcript`,
  `caliper.judge.render_judge_prompt(expect, prompt, transcript)` rebuilds
  the exact prompt the judge was sent, as long as the version matches the
  installed `JUDGE_PROMPT_VERSION`. It's `null` when no task had an `expect:`.
  A task with `history:` also showed the judge its planted turns as prior
  context. The run doesn't save them, so pass the task's history as the fourth
  argument, read from its file, to rebuild that prompt.
- `AttemptRecord.autorater_script` is the Python the judge wrote when it chose
  to check with a script instead of giving a direct verdict. It's saved whether
  the script passed, failed or timed out, because the workdir it ran in is
  deleted once the attempt ends. It's `null` for a direct verdict.

All three are `null` on runs saved before they were recorded.

### Engine fields

- `RunMeta.backend` and `RunMeta.model` are the engine the attempts ran, and
  `RunMeta.judge_backend` and `RunMeta.judge_model` the one that graded them
  ([what gets recorded](backends.md#what-gets-recorded)).
- `RunMeta.effort` is the effort level the attempts ran at, and
  `RunMeta.effort_source` how Caliper knows it: `reported` (the CLI wrote it
  down), `named` (`@<effort>` in `--model`), or `config` (your copied
  claude-code `settings.json` pins `effortLevel`). Both are `null` when the CLI
  ran at its own default, and on runs saved before effort was recorded.
- `RunMeta.judge_effort` is the effort `--judge-model` named, or `null`.

`caliper compare` shows the effort in the engine row, and a different effort
counts as a different engine. Judges at different efforts get the
different-judges warning.

### CLI version fields

- `RunMeta.cli_version` is the first line of `--version` from the CLI the
  attempts ran, for example `2.1.281 (Claude Code)`. It's probed once, before
  the first attempt, from the same binary the attempts spawn.
- `RunMeta.judge_cli_version` is the same for the CLI the judge's autorater
  ran. It's `null` when no task had an `expect:`.

Both are `null` when the probe failed, and on runs saved before they were
recorded. Only the version is saved, never the binary's path.

### Derived totals

- `report --format json` adds a derived `usage_totals` block. The saved JSON
  keeps the raw per-attempt `usage` and `tool_seconds`; totals are always
  derived, never persisted.
- `usage_totals`, and `compare`'s `a_usage` / `b_usage`, carry the per-attempt
  cost the tables print: `tokens_per_attempt` and `wall_per_attempt`, over the
  usable attempts only (unusable spend is its own line), `tool_per_attempt`
  (over timed usable attempts), and `judge_per_attempt`, over the attempts a
  judge graded. Each is `null` when there is nothing to divide by: no usable
  attempt, no tokens reported by a usable attempt (`usable_tokens_reported` is
  `false`), no timed usable attempt, or no judge.
- For tool time, `UsageTotals` exposes `tool_seconds` (sum across all timed
  attempts), `unusable_tool_seconds` (the execution-noise slice),
  `tool_timed_attempts` (attempts with `tool_seconds` present),
  `usable_tool_timed_attempts` (usable timed attempts), and
  `tool_timed_wall_seconds` (wall time of those timed attempts), plus computed
  `usable_tool_seconds` (`tool_seconds - unusable_tool_seconds`),
  `tool_per_attempt` (`usable_tool_seconds / usable_tool_timed_attempts`, or
  `null`), and `tool_share` (`min(1.0, tool_seconds / tool_timed_wall_seconds)`,
  or `null` when there are no timed attempts or timed wall time is `0`).
- `RunComparison` adds `tool_delta` (`b_usage.tool_seconds - a_usage.tool_seconds`
  when both sides have timed attempts, else `null`) alongside `token_delta` and
  `wall_delta`. None of the three ever feeds `has_regression`.

### Activation fields

- Each `AttemptRecord` has `activated`: the skills the agent chose to load,
  recorded on every attempt whether or not the task asserted on it. It's `null`
  when nothing was *observable*: an attempt with the whole neighbourhood ablated
  (no skills installed), or a timeout or infra failure whose truncated transcript
  showed no activation. A bare `[]` in those cases would falsely claim "the
  description never fired", so Caliper never writes one.
- A truncated transcript that *did* show an activation **keeps** it: truncation
  can hide evidence, never invent it. The attempt still stays out of the
  activation score (that denominator excludes `timeout` and `infra_error`), and
  its `activation_passed` is `null`: an observation, never a verdict. See
  *Activation admissibility* in [CONTEXT.md](CONTEXT.md).
- `activation_passed` is the verdict: `null` means **not asserted** (a different
  `null` from `activated`'s, matching the existing `assert_passed` idiom).
- `builtin_activated` lists the **built-in** skills the agent reached for:
  skills the agent CLI ships itself (Claude Code's `claude-api`, say), neither
  declared nor the user's own. They are shown in the report
  (`built-in skills  claude-api 2/4  ship with claude-code · shown, not scored`) and never scored, so they never fail an
  `activates:`. It's `[]` when the CLI listed its skills and none of those
  fired, and `null` when it couldn't be observed: a backend that doesn't list
  them (only `claude-code` does, from its `init` event), or a timeout or
  infra failure that showed none.
- `TaskResult` has `activation_expected` (the task's `activates:` set) plus
  derived `activation_usable` / `activation_successes` / `activation_score`.
- `AggregateScore` has `avg_activation_score`, `activation_tasks`,
  `activation_asserted`, and `activation_per_skill` (per-skill `total`,
  `expected`, `fired`, and `hits`, with derived `recall`, `precision`,
  `opportunities`, `unwanted`, and `unwanted_rate`), alongside `scored_tasks`
  for the execution half.
- `RunMeta.era` records how skills were loaded when the run was made. Runs saved
  before Caliper switched to install-and-discover
  ([ADR 0013](adr/0013-install-and-discover-is-the-only-loading-discipline.md))
  have no era, and **`caliper compare` refuses** to diff across that boundary,
  because those runs measured something else. A *neighbourhood* change between
  two runs of the same era only warns.
- `RunResults.skill_snapshots` is a list, one snapshot per declared skill, since
  a neighbour's `description` is part of what produced the score. Older runs
  carry a singular `skill_snapshot`; they still load, and their missing era is
  what makes `compare` refuse them.
- `RunMeta.mcp_servers` records the `mcp:` servers a run was configured with,
  after any ablation. Together with `RunMeta.ablated`, it lets `compare` check an
  `mcp:` label against what the run actually had, so a spec that dropped a server
  between two runs isn't misread as an ablation of it. It's `None` on a run saved
  before the field existed (unknown, not "none"), and `compare` warns
  (`mcp_mismatch`) when two runs recorded different servers.
- `RunMeta.user_customizations` records whether the run loaded the machine's user
  customizations (the default; `false` when isolated, and on runs saved before the
  field existed), and
  `RunMeta.loaded_user_customizations` the names the backend could identify,
  with kind prefixes: `mcp:gmail`, `skill:personal`, `plugin:review@market`,
  `rules:CLAUDE.md`, `settings:config.toml`. A skill Claude Code synced from
  claude.ai is a `skill:` entry under its own name (`skill:anthropic-skills:pdf`),
  never a built-in skill. Declared names are excluded.
  When the backend cannot list its MCP servers (for example Codex's hosted
  plugins or OpenCode's remote `wellknown` configuration), the other names are still recorded beside an `mcp:(not listed)`
  marker, so a partial inventory is not presented as complete. `None` means
  isolated, or a run saved before the field existed. Loaded user
  servers never appear in `mcp_servers`. `compare` warns (`user_customizations_mismatch`) when only one side
  loaded, or both did with different recorded customization names, and
  (`cross_backend_user_customizations`) when two backends are compared with user customizations.
  Names are compared as sets; file contents, versions and hook behavior are not
  fingerprinted. Older unprefixed inventories still load and conservatively
  differ from new prefixed inventories. User-skill activations appear in the
  attempt's `activated` list and participate in exact-set checks.
  Two runs form an ablation pair only if their recorded customizations agree
  ([ADR 0028](adr/0028-runs-load-user-customizations-by-default.md)).
- `TaskComparison` has `a_activation`/`b_activation`/`activation_delta`/
  `activation_regression`, and `RunComparison` has `has_activation_regression`,
  kept strictly separate from `has_regression`.
- `RunComparison` has `a_matched_activation_avg`/`b_matched_activation_avg`, the
  activation table's footer: the average over the tasks with verdicts on both
  sides. `aggregate_activation_delta` is their difference. All three are `null`
  when no task has verdicts on both sides, as on a skill-ablation pair.
- `RunComparison` names the tasks behind its notes: `regressions`,
  `activation_regressions`, and `unmeasured` (matched tasks left out of the
  success average; trigger probes are never listed).
- `RunComparison` has `a_skills`/`b_skills`: the names of the skills each side
  installed, in snapshot order. They are what the compare header's `skills` row
  shows. A comparison serialized before the fields existed reads them as `[]`.

## Exit codes in detail

The table of codes is in the [README](../README.md#exit-codes).

`2` and `3` are the distinction CI needs: *the eval could not run* is a broken
pipeline, while *the skill did not clear the bar* is the answer you asked for.

A run in which **every** attempt was `infra_error`, `timeout` or `judge_error`
exits `2` and prints a count of each: it's saved for inspection, but it measured
nothing. One usable attempt is enough for `0`, and an all-`not_checked` trigger
probe also exits `0`, since it asked for no verdict and nothing went wrong.

A run that stopped before **any** attempt finished writes no results file,
unless a lifecycle hook failed and its diagnostic needs saving. Exits `2` and
`130` can therefore leave nothing on disk.

A run that stops because the agent's or the judge's CLI is not logged in exits
`2` with a `Not logged in` error that says how to log in. In an interactive
terminal, `caliper run` first offers to run the backend's login command, and
reruns the eval if the login succeeds; pi and agy have none to offer. Elsewhere
(CI, or a coding agent's shell even though it has a terminal), nothing waits for
input.

`caliper compare` deliberately never fails on a regression. It flags any drop
at all, and at small k that fires on noise about as often as on a real change.
Gating belongs on a bar you set before the run, which is what exit `3` is
reserved for.
