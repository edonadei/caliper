# Caliper — Domain Glossary

This file is a glossary only: canonical terms and their meanings. No
implementation details, no specs, no decisions (those live in `docs/adr/`).

## Eval spec

The `.eval.yaml` file. It describes **what** is tested and **how success is
judged** — the task prompts, the `expect:`/`assert:`/`activates:` checks,
`sandbox.forbidden_files`, and the `skills:` [[skill neighbourhood|neighbourhood]]
(a list of [[skill source|sources]]; a task must carry at least one of the three
checks) — and
nothing about *which engine runs or grades* it. The
[[engine as runtime axis]] (backend + model, for both the skill-under-test and
the judge) is deliberately absent from the spec: it is chosen at invocation, not
authored into the file. Consequence: a spec never ages when a model goes stale,
and the same spec can be pointed at any agent without editing it (see
[ADR 0003](adr/0003-cli-agent-backends-only.md) for the sibling decision that shrank the backend set).

## MCP server (declared)

An MCP server the agent-under-test is given access to, declared in the
[[eval spec]]'s top-level `mcp:` block (a mapping keyed by server name). It is a
*capability granted to the agent-under-test for the eval* — part of the run
environment, the sibling of `sandbox:` (which takes capabilities away where
`mcp:` adds them) — not a property of the invocation, which is why it lives in
the spec beside `sandbox:` and not in the [[engine as runtime axis]] (see
[ADR 0008](adr/0008-mcp-servers-are-a-spec-field.md)). It is deliberately *not* nested under
`skill:`: it applies to the agent whether or not the eval uses a skill (a
bare-agent run can still declare `mcp:`). A declared server's credentials are
supplied by reference to a host environment variable, never written into the
committed spec (see [ADR 0009](adr/0009-mcp-secrets-interpolated-at-the-harness-boundary.md)).
On `claude-code` both *local stdio* and *remote (HTTP/SSE)* servers are honored;
the agent's call appears in the transcript as `mcp__<server>__<tool>`. `hermes`
also honors `mcp:` (stdio, plus remote *header-auth*; remote *OAuth* is out of
reach because it needs an interactive browser flow the harness cannot drive),
translating the block into its native `mcp_servers` config key inside the
isolated `HERMES_HOME` — where the same call surfaces as `mcp__<server>__<tool>`
(with deferred `tool_call` wrappers unwrapped into direct tool calls). So a
spec must never hard-code one backend's tool-name spelling in `expect:`/`assert:`
if it is meant to run under any engine ([[engine as runtime axis]]). `codex`
also honors `mcp:` (stdio, plus remote *header-auth*; remote *OAuth* is out of
reach for the same interactive-browser reason as hermes, and caliper's spec
cannot express an OAuth remote anyway), translating the block into
`[mcp_servers.*]` tables inside the isolated `~/.codex/config.toml` — a stdio
server as `command`/`args`/`env`, a remote server as `url` plus a static
`http_headers` map of boundary-resolved literals (codex infers its one
streamable-HTTP transport from the presence of `url`, so caliper's `type:
http`/`sse` distinction collapses onto it). The call surfaces with
codex's `mcp__<server>__<tool>` naming — the *same doubled-underscore form* as
claude-code and hermes, unlike antigravity's single-underscore spelling. Because codex seeds each
attempt from the user's real `~/.codex/config.toml`, its `[mcp_servers.*]` tables
are normalized to *exactly* the declared set (an empty set when no `mcp:` block),
so an isolated attempt never loads the user's personal MCP servers (a run
loads them by default: [[user customizations]]) — the same tool-environment
neutralization hermes performs, needed here despite codex being
stateless because the leak comes from seeding the real config, not from agent
state. `opencode` honors `mcp:` the same way (stdio, plus remote
*header-auth*), in the `mcp` table of the isolated `opencode.json`; its agent
names a call `<server>_<tool>`, which caliper records under the doubled form
`mcp__<server>__<tool>`, matching the longest declared server name. `antigravity`
honors `mcp:` (stdio, plus remote *header-auth*) the same way, recording its
tool calls under the single-underscore form `mcp_<server>_<tool>` (see
[ADR 0043](adr/0043-antigravity-names-a-lazy-mcp-call-by-its-server-and-tool.md)). `pi` also honors `mcp:` natively (stdio, plus remote *header-auth* over Streamable HTTP) via `mcpServers` in its isolated `mcp.json`, naming tool calls `mcp__<server>__<tool>` (see [ADR 0049](adr/0049-pi-native-mcp-support.md), superseding [ADR 0010](adr/0010-pi-mcp-unsupported-by-design.md)).
_Avoid_: MCP config, tool server.

## User customizations

What a backend's CLI loads from the user's own setup rather than from the
[[eval spec]]: user skills, plugins, rules, settings, MCP servers, hosted
connectors, and skills and plugins the CLI syncs from the user's account
(Claude Code's `anthropic-skills:*`), as far as that backend supports them. A run loads them by default beside its
declared skills and [[MCP server (declared)|declared servers]].
What gets loaded depends on the machine, not the spec, and a user-only skill or server is
never an [[ablation]] subject. The opposite is an *isolated* run, which sees
only the declared skills and servers: what a portable score needs (see
[ADR 0028](adr/0028-runs-load-user-customizations-by-default.md)).
_Avoid_: inherited MCP, ambient MCP, account MCP, connectors (only part of it),
default MCP ("default" is the engine), extensions (misses rules and settings).

## Engine as runtime axis

The **backend + model + effort** used to run the skill-under-test (or to grade
it) is a *swept axis of an invocation*, not a property of the [[eval spec]]. The
effort is the reasoning level the CLI runs at, named after `@` in the target;
`opus@low` and `opus@max` are two engines. It comes from
`--model` / `--judge-model` (defaulting to `claude-code`, and the judge to the
backend of the model being evaluated), and the actual
engine that produced a result is recorded per run in `RunMeta` — both the skill
`backend`/`model`/`effort` **and** the `judge_backend`/`judge_model`/
`judge_effort` that graded it. The
skill `model` is the one the backend reported running (`codex`, `pi`, `opencode`, and `hermes` do),
not the one requested, and the `judge_model` is the one the judge reports when it
reports one (`claude-code`, `codex`, `pi`, and `opencode` do) — a concrete model rather than a bare
"default" — so de-pinning never costs reproducibility. Corollary: a spec cannot express "this is meant for
`codex`/`pi`"; a non-default backend must be named at every invocation until a
project-level default lands (the unified-harness-config direction).

## Backend (a.k.a. harness)

An adapter that runs the skill-under-test once and returns an `AttemptResult`
(transcript + final output + exit code). Each backend implements
`HarnessBackend.run(...)`. Current backends: `claude-code`, `codex`, `hermes`,
`pi`, `antigravity`, `opencode` — all CLI agents that can actually load and run a skill. Direct API access is *not* a
backend: to run against API-priced billing you configure one of these CLI
harnesses with an API key (see [ADR 0003](adr/0003-cli-agent-backends-only.md)).

## Flat backend (executor)

A backend where a single agent runs the skill directly, so the score
reflects *that agent's* reliability at the skill. All current backends are
flat.

## Stateful backend

A backend whose underlying agent carries **persistent state across invocations**
— cross-session memory, a personality/persona file, an auto-generated skill
store — so that, run as its user really runs it, its attempts are *not*
independent. `hermes` is the first: it injects a `SOUL.md` persona and
an always-on `MEMORY.md` into every turn and auto-generates skills. Because a
score is only meaningful when the k attempts are independent (see
[[single-shot harness]]), a stateful backend is only admitted after being
**normalized** to a neutral agent: each attempt runs in an isolated agent home
with memory/persona/rule injection switched off, so the only skills present are
the [[eval spec]]'s declared [[skill neighbourhood]] — the closure that makes
[[activation]] measurable. Normalization also extends to the tool
environment: hermes' `mcp_servers` is set to *exactly* the spec's declared
[[MCP server (declared)|servers]] — an empty set when the spec declares no
`mcp:` — so an isolated attempt never loads the user's personal MCP servers
from the seeded config (a run loads them by default:
[[user customizations]]). Normalized, it is a [[flat backend (executor)|flat backend]] like any
other. The contrast is with `claude-code`/`codex`/`pi`, which are stateless by
default and need no normalization.

## Orchestrator backend

A backend whose agent does not run the skill itself but **routes** it to an
underlying coding agent (the *sub-agent* / *worker*) and reports back.
`openclaw` (proposed) is the first of these: it delegates to Claude Code /
Codex / OpenCode. Consequences that distinguish it from a flat backend:

- Its score conflates the skill + orchestration + the sub-agent, so the
  number is **not apples-to-apples** with a flat backend's. The sub-agent
  must be *pinned* for the number to be reproducible.
- The skill is **installed** into the orchestrator's registry (the way a real
  ClawHub user runs it) — the same discipline every backend now follows, see
  [[install-and-discover]].
- Its `--json` output may expose only the final message, not the sub-agent's
  tool calls, limiting what `assert:`/`expect:` can inspect.

## Ablation

**Removing** a declared subject — a member of the [[skill neighbourhood]] or a
declared `mcp:` server — for one run, holding the [[eval spec]] and the
[[engine as runtime axis|engine]] fixed, so that the score difference measures
what that subject contributed. `caliper run --ablate <name>` (repeatable) saves
an ordinary run of the surviving environment; the delta is read afterwards with
[[run comparison (`compare`)|`caliper compare`]]. Ablating every declared subject leaves the
bare agent.

**Which subject is the subject is a property of the invocation, not the spec** —
the same discipline the [[engine as runtime axis|engine]] follows. `skills:` and
`mcp:` stay lists of peers with no privileged entry, so a reorder can never
re-point what is being measured. A name both kinds declare is refused rather than
guessed at, and a qualifier (`skill:` / `mcp:`) says which kind was meant.

An ablated run is a property of the **tasks and the surviving environment**,
never of the ablated skill's text: that skill is not installed, so neither its
body nor its `description` can move the number. It is therefore run **once** and
re-compared against every later iteration of the skill. A task the bare agent
already passes is a finding about the *task*, not about the skill.

See [ADR 0025](adr/0025-ablation-covers-mcp-servers.md) for what an ablated run records and how
a task's expectations follow it.

Varying a skill's *text* across runs is not ablation — it is two runs and a
[[run comparison (`compare`)|run comparison]]. Each run's skill snapshots record the exact content + git SHA
of *every* member of the neighbourhood it installed — plural, because a
neighbour's `description` is part of what produced the score, so a run is not
reproducible without it.
_Avoid_: baseline (the removed `--baseline` flag ran both arms inside a single
invocation, and so re-paid for the removed arm on every run).

## Saved run

A finished run, persisted and filed under the spec that produced it. A saved run
is the *only* thing `report`, `compare` and `list` ever read — none of them
re-runs anything — so a run is measured once and read back as often as you like.
An [[interrupted run]] is a saved run like any other.

A saved run belongs to a [[results root]], not to the folder its spec sits in.

Its **run id** names it uniquely among that spec's runs and orders it against
them (see [ADR 0021](adr/0021-a-run-is-addressed-by-its-timestamp.md)).

A **run reference** is how a caller names a saved run: either a direct path, or a
spec name, which always means that spec's *latest* run. See
[[run comparison (`compare`)]] for why an [[ablation]] pair has to name its control arm by path.

## Results root

The directory whose `.caliper/` holds a project's [[saved run]]s. Every command
resolves the same one, so a run that `caliper run` writes is a run that
`report`, `compare` and `list` can find.

A results root governs the directories beneath it: the *nearest* one at or above
where caliper is invoked wins, which is what lets a package inside a larger
repository keep an eval history of its own. Marking a directory as one is how a
caller chooses — there is no flag.

_Avoid_: project root (a results root need not be the whole project's, and the
name invites the assumption that caliper decides where a project begins).

See [ADR 0022](adr/0022-saved-runs-live-at-a-discovered-results-root.md) for how one is found
and why runs belong to a root rather than to a spec file.

## Run comparison (`compare`)

A side-by-side of two **already-saved** runs of the same eval — control vs.
candidate, or the same skill over time. `caliper compare <A> <B>` reports, per
matched task, each run's score, the signed delta, and both per-attempt strips,
plus a matched-only aggregate delta and a flag on any regressed task. It is the
reading half of an [[ablation]]: it never produces runs, only diffs saved ones.
There is no within-run diff — an ablated arm is an ordinary saved run, so
skill-vs-no-skill and candidate-vs-control travel one path rather than two.

The two sides must be **distinct saved runs**, and naming them is the caller's
job: a bare spec name always means that spec's *latest* run, so an
[[ablation]] pair — two runs of one spec, in one folder — names the control arm
by its results path. Naming one spec twice is refused rather than diffed,
because a run compared with itself agrees with itself on every guard and renders
a clean table of zeroes.

A run records what it [[ablation|ablated]] and the `mcp:` servers it ran with, so
a deliberate ablation pair is recognised from that record rather than inferred
from a smaller neighbourhood, and a marker is believed only when the full side
really had every removed subject. The era marker is explicit for the same reason:
a semantic fact is not sniffed from a schema shape. Comparing two runs that
ablated *different* subjects is caught on the same record.

## Task identity

What lines a task up **across two runs**. The stable identity is the task's
**`task_name`** (the authored `name`). `task_id` is *not* an identity: today it
is assigned positionally at load (`task-001`, `task-002`, …), so it changes when
tasks are reordered or inserted. Comparison therefore matches on `task_name`,
and a spec may not give two tasks the same name. A run saved before that rule
may still carry duplicates, which comparison matches by position. A task present
in only one run is **unmatched**.

## Success rate (the score)

The **primary metric**: the raw per-attempt success rate, `successes / usable`
(how often a *single* run works), computed over
[[usable / unusable attempt|usable]] attempts only. It is `TaskResult.score` and the aggregate
`avg_score` — a task derives every one of its own numbers from its attempts, so
no two of them can disagree — and it is what every table headline, the `Δ`, and
[[regression (in a comparison)|regression]] are computed on. Chosen over pass@k because Caliper tests
*reliability*: pass@k (below) is a code-generation metric that rewards retries and
flatters flaky skills (`1/3 → 70.4%`), which is the wrong question when a skill
runs once in production.

`k` is the depth a run **requested**, not the depth it achieved: `RunMeta.k`
records the invocation, while the realized attempt count is per task and can be
lower for two unrelated reasons — a `--fail-fast` truncation (deliberate) or an
[[interrupted run]] (external). Neither is a defect in the score: every
denominator here is [[usable / unusable attempt|usable]] attempts, so a shallower
sample scores correctly and simply carries less weight.

**pass@k** and **pass^k** are kept as *secondary* views — on every task in the
JSON (`pass_at_k` / `pass_hat_k`) and under `--verbose`. `pass@k = 1−(1−p)^k` is
P(≥1 of k pass) — retry-optimistic; `pass^k = p^k` is P(all k pass) — the strict
consistency view. Both are monotonic transforms of the score at a fixed k, so
they move with it (though they can disagree in sign across sides with different
*usable* counts — another reason the raw score is the canonical comparison basis).

## Regression (in a comparison)

For a matched task, B is a *regression* when its [[success rate (the score)|score]] is
**below** A's by any amount (any-below rule). The signed delta is always shown;
the regression flag fires strictly on `B < A`. This is deliberately coarser than
the [[non-inferiority bar]] (which tolerates a ≤5% margin) — a margin is a
possible later refinement, not the initial rule.

Regression is a **score-only** verdict.
[[run usage totals|Token and wall-clock]] and [[tool time]] deltas are shown alongside it — coloured green when B is *cheaper* (fewer
tokens / less time) and red when costlier — but they never feed `has_regression`:
a token drop is a win, not a failure, and a token rise at an equal score is a
trade-off to weigh, not a regression to flag. Only the score gets the bold
regression treatment.

## Non-inferiority bar

The decision rule for accepting a shortened variant: at k≥5 its
[[success rate (the score)|score]] must be within a small margin (≤5%) of the full skill's score **and**
still beat the score of the same tasks with that skill [[ablation|ablated]].
Equalling or exceeding full-skill is a bonus, not required. We are proving *no
worse*, not *better*.

## Single-shot harness

Every backend's `HarnessBackend.run(ctx)` takes one attempt's `RunContext` —
carrying one `prompt` — and returns one transcript; nothing ever answers the
agent's questions back. There is no
multi-turn / simulated-user turn-taking. Consequence: interview skills (their
value is the back-and-forth) can only be tested on their **first-turn
discipline**, not a full simulated conversation.

## Planted history

Earlier turns of a conversation a task declares (`history:`), which the agent
resumes from as if they had happened; the task's `prompt` is the next user
turn. Backend-neutral: user text, assistant text, and shell calls with their
output. The turns are
the **task's, not the agent's**: never in the attempt's transcript, never
graded, shown to the judge only as prior context. It still leaves the
[[single-shot harness]] single-shot: one prompt, nobody answering back.
_Avoid_: seeded conversation, transcript prefix, fake turns.

## Activation

The agent, offered a skill that is **installed but not preloaded**, chose to
bring it into its own context. It is an *observation of the agent's judgement*,
and it is the thing `activates:` asserts on.

Three neighbouring words that are not this one, and are worth keeping apart:

- **Loading** is the *mechanism* — how a skill becomes reachable at all. It is
  caliper's job, and under [[install-and-discover]] it is the same every run.
- **Triggering** is the `description`'s job — the property of the *text* that
  makes an agent reach for it. Activation is the evidence that triggering
  worked, on one prompt, once.
- **Execution** is what happens after: whether the skill's *body* got the task
  done. Activation and execution are measured on the same attempt but scored on
  [[activation score|separate scoreboards]], because their failures have
  opposite fixes — a bad `description` is edited in the frontmatter, a bad body
  in the prose.

Every attempt yields an activation observation as a by-product, whether or not
the task asserts on it.
_Avoid_: firing, invocation, triggering (when you mean the observation).

## Activation score

The second scoreboard, scored per attempt as an **exact set match**: the
observed [[activation]] set equals the set the task's `activates:` declared,
or the attempt fails. It never merges with the
[[success rate (the score)|execution score]] — two aggregates, two regression flags — because blending them would
make the headline a mix of "does the body work" and "does the description
fire", and those have opposite fixes.

Its denominator is **not** the execution one. An attempt is activation-usable
unless it was an `infra_error` or a `timeout` — the two cases where the
transcript may be truncated and an empty observed set would be a fabricated
negative. A `judge_error` *is* activation-usable: the agent ran, the transcript
is whole, and only the grader broke. The two scoreboards therefore report
different counts, and nothing should assume they match.

Exact match means a skill that legitimately delegates has its whole chain
enumerated (`activates: [a, b, c]`), which makes "did it actually delegate?"
assertable. This is affordable only because the [[skill neighbourhood]] is
closed: an undeclared skill is not installed and never counts, so the
enumeration is bounded by a list the author wrote. The CLI's own
[[built-in skill|built-in skills]] can still fire, and are shown
beside the score rather than in it.

Alongside it, per-skill **recall** and **precision**, counted over attempts:
recall is how often a skill fired when it was expected, precision how often it
was expected when it fired. They are indexed by skill name rather than by role,
because the thing an author edits in response is one skill's `description`.

Both are *reported* in plain language rather than by their statistical names,
as "fires when wanted" and "fires when not wanted", because the reader is a
skill author diagnosing their own `description` and not an ML practitioner. The
pair deliberately shares one verb over two populations, so neither column needs
a word borrowed from the other to parse; the second is then good-when-*low*,
which the colouring carries. The terms stay `recall`/`precision` in the schema
and in this glossary, where exact language is the point.

The reported second direction is the **unwanted rate**, not `1 − precision`.
Precision divides by the times a skill fired; this divides by the times it
*should not have*. A skill that fires once wrongly across fifty silent
opportunities has 50% precision and a 2% unwanted rate, and the second is the
honest description of that skill. It is `None` when every attempt wanted the
skill, since it then had no opportunity to over-fire — which is not the same as
never taking one.

The two scoreboards are **not peers in the report**. The [[success rate (the score)|score]]
is the headline, because it is already the joint measure of "would this work for
a user"; activation is the *diagnostic* that says which half moved when the
score drops. Rendering them as two equal bars invites averaging them, which is
meaningless — they are rates over different populations. Activation is also
reported on its own axis: the score is per **task**, the activation stats are
per **skill**, and forcing both into one table is what makes either unreadable.

Not asserting `activates:` leaves `activation_passed` at `None` and renders
*skipped*, never `0%` — as does an [[ablation|ablated]] run, which **drops** every
task's expectation rather than filtering the ablated name out of it. Filtering
would have caliper assert a claim the author never wrote, and it inverts the
delegating case: remove a parent skill and its neighbours correctly stop firing,
so scoring that as a miss would report the finding as a failure. What each attempt
actually reached for is still observed and shown; only the verdict is withheld.

## Activation admissibility

Whether an [[activation]] observation may be **counted**, as distinct from
whether it was **made**. The two come apart only on a truncated transcript.

An `infra_error` or `timeout` attempt is *inadmissible*: the transcript may have
been cut, so nothing it shows can enter the [[activation score]]'s denominator.
But truncation is asymmetric — it can hide evidence, never invent it — so a
*positive* observation is still recorded, while an empty one is written as "not
observed" rather than as a fabricated "the description never fired". An
inadmissible attempt therefore carries an observation and **no verdict**: the
observation is evidence for a person reading saved results, and nothing derives
a score from it.

So there are three states, not two: *observed and admissible*, *observed but
inadmissible*, and *not observed at all* — the last being an [[ablation|ablated]]
neighbourhood, where no choice existed to observe.
_Avoid_: unusable activation (an attempt that is
[[usable / unusable attempt|unusable]] for the [[success rate (the score)|score]] may still be
activation-admissible — a `judge_error` is).

## Built-in skill

A skill the agent CLI ships inside its own binary (Claude Code's `claude-api`,
say), so it is discoverable in every run, isolated or not. It is neither
declared nor a user customization: it is part of the engine, like a built-in
tool; Claude Code itself calls it a bundled skill. Its [[activation]] is
**shown, never scored**. It never fails an `activates:`, but the report lists
it, because otherwise "my `description` didn't trigger" and "a built-in skill
won the prompt" would look the same.
_Avoid_: bundled skill, auto-bundled skill (both in anything a user reads), system skill.

## Skill neighbourhood

The set of skills declared by an [[eval spec]] and installed for a run. Its
members are **peers**: no entry is privileged as "the skill under test", so
every claim about what fired names skills explicitly and never leans on
position or an implied default. The neighbourhood is deliberately closed — the
run's isolated home contains these skills and nothing else — which is what makes
[[activation]] a *measurement* rather than an observation: the set of things the
agent could possibly have reached for is exactly the set the spec wrote down.
Members are not decoration; they compete with one another for [[activation]], so
a run's numbers are only meaningful relative to the whole set that produced
them. A single run may install a strict *subset* of
it (see [[ablation]]); which member is left out is named at the invocation and
never in the spec, so the declared set stays the same peers whatever is being
measured. That is why a report names **every** declared
member, including one that never fired and was never expected: without its row a
reader could not tell what was installed, and its dormancy is itself an answer,
saying the probes never exercised the neighbour they were written to guard
against.
_Avoid_: skill list, skill dependencies, sibling skills.

## Skill source

How caliper obtains one member of the [[skill neighbourhood]] — one entry of
`skills:`. Two kinds, and the kind is a property of the *entry*, never of the
skill's role: peers stay peers ([[ablation]]).

- A **path source** is a bare string: a `SKILL.md` on the local filesystem,
  resolved against the spec's directory. It is whatever that file says at run
  time, and the spec makes no claim about what that is.
- A **git source** is a mapping — `repo:` (anything git can clone; a bare
  `owner/name` expands to a GitHub URL), an optional `ref:` (default branch when
  omitted), an optional `path:` (repo-root `SKILL.md` when omitted) — which
  caliper clones into a content-addressed cache and resolves to a concrete
  commit at fetch. One entry is one skill.

The two shapes mirror the local-vs-remote discrimination
[[MCP server (declared)|`mcp:`]] already uses. The asymmetry that matters downstream is that
a git source *makes a reproducibility claim* the spec can keep and a path source
does not — which is what grades [[skill drift]], and the only respect in which
the two differ (see [ADR 0017](adr/0017-unpinned-git-sources-are-allowed-because-drift-is-reported.md)).
_Avoid_: remote skill, skill dependency, pinned skill.

## Skill drift

A member of the [[skill neighbourhood]] whose **content differs between two
saved runs** of the same spec — caught by comparing the per-file hashes
`SkillSnapshot` already records, and reported by [[run comparison (`compare`)|`compare`]]
alongside its other warnings.

It is reported for **every** member, at two volumes. A drifted
[[skill source|git source]] *warns*: the spec said where those bytes come from and the
promise did not hold, so the delta is confounded. A drifted **path source** is
reported without alarm: nothing was promised about a working file, and warning
would flag the author's own edit — the thing a run usually exists to measure —
as a mistake.

Distinct from `compare`'s neighbourhood mismatch, which is a change in
**membership** (which skills were installed); drift is a change in **text** at
constant membership. Both confound a comparison; neither is a
[[regression (in a comparison)|regression]], which stays a score-only verdict.
_Avoid_: skill change, version skew, stale skill.

## Install-and-discover

Caliper's **only** loading discipline: every member of the
[[skill neighbourhood]] is copied to the backend's native skills root
(`<skills_root>/<name>/SKILL.md`, the name taken from frontmatter), and nothing
is ever placed into the agent's context for it. The agent meets each skill the
way a real user's agent does — as a name and a `description` it may or may not
reach for. See [ADR 0013](adr/0013-install-and-discover-is-the-only-loading-discipline.md).

The contrasting term is **preload**: put the skill's text in front of the agent
before it has decided it wants it — pi's `--skill`, hermes' `--skills` (whose
own help text says "preload"), or codex's invented `[Skill context]` prompt
prepend. Caliper does none of these. Preloading and [[activation]] are mutually
exclusive by construction: a skill already in context cannot be *chosen*.

Two consequences worth stating in the same breath. **Identity is established,
not discovered** — because caliper is the installer, the backend reports back
exactly the frontmatter `name:` the spec wrote, which is what lets an
observation be matched to a spec entry at all. And **cheat surfaces are never
installed**: the `.eval.yaml` spec, `.caliper/` results, `.git/`, and anything
the spec marks `forbidden_files` are excluded for *every* member — a
neighbour's answer key is still an answer key.
_Avoid_: inject, force-load, load natively (the old inject-vs-native axis is
retired; the axis is now install vs preload).

## Progressive disclosure

Writing a short `SKILL.md` that points at `REFERENCE.md`, `references/` and
helper scripts the agent reads on demand, rather than one long file. It is
**measurable** because the relative pointers resolve: the skill is installed as
a whole directory, so the agent can reach the referenced files during a run
exactly as it would from a real install. (Every backend is a CLI agent that can
reach them; the tool-less `claude-api`/`openai-api` backends, which could only
paste `SKILL.md` text and so could not measure disclosure, were removed — see
[ADR 0003](adr/0003-cli-agent-backends-only.md).)

A **lone** slash-command `.md` file (not named `SKILL.md`) has no directory, no
frontmatter `name:` and no `description:` — nothing to install and nothing for
an agent to discover — so it is rejected at `validate` rather than measured as a
guaranteed zero.

## Outcome

The typed result of a single **attempt**, replacing the bare `passed: bool`. One
of six values, classified once at the seam where an attempt is assembled:

- `pass` — the attempt satisfied the task's judge(s).
- `task_fail` — the skill genuinely failed the task.
- `judge_error` — the judge could not produce a verdict at all (unparseable or
  malformed autorater response, an assertion that ran past its time limit, or the judge
  call threw — including a judge rate limit that outlasted its retries). An
  unavailable judge *model*, a failed judge login, or a spending cap is not a
  `judge_error`: each would fail every attempt alike, so it stops the run.
- `infra_error` — the attempt could not be run fairly: a `setup:` that failed or
  ran past its time limit, or the skill-under-test's harness failed it with a
  nonzero exit (non-timeout), a detected transient throttle/overload signal
  (spending cap, rate limit) even on a zero exit, or a zero exit where no model
  call was observed (nothing parsed from its stream and no tokens reported).
- `timeout` — the attempt exceeded its time budget with no usable result.
- `cheat` — a forbidden-file read was detected.
- `not_checked` — the attempt ran cleanly and the task authored **no execution
  check** (a [[trigger probe]]). Not an error and not a failure: nothing was
  asked, so nothing was answered.

`passed` is retained as a derived convenience, equal to `outcome == pass`.

Outcomes answer *two* questions, not one. **Usable** asks "does this count
toward the [[success rate (the score)|score]]?"; **execution noise** asks "should this be
*reported* as a problem?". They coincide for every value except `not_checked`,
which is excluded from the denominator without being an error — so a correct
trigger-probe spec never reads as broken.

## Exit code

What a `caliper` command tells the shell, and the one part of the CLI a CI job
reads instead of looking at. `0` ran, `1` the request was wrong (a missing spec,
an invalid one, a reference naming no run), `2` caliper could not run the eval
(a misconfigured backend, an exhausted account, a run whose every attempt was
execution noise), `130` a Ctrl-C whose partial
run was saved. `3` is **reserved**: a clean run that did not clear a
*pre-registered* bar.

The distinction `2` and `3` draw is the one CI needs — *the eval could not run*
is a broken pipeline, *the skill did not clear the bar* is the answer you asked
for — so it is a contract, not an implementation detail, and a failure's code is
decided in one place rather than at each command. A [[regression (in a comparison)|regression]] in `compare`
is deliberately **not** an exit code: the any-below rule fires on noise about as
often as on a real change at small k.

## Sandbox

What the agent-under-test may **not** touch during a run — the sibling of the
declared [[MCP server (declared)|mcp:]] block, which grants capabilities where
`sandbox:` takes them away. Its `forbidden_files` are regexes the spec author
writes; caliper adds two of its own on every run, without being asked: the
`.eval.yaml` spec itself (which holds every `expect:`) and any saved results
directory. Both are answer keys.

The two additions are not the same *kind* of thing. The spec is a path this run
resolved. Saved results are a directory **shape**, matched wherever they are
filed: a [[results root]] is discovered, so a run may be filed under one this
run never resolved — an older root, a sibling package's — and a resolved path
would forbid one and leave the rest readable.

The sandbox is read at two moments, against two different lists. At **install**
time it filters a skill's files, using the *declared* patterns alone — the
additions are absolute host paths or shapes no skill file has, and could only
match a skill's relative install path by accident. At **grading** time it scans the finished transcript
for forbidden paths, using declared and added patterns together; a hit is the
evidence behind a `cheat` [[outcome]], so the offending paths are reported and
not merely counted.

A sandbox is not a claim that the agent was *contained* — nothing stops the
read; the run observes it and grades accordingly. No part of an attempt is a
security boundary against the skill under test; see
[ADR 0027](adr/0027-an-attempt-is-not-a-security-boundary.md).

## Run environment

What every attempt of one run is given, settled once before the first attempt:
the installed [[skill neighbourhood]] after [[ablation]], the declared MCP
servers after ablation, and whether [[user customizations]] load. It follows
from the spec, the invocation and what the backend can do, and it is the same
for every attempt of the run. What varies per attempt (the prompt, the
[[attempt workdir]]) is not part of it.
_Avoid_: sandbox (that is what the agent may not touch), setup.

## Attempt workdir

The one directory every step of an attempt runs in: `setup:`, the agent,
`assert:`, the judge and `cleanup:`. Fresh and empty for each attempt and
separate from the agent's isolated home, so a relative path means the same file
to every step. It is not the spec's own directory.
_Avoid_: sandbox (that is what the agent may not touch), spec dir.

## Isolated home

The fresh home directory one attempt's agent runs under. It starts with only
what caliper puts there (the attempt's [[config home]], the installed
[[skill neighbourhood]], any [[user customizations]] that load), and is never
shared between attempts or with the operator. It is separate from the
[[attempt workdir]]: the home is where the agent's CLI keeps its own state, the workdir is
where the task happens.
_Avoid_: sandbox (that is what the agent may not touch), temp home.

## Config home

The directory a backend's CLI keeps its login and configuration in. There are
two per attempt. The **operator's** config home is the one their own CLI reads:
wherever they pointed the CLI's own variable, else its default. Caliper copies
from it and never writes to it. The **attempt's** config home is the copy, at
the same place inside the [[isolated home]], and is what the agent actually
reads. The judge, which runs in the operator's environment, reads the
operator's.
_Avoid_: config dir, agent dir, profile (hermes' word for something narrower).

## Step

The spec author's code that runs in the [[attempt workdir]]: `setup:`,
`assert:`, the autorater's script check, and `cleanup:`. Distinct from the agent
under test and from the autorater's model call. Every step runs under the same
rules: a time limit per phase, stopped by a Ctrl-C, and the tail of its output
kept as evidence.
_Avoid_: hook (only `setup:` and `cleanup:` are hooks), script.

## Trigger probe

A task that authors `activates:` and no `expect:`/`assert:` — its whole claim is
about **which skills the agent reached for**, not about the work. Two shapes:
a *neighbour probe* (`activates: [x]`, asserting the subject must not hijack a
prompt belonging to `x` — grading whether `x` did the job well is `x`'s own
eval) and a *silence probe* (`activates: []` on unrelated work, where there is
nothing meaningful to expect). It skips the judge entirely, so it is much cheaper
than an execution task, and renders as a *probe* (no rate) rather than a zero.
_Avoid_: activation-only task, triggering test.

## Attempt usage

The **token accounting** of a single attempt, carried on `TokenUsage` (a
submodel on both `AttemptResult` and `AttemptRecord`, mirrored so the
harness→runner mapping is a literal pass-through). All fields are optional — a
backend that cannot report them leaves them `None`, exactly like
[[engine as runtime axis]]'s `resolved_model`. Fields: `input_tokens`
(non-cached prompt), `output_tokens`, `cache_read_tokens`,
`cache_creation_tokens`; `total_tokens` is computed as the sum of all four
(the honest volume of work done).

**The four fields are disjoint** — `input_tokens` is *non-cached* prompt tokens
only, cache lives solely in `cache_read_tokens`/`cache_creation_tokens` — so their
sum never double-counts. This is a normalized contract, not each CLI's raw
numbers, because backends disagree: claude, pi, hermes, antigravity and opencode report `input` already
*excluding* cache (pass through), but codex uses OpenAI semantics where
`input_tokens` *includes* `cached_input_tokens`, so caliper **subtracts**
(`input = raw.input_tokens − raw.cached_input_tokens`, `cache_read =
raw.cached_input_tokens`). codex has no cache-creation notion (→ `None`) and folds
`reasoning_output_tokens` into `output_tokens` (OpenAI counts it there).

**Dollar cost is deliberately out of scope.** Caliper tracks token *volume* and
[[wall-clock time]], not money: cost is inconsistent across backends (some report
actual, some only an estimate, some nothing) and would drag in a price table to
maintain. Tokens are the volume signal a reader actually acts on ("same quality,
40% fewer tokens"); a dollar figure can be derived downstream from tokens if ever
needed, without Caliper owning pricing. So `TokenUsage` has no `cost_usd` field.

Scope boundary: usage measures **only the skill-under-test's harness run**, never
the judge's autorater call — the tokens shown are skill-run tokens, not total
including grading. Judge usage is a deliberate later-follow-up, tracked
symmetrically if ever added.

## Wall-clock time

The already-captured `AttemptRecord.duration_seconds` — wall-clock seconds around
the harness's `_execute`. It is **not** part of [[attempt usage]]: it is universal
(every backend times its run) whereas tokens are optional, so it stays a
top-level field. It sits alongside tokens as the latency half of the cost/latency
axis: a skill edit that holds the score while cutting tokens *or* wall-time is a win.

## Tool time

`AttemptRecord.tool_seconds` — the wall-clock union of top-level tool execution
intervals during one attempt. It is a **slice** of [[wall-clock time]], never
added on top of it: parallel tool calls count once over their overlap so tool
time does not exceed wall time, and nested or subagent tool calls are not
counted on top of their parent. `None` means unmeasured (a saved run from before
tool time existed, a backend version without timing, or an attempt that failed
before parsing a stream); `0.0` means measured on a supporting run where zero
tools ran — a different claim, so the run roll-up averages it over timed usable
attempts and computes its share against those timed attempts' wall time. On
streaming backends (`claude-code`, `codex`, `pi`, `antigravity`), an in-flight
tool on `timeout` closes at the timeout (recording both `tool_seconds` and a
hung `tool_use` turn); `opencode` (stdout emits only on terminal tool states)
and `hermes` (post-run session export without a live timeout anchor) time
completed tools only. Across [[retry|retried]]
invocations of one attempt, tool time sums across spawns just as
[[wall-clock time]] does. Individual `tool_use` turns may also carry
`duration_seconds` for per-tool attribution when the backend exposes per-call
durations. See
[ADR 0050](adr/0050-tool-time-is-the-wall-clock-union-of-tool-calls.md).

## Judge time

`AttemptRecord.judge_seconds` — wall-clock seconds the LLM autorater spent
grading one attempt. An `assert:` script run beside it is not judge time. A
**sibling** of [[wall-clock time]], never part of it: that term is pinned to the
harness spawn, and widening it would redefine the latency figure of every run
already saved. `None` when no judge ran — an assert-only task, or an
attempt that exited before reaching one — which is a different claim from `0.0`,
and the reason the run roll-up averages it over *graded* attempts rather than all
of them.

## Run usage totals

The per-run roll-up of [[attempt usage]], [[wall-clock time]], [[tool time]] and
[[judge time]], **derived** at
render time by summing over the run's `AttemptRecord`s — never stored on the
schema (mirrors how [[run comparison (`compare`)|run comparison]] keeps usable/unusable counts derivable
rather than persisted). Every attempt counts toward the run total, because the
tokens and time were really spent; but the slice belonging to
[[usable / unusable attempt|unusable attempts]] is reported on its own line (the unusable note) so a
timed-out attempt's wasted tokens/time are visible without distorting per-attempt
economics. The per-attempt average is taken over usable attempts only (for
[[tool time]], over timed usable attempts), matching the score denominator.

## Retry

One **attempt** is one measured shot at the task; one **invocation** is one spawn
of the agent. Usually the same thing — they part company when the provider
refuses the invocation (a 429, an overload, a 503), which produces no measurement
at all. Such an invocation is retried, and the invocations fold into a single
attempt carrying a `retries` count.

The question that sorts the failures is **would another invocation behave
differently?** A throttle: yes, retry it. A **spending cap**: no, and it will
still say no on every remaining attempt, so the run stops (an
[[interrupted run]], with the cap as its cause). A bare crash: no, it reproduces, so it is
recorded as-is rather than retried into looking flaky.

A signal only counts when it is a [[CLI refusal]] rather than the agent's
content: an attempt that answered a task **about** rate limiting is not a
throttled attempt. `retries` is recorded rather than hidden because it is the one
signal that says a run was fighting the API — which a reader needs before
trusting its timings, since [[wall-clock time]] counts the spawns and not the
waiting between them. See
docs/adr/0019-an-attempt-may-be-invoked-more-than-once.md.

## CLI refusal

The agent's CLI declining to run an invocation, in its own words: the provider
is busy (a throttle), the account is out of budget (a spending cap), or the CLI
is misconfigured (a lapsed login, a model it cannot run). Read only from what
the CLI wrote, never from the agent's answer, so an agent that writes "not
logged in" or "rate limit" about its task has not refused anything. A throttle
is [[retry|retried]]; a spending cap or a misconfiguration stops the run. See
docs/adr/0030-a-cli-refusal-is-read-from-what-the-cli-wrote.md.
_Avoid_: infra signal, provider signal (for the misconfiguration case).

## Plan login

Caliper's own Sign in with ChatGPT login (`caliper login chatgpt`), which runs
the `codex` backend's attempts and judge on the user's ChatGPT plan. Caliper
holds and refreshes it, and an attempt gets only a short-lived access token,
never the login itself. Without one, codex attempts use a copy of the Codex
CLI's own login. See docs/adr/0039-caliper-owns-the-chatgpt-plan-login.md.
_Avoid_: ChatGPT auth, codex login (that is the Codex CLI's own).

## Usable / unusable attempt

An attempt that got a **fair shot** at the task is *usable*: `pass`, `task_fail`,
and `cheat` all count. `judge_error`, `infra_error`, and `timeout` are *unusable*
— the skill was never fairly measured — and are **excluded from the score
denominator**, reported instead as a separate "unusable attempts" count. A
throttled or judge-flaked run therefore can no longer masquerade as a
regression.

Read at the level of the attempt, not the invocation: a throttled invocation that
was [[retry|retried]] and then ran is part of a perfectly usable attempt. What
earns *unusable* is an attempt that had no fair shot after its retries were
spent.

## Interrupted run

A run that **stopped before every attempt ran** — a Ctrl-C, or a fatal
misconfiguration diagnosed mid-run — saved as an ordinary run with
`RunMeta.interrupted: true`. The attempts that finished are kept and scored
normally: every denominator is [[usable / unusable attempt|usable attempts]]
rather than k, so a short sample needs no special case. Attempts the stop itself
killed are **dropped**, not recorded as `infra_error`; they are the interrupt
showing up in the sample, not a fact about the skill.

Distinct from a task truncated by `--fail-fast`, which also has fewer than k
attempts but stopped *on purpose* and does not set the marker. The two are the
only ways realized depth falls short of the requested [[success rate (the score)|k]].

The marker is what `compare` warns on and what `list` marks — always on the fact
that a run stopped early, never on a depth threshold, which would be a worse
rewrite of the confidence intervals that belong on the score itself. See
docs/adr/0018-the-attempt-is-the-unit-of-parallelism.md.
