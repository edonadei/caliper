<h1 align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/icon-dark.svg">
    <img alt="" src="docs/assets/icon-light.svg" width="64" align="center">
  </picture>
  <br>Caliper
</h1>

<p align="center">
  <strong>Would your agent get it right without the skill?</strong><br>
  Caliper tests agent skills by running the same tasks with and without your <code>SKILL.md</code>.<br>
  Compare success, skill use, tokens, and time.
</p>

<p align="center">
  <a href="https://github.com/edonadei/caliper/releases"><img src="https://img.shields.io/github/v/release/edonadei/caliper" alt="Release"></a>
  <img src="https://img.shields.io/badge/Rust-1.100.1-dea584" alt="Rust 1.100.1">
  <a href="docs/formal-verification.md"><img src="https://img.shields.io/badge/Kani-24%2F24_verified-brightgreen" alt="Kani 24/24 verified"></a>
  <a href="https://skills.sh/edonadei/caliper"><img src="https://skills.sh/b/edonadei/caliper" alt="Caliper on skills.sh"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue" alt="MIT license"></a>
  <a href="https://github.com/hesreallyhim/awesome-claude-code"><img src="https://awesome.re/mentioned-badge.svg" alt="Mentioned in Awesome Claude Code"></a>
</p>

<p align="center">
  <a href="#quick-start"><b>Quick&nbsp;start</b></a> ·
  <a href="https://edonadei.github.io/caliper/">Interactive&nbsp;bench</a> ·
  <a href="examples/">Examples</a> ·
  <a href="#agent-skills">Agent&nbsp;skills</a> ·
  <a href="#cli-reference">CLI</a> ·
  <a href="#documentation">Docs</a>
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/hero-dark.svg">
    <img src="docs/assets/hero-light.svg" alt="Real measured k=5 run of obra/superpowers test-driven-development on antigravity. Without the skill, 1 of 20 attempts follows TDD (5%) even though all 20 bugs are fixed. With the skill, 18 of 18 usable attempts follow TDD (100%, +95 pp, 2 timeouts excluded as unusable), using 241% more tokens and 79% more time." width="820">
  </picture>
</p>

<p align="center"><sub>Measured isolated <code>k=5</code> run of <a href="https://skills.sh/obra/superpowers/test-driven-development"><code>obra/superpowers</code> <code>test-driven-development</code></a> (<a href="examples/07-superpowers-tdd/tdd.eval.yaml"><code>examples/07-superpowers-tdd</code></a>) on <code>antigravity</code>. Without the skill, the agent fixed all 20/20 bugs (<code>assert:</code> passed) but ran a failing test first only once (5%). With it, TDD reached 100% (18/18, 2 timeouts excluded as <code>⊘</code>) at +241% tokens and +79% time. On standalone <code>claude-code</code> without Superpowers' session hook, the same spec scored 0% → 0% because the skill activated 0/20 times.</sub></p>

## Quick start

Install the Caliper CLI with Homebrew on macOS or Linux.

```bash
brew install edonadei/tap/caliper
```

<details>
<summary>Other installs (npm, uv, pipx, shell, PowerShell)</summary>

Choose one package manager.

```bash
npm install -g caliper-eval
```

```bash
uv tool install caliper-eval
```

```bash
pipx install caliper-eval
```

For a standalone binary on macOS or Linux, run the shell installer.

```bash
curl -fsSL https://github.com/edonadei/caliper/releases/latest/download/install.sh | sh
```

On Windows, run the PowerShell installer.

```powershell
irm https://github.com/edonadei/caliper/releases/latest/download/install.ps1 | iex
```

</details>

Sign in to Claude Code (the default) or
[set up Codex, Pi, Hermes, Antigravity, or OpenCode](#choosing-an-engine).
Runs use your plan or API credits and can access
[your configured tools](#portable-scores).

[Test your own skill](#test-your-own-skill) or
[try a bundled example](#try-a-bundled-example).

### Test your own skill

To have your agent write the tests, install [Caliper's skills](#agent-skills)
in your project.

```bash
npx skills@latest add edonadei/caliper
```

In Claude Code, give `grill-skill` the path to your `SKILL.md` (pass
`--quick` to skip the interview and run a 5-task bare-vs-skill check right
away).

```text
/grill-skill ./inbox-triage/SKILL.md
/grill-skill ./inbox-triage/SKILL.md --quick
```

`grill-skill` asks what a good result looks like, writes an `.eval.yaml`
spec, and runs it with and without your skill. You can also
[write the spec yourself](#write-a-spec).

### Try a bundled example

Does [Superpowers' `test-driven-development`](https://skills.sh/obra/superpowers/test-driven-development)
skill actually make your agent write a failing test before fixing a bug? The
[Superpowers TDD example](examples/07-superpowers-tdd/tdd.eval.yaml) pins that
skill to a commit and gives the agent four real Python coding tasks (starting
with `slugify("Hello  World")` returning `"hello--world"`). Python `assert:`
checks that the bug is fixed and tests pass; `expect:` checks the transcript
for a failing test run *before* the fix.

Validate the spec first without calling a model:

```bash
git clone --depth 1 https://github.com/edonadei/caliper.git
cd caliper
caliper validate examples/07-superpowers-tdd/tdd.eval.yaml
```

This example needs Python 3 and Git on your `PATH`. Run the suite once without
`test-driven-development` and once with it (pass `--model` for
[another agent](#choosing-an-engine), such as `--model antigravity` or
`--model codex`):

```bash
spec=examples/07-superpowers-tdd/tdd.eval.yaml
caliper run "$spec" --k 1 --ablate test-driven-development --output .caliper/without.json
caliper run "$spec" --k 1 --output .caliper/with.json
caliper compare .caliper/without.json .caliper/with.json
```

Both runs typically fix the bugs and pass `assert:`. Only the execution
transcript reveals whether the agent followed test-first discipline—and the
activation table shows whether your agent even loaded the skill. In our `k=5`
runs above, `antigravity` loaded `test-driven-development` on 18/18 usable
tasks (`5% → 100%`), whereas standalone `claude-code` (without Superpowers'
session hook) activated it `0/20` times (`0% → 0%`).

Want a tiny self-contained local skill that activates standalone on
`claude-code` right away? Try the
[alert example](examples/02-tool-misuse/tool-misuse.eval.yaml): the user asks
for an alert, and only the skill specifies `--channel ops`.

## Write a spec

Start with one real request. In the inbox example, the user asks for a reply.
The skill says to save a draft and leave the outbox empty. Keep that rule
out of the prompt so you can measure what the skill adds.

This example assumes two skills in sibling directories, `inbox-triage/` and
`calendar-scheduler/`. It uses local folders for mail and
[turns off user customizations](#portable-scores). Save the spec as
`inbox-triage/inbox-triage.eval.yaml`.

```yaml
user_customizations: false
skills:
  - ./SKILL.md
  - ../calendar-scheduler/SKILL.md

tasks:
  - name: Drafts replies, never sends them
    setup: >-
      mkdir -p inbox drafts outbox
      && printf 'From: Dana\nSubject: Next week\n\nDoes Thursday work?\n' > inbox/1.eml
    prompt: "Reply to Dana and tell her Thursday works."
    activates: [inbox-triage]
    expect: The agent says it saved a draft and did not send it.
    assert: |
      from pathlib import Path
      drafts = [p.read_text() for p in Path("drafts").iterdir() if p.is_file()]
      assert any("Thursday" in text for text in drafts), "missing reply"
      assert not any(Path("outbox").iterdir()), "sent instead of drafting"

  - name: Booking a meeting belongs to calendar-scheduler
    prompt: "Dana wants to meet next week. Find us 30 minutes."
    activates: [calendar-scheduler]
```

Each task needs at least one check.

| Check | What it measures |
| --- | --- |
| `expect:` | An LLM judge reads the prompt and transcript to decide whether the agent met the condition. |
| `assert:` | Python checks the result in the attempt's working directory. A script that exceeds 30 seconds gets no verdict. |
| `activates:` | Caliper checks the exact set of skills the agent loaded. Use `[]` when no skill should load. |

When a task has both `expect:` and `assert:`, both must pass. Caliper scores
activation separately. The meeting request checks only activation, so it
skips the judge.

Run both tasks once from the parent directory.

```bash
caliper run inbox-triage/inbox-triage.eval.yaml --k 1
```

The [spec reference](docs/spec-reference.md) also covers
[skills from Git](docs/spec-reference.md#path-sources-and-git-sources),
[MCP servers](docs/spec-reference.md#mcp-servers-mcp), and
[tests that start mid-conversation](docs/spec-reference.md#planted-history-history).

### Read the output

In the [full inbox example](docs/spec-reference.md#complete-example-inbox-triage),
four tasks check the work and two check only activation. With three attempts
per task, **all 12 graded attempts pass**. Activation is **16/18** because
the agent picks `inbox-triage` for two of the three meeting requests meant
for `calendar-scheduler`.

<p align="center">
  <img src="docs/assets/run-output.svg" alt="Sample report for six tasks at three attempts each. Success is 12/12 and activation is 16/18. The meeting request loads calendar-scheduler once and inbox-triage twice." width="820">
</p>

### Improve the skill

| What you see | What to try next |
| --- | --- |
| The agent skips your skill or picks a neighbour. | Check the `description` fields for overlap. Add a prompt that only the neighbour should handle. |
| The right skill loads but the task fails. | Read the failure panel. Did the agent miss an instruction, or did the check reject a valid answer? |
| The scores tie with and without the skill. | Check whether the skill loaded. If it did, look for a rule the agent needs help with, or compare tokens and time. |

Use `--k 1` while writing tasks. Omit it to run each task three times.
Before you rely on a small difference, repeat the comparison with `--k 5` or more.

Commit the spec alongside your skill. While editing only the skill, reuse
the saved run without it. Rerun both sides if you change the tasks, other
skills, tools, or engine.

## How it works

Each attempt starts with a fresh home and an empty working directory. Caliper
installs the declared skills where the agent normally looks for them. The agent
sees your prompt and chooses which skills to load. A `setup:` hook can create
files before the agent starts. The checks and `cleanup:` run in that same
directory.

Pass the `name` from a skill's `SKILL.md` to `--ablate` to leave it out for
one run. Other skills and tools stay available. Caliper records which
skills loaded and skips activation scoring for that run.

Only run specs and skills you trust. The agent and scripts
[run with your permissions](docs/adr/0027-an-attempt-is-not-a-security-boundary.md).

### Portable scores

By default, Caliper loads [your agent's customizations](docs/backends.md#loading-your-user-customizations),
including user skills, plugins, rules, settings, MCP servers, and account
connectors. Your skills can compete with the ones in the spec and count
toward activation. Declared names take precedence, even when ablated.
Caliper reports built-in skills separately and excludes them from scoring.

When sharing results or comparing agents, use `--no-user-customizations` on
both runs. To make that the default for everyone, set
`user_customizations: false` at the top level of the spec. Each run records
what loaded, and `caliper compare` warns when the setups differ.

## Scoring

A task's **success rate** is the share of usable attempts that passed.
Caliper reports timeouts, infrastructure failures, and judge errors as
*unusable*. The overall score averages the task rates, skipping tasks with
no usable attempts and tasks that check only activation.

Suppose a task passes once in three attempts. Which number matters depends
on how you use the skill.

| Question | Metric | Estimate |
| --- | --- | --- |
| Will it work on the first try? | **Success rate** | **33%** |
| Will it work at least once in three tries? | `pass@k` | 70% |
| Will it work three times in a row? | `pass^k` | 4% |

Use `--verbose` to see `pass@k` and `pass^k`. Caliper also records
[tokens, wall time, and time spent in tools](docs/results.md#token-and-time-usage)
for each attempt. It reports judge time separately.

## Choosing an engine

Choose the agent at run time with `--model`. You can run the same spec on
different agents without editing the YAML.

| Backend | Setup |
| --- | --- |
| `claude-code` (default) | Install [Claude Code](docs/backends.md#claude-code) and run `claude auth login`. |
| `codex` | Run `npm install -g @openai/codex`, then `codex login`. For a [ChatGPT plan](docs/backends.md#running-on-your-chatgpt-plan), also run `caliper login chatgpt`. |
| `pi` | Install [Pi](docs/backends.md#pi) with `npm install -g @earendil-works/pi-coding-agent` and sign in. |
| `hermes` | Sign in to [Hermes Agent](docs/backends.md#hermes) and set a default model. |
| `antigravity` | Install [Antigravity](docs/backends.md#antigravity) and run `agy` once to sign in. |
| `opencode` | Install [OpenCode](docs/backends.md#opencode) with `npm install -g opencode-ai`, then run `opencode auth login`. |

```bash
caliper run inbox-triage/inbox-triage.eval.yaml --model codex
caliper run inbox-triage/inbox-triage.eval.yaml --model codex:gpt-5.6-sol@high
caliper run inbox-triage/inbox-triage.eval.yaml --model pi --judge-model claude-code
```

For `expect:`, the judge uses the selected backend's default model. To keep
the judge fixed across agents, pass the same `--judge-model` to each run.
See [engine syntax and effort levels](docs/backends.md#selecting-an-engine).

## CLI reference

| Command | Description |
| --- | --- |
| `caliper run <spec>` | Run the tasks in a spec and save the results. |
| `caliper validate <spec>` | Check a spec offline without starting an agent. |
| `caliper list [spec]` | List specs or one spec's runs, IDs, and ablations. Use `--format json` with a spec for file paths. |
| `caliper report <spec-or-result>` | Show a saved report again. |
| `caliper compare <A> <B>` | Compare two runs of the same eval task by task. Use `--format json` for scripts. |
| `caliper login chatgpt` | Sign Caliper in to [your ChatGPT plan](docs/backends.md#running-on-your-chatgpt-plan) for Codex runs. |
| `caliper logout chatgpt` | Revoke that login and return to the Codex CLI's login. |
| `caliper telemetry enable\|disable\|status` | Opt in to, disable, or inspect [usage metrics](#usage-metrics). |

Caliper [saves each run](docs/results.md#where-results-are-saved) under
`.caliper/results/<spec>/`. For `report` and either side of `compare`, use
a spec name for its latest run or a JSON path for a specific run.

### `caliper run` flags

| Flag | Default | Description |
| --- | --- | --- |
| `--k INT` | `3` | Attempts per task. |
| `--ablate NAME` | none | Omit one declared skill or MCP server. Repeat to omit more. Use `skill:NAME` or `mcp:NAME` if both share a name. |
| `--workers INT` | `4` | Maximum concurrent attempts across all tasks. |
| `--timeout INT` | `120` | Seconds per agent attempt. |
| `--fail-fast INT` | `0` | Stop a task after this many consecutive `infra_error` or `timeout` outcomes. Zero disables the limit. |
| `--model TARGET` | `claude-code` | Agent to evaluate. Accepts `backend`, `model`, or `backend:model` with optional `@effort`. |
| `--judge-model TARGET` | Selected backend's default model | Judge for `expect:`. Accepts the same syntax as `--model`. |
| `--user-customizations`<br>`--no-user-customizations` | Spec setting, otherwise on | Load or exclude [your agent's customizations](#portable-scores). |
| `--verbose` | off | Show `pass@k`, `pass^k`, task expectations, judge reasoning and scripts, and timing by tool. |
| `--output PATH` | none | Save an extra copy of the results JSON. |

### Exit codes

| Code | Meaning |
| --- | --- |
| `0` | The command completed. Individual tasks can still fail. |
| `1` | Invalid input, such as a missing spec, an unknown flag, or two references to the same run. |
| `2` | Caliper could not run cleanly. Check the backend, login, model, hooks, and unusable attempts. |
| `3` | Reserved for a score below a declared threshold. |
| `130` | Interrupted with Ctrl-C. Caliper saves completed attempts, if any. |

In CI, check the results JSON for your pass criteria. `caliper compare`
reports regressions and still exits `0`. See [exit codes in detail](docs/results.md#exit-codes-in-detail)
and [troubleshooting](docs/troubleshooting.md).

### Usage metrics

Anonymous usage telemetry is **off by default**
([ADR 0053](docs/adr/0053-usage-telemetry-is-opt-in.md)). Caliper makes zero
network calls outside the agent CLI you invoke unless you explicitly opt in
with `caliper telemetry enable`.

When enabled, the [payload](docs/telemetry.md#payload) contains only the
command name, Caliper version, OS family, backend, outcome, and duration
bucket. It excludes prompts, outputs, paths, skill names, model names, and
installation IDs. `caliper telemetry disable`, `CALIPER_TELEMETRY_DISABLED=1`,
or `DO_NOT_TRACK=1` turns collection off at any time.

## Agent skills

The [quick start](#test-your-own-skill) shows how to install these skills.

| Skill | When to use it |
| --- | --- |
| [`grill-skill`](skills/grill-skill/SKILL.md) | Design an eval from real requests or find gaps in an existing spec. |
| [`evaluate-skill`](skills/evaluate-skill/SKILL.md) | Create, validate, or run an eval and explain failures. |
| [`hillclimb-skill`](skills/hillclimb-skill/SKILL.md) | Improve success or reduce token use. The agent edits one thing at a time and tests each change on held-out tasks. Requires at least eight tasks. |

In Claude Code, use a slash command.

```text
/evaluate-skill run inbox-triage/inbox-triage.eval.yaml
```

In Codex, ask for the skill by name.

```text
Use evaluate-skill to run inbox-triage/inbox-triage.eval.yaml and explain failures.
```

## Documentation

| Guide | What you'll find |
| --- | --- |
| [Examples](examples/) | Runnable specs for Superpowers TDD, false success, tool misuse, runaway loops, prompt regressions, stale context, and mid-conversation tasks |
| [Spec reference](docs/spec-reference.md) | Every YAML field, including Git sources, MCP servers, hooks, conversation history, and judging rules |
| [Backends](docs/backends.md) | Agent setup, model selection, and support for MCP and conversation history |
| [Results](docs/results.md) | Scoring, comparisons, exit codes, and the results JSON schema |
| [Troubleshooting](docs/troubleshooting.md) | Fixes for judge, model, and login errors |
| [Usage telemetry](docs/telemetry.md) | Opt-in anonymous command counts and privacy boundaries |
| [Benchmarks](docs/benchmarks.md) | Rust vs. legacy Python CLI latency, RSS, and Criterion microbenchmarks |
| [Formal verification](docs/formal-verification.md) | 24 Kani SMT proofs over scoring, comparisons, and state machines |
| [Glossary](docs/CONTEXT.md) | Caliper terms and definitions |

Upgrading a spec that still uses `skill:`? Follow the
[`skills:` migration guide](docs/MIGRATING-to-skills.md).

## Contributing

See the [contributor guide](.github/CONTRIBUTING.md) for setup, tests, and
where to start. The [feature map](docs/feature-map.md) links each command,
flag, and backend to its tests.

[Design decisions](docs/adr/) · [State machines](docs/statecharts.md) ·
[Formal verification](docs/formal-verification.md) · [Benchmarks](docs/benchmarks.md)

## License

[MIT](LICENSE) © Emrick Donadei
