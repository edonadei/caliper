# Grill skill reference

`caliper <command> --help` lists every flag.

## Commands

```bash
caliper validate path/to/spec.eval.yaml                   # offline check: unknown keys, bad regexes, missing assert: files
caliper run path/to/spec.eval.yaml --k 1                  # first run: catches spec errors
caliper run path/to/spec.eval.yaml --k 3 --ablate my-skill   # the control, run once and kept
caliper run path/to/spec.eval.yaml --k 3                  # full run, after each skill edit
caliper run path/to/spec.eval.yaml --no-user-customizations  # isolated: only the spec's mcp: servers

# A bare spec name resolves to that spec's LATEST run, so address the control by
# its saved results path.
caliper compare .caliper/results/<spec>/<control-run>.json <spec>

caliper list <spec>                                       # its runs, ablated ones marked
caliper list <spec> --format json                         # the same, with each run's path
caliper report <spec> --verbose                           # full output, passing tasks and Tools breakdown too
caliper report <spec> --run 2026-06-21T14-53-12Z --verbose
```

The engine is chosen at run time, never in the spec: `--model` for the skill
and `--judge-model` for the judge, each `backend`, `backend:model` or a bare
model (`--model codex`, `--model codex:gpt-5-codex`), with an optional
`@effort` (`--model codex:gpt-5-codex@high`). Backends are
`claude-code` (default), `codex`, `pi`, `hermes`, `antigravity` and `opencode`
(models named `provider/model`, e.g. `--model opencode:openai/gpt-6.1-terra`);
on a ChatGPT plan, run
`caliper login chatgpt` once before `--model codex`. The judge defaults to the
`--model` backend; pass the same `--judge-model` to runs you compare across
engines. Other `caliper run` flags: `--workers` (parallel attempts, default
`4`), `--timeout` (seconds per attempt, default `120`), `--fail-fast` (stop a
task after N consecutive unusable attempts), `--verbose`, and `--output` (also
save results JSON to a path).

## Spec skeleton

```yaml
skills:                          # installed at the agent's skills root, never
  - ./SKILL.md                   #   preloaded: the agent has to choose it
  - ../other-skill/SKILL.md      # a neighbour it could be confused with
  - repo: mattpocock/skills      # or a git source caliper clones
    ref: 49dd158d1076134a641b33efb035946536778336  # optional: branch, tag or commit (short is fine); omit to track the default branch
    path: skills/engineering/tdd/SKILL.md  # one skill per entry; omit only if the repo root is a skill

sandbox:
  forbidden_files:               # extra patterns only: the spec itself and any
    - "./answers/.*"             #   .caliper/ directory are forbidden already

tasks:
  - name: Happy path — <what success looks like>
    setup: <optional shell command, run in the attempt workdir>
    history: <optional ./path to earlier turns the agent resumes from>
    prompt: <what a real user would type; never names the skill>
    expect: <natural-language success criterion>
    assert: |
      # optional deterministic check
    activates: [my-skill]

  - name: Edge case — <tricky but valid input>
    prompt: ...
    expect: ...
    activates: [my-skill]

  - name: Adversarial — <what the skill should refuse or avoid>
    prompt: ...
    expect: <describes the refusal or safe behavior>
    activates: [my-skill]

  - name: Neighbour — <a prompt that belongs to other-skill>
    prompt: ...
    activates: [other-skill]     # trigger probe: no judge, cheap

  - name: Silence — <work no declared skill should answer>
    prompt: ...
    activates: []                # trigger probe
```

Each task needs at least one of `expect`, `assert` or `activates`, and a blank
`expect:` or `assert:` is refused. A spec needs
at least one task, and task names must be unique: `compare` matches tasks across
runs by name. A spec that pins `backend`, `model` or a `judge:` block fails
validation.

## Writing tasks

- **Never name the skill in a prompt.** "Use the commit-message skill to…"
  removes the very choice being measured. Write the prompt a real user would.
- **`activates:` asserts the exact set** of skills that loaded: `[a]` means `a`
  and nothing else, `[]` means silence. Names are the frontmatter `name:`, not
  filenames. By default the user's own skills are installed too, and one that
  fires fails the match; isolate the run to install only the declared skills.
  Skills the CLI ships itself (Claude Code's `claude-api`) never fail it: they
  show as a `built-in skills` note, unscored. If yours delegates to another, declare it and
  list the whole chain.
- **Single-shot.** Each attempt is one prompt; nobody answers the agent's
  questions. For a skill that asks before acting, judge the first turn:
  `expect:` the question, `assert:` that nothing was done yet.
- **Mid-conversation tasks.** For a skill a human enters by slash command, or a
  playbook that assumes earlier turns, plant them with `history: ./h.history.yaml`: a
  list starting with a user turn, each `- user: <text>` or
  `- assistant: <text>`, where an assistant turn may add `shell:` entries of
  `run:` and `output:`. `prompt:` is the next user turn. A user turn of
  `/name args` enters that declared skill, expanded as if typed. Make `setup:`
  build what the history claims: the agent trusts a planted output over the
  disk. The judge reads planted turns as prior context, never as the agent's.
  Not on hermes or antigravity. OpenCode requires an explicit
  `--model opencode:<provider>/<model>` or `model` in its config for history.
- **Attempt workdir.** `setup:`, the agent, `assert:` and `cleanup:` all run in
  one fresh, empty directory per attempt, so relative paths mean the same file
  to each. It is not the spec's directory and not a git repo: build what the task
  needs in `setup:` (`cp -R "$CALIPER_SPEC_DIR/fixture/." .`, `git init`).
  Fixed `/tmp` paths collide across attempts running in parallel. A failed
  `setup:`, or one running past 600 seconds, records an unusable `infra_error`.
  An `assert:` is killed after 30 seconds and gives no verdict.
- **`expect:` is a pass/fail criterion.** Say what evidence the judge should
  look for and what counts as failure:

  ```yaml
  expect: |
    Pass if the agent identifies the null dereference in user_lookup.py and
    explains the failing path. Fail if it only gives generic style advice,
    misses the bug, or claims tests passed without running them.
  ```

- **Add `assert:`** when the outcome is a fact an LLM judge might guess wrong:
  a file's existence or exact content, a command's exit code or output, git
  state, a JSON value, a test suite's result.
- **MCP tools.** If the skill needs MCP servers, declare them in a top-level
  `mcp:` block: stdio (`command`, `args`, `env`) or remote (`type: http`/`sse`,
  `url`, `headers`). Put secrets in host env vars as `${VAR}`. Stdio paths
  starting with `./` resolve from the spec's directory, and a server that can't
  start stops the run as a configuration error. All six backends
  (`claude-code`, `codex`, `pi`, `hermes`, `antigravity` and `opencode`) honor
  `mcp:`.
- **User customizations.** By default a run also loads the user's own skills,
  rules, settings, plugins, MCP servers, connectors and (on `claude-code`) the
  skills synced from claude.ai, so a task may rely on a connector the user has. Put `user_customizations: false` at the top of the
  spec for a portable score (see "Whose setup is measured" in
  [SKILL.md](SKILL.md)).

## Mining past sessions

Each backend keeps the user's past sessions on disk:

| Backend | Sessions |
|---|---|
| `claude-code` | `${CLAUDE_CONFIG_DIR:-~/.claude}/projects/<project>/<session>.jsonl` |
| `codex` | `${CODEX_HOME:-~/.codex}/sessions/YYYY/MM/DD/*.jsonl` |
| `pi` | `${PI_CODING_AGENT_DIR:-~/.pi/agent}/sessions/*.jsonl` |
| `hermes` | SQLite; `hermes sessions export --newer-than 30d -` prints JSONL |
| `antigravity` | `~/.gemini/antigravity-cli/brain/<conversation>/.system_generated/logs/transcript.jsonl` |
| `opencode` | SQLite; `opencode session list --format json` names them, `opencode export <id>` prints one as JSON |

Search the last 30 days, newest first, by the skill's `name` and the words of
its `description`, and sort each hit into the question it answers:

- **Fired**: a call to the skill (claude-code logs
  `"name":"Skill","input":{"skill":"<name>"}`) or a read of its `SKILL.md`.
  The user turn that led there is a happy-path prompt.
- **Missed**: a request the `description` covers where the skill never
  loaded. A trigger probe, `activates: [<skill>]`.
- **Corrected**: the next user turn pushes back on, undoes or redoes the
  agent's work. An edge case or adversarial task; the correction says what
  `expect:` must demand.
- **Neighbour's**: a request that belongs to another skill. A neighbour probe.

Stop at five candidates or the end of the window. Show the shortlist, each
candidate tagged with its question, and let the user keep or drop each one.

The spec gets committed, so rewrite every prompt before it goes in: keep the
request's shape and difficulty, swap names, paths, repos, hosts, secrets and
customer data for neutral stand-ins, and rebuild in `setup:` the files the
request relied on. A hit deep in a conversation keeps its earlier turns as the
task's `history:` file, rewritten the same way.

## Reading a run

Failed tasks are shown automatically with their output and `assert_evidence`.

- `✗` is a real `task_fail`. `⊘` is an unusable attempt (`infra_error`,
  `timeout`, `judge_error`), excluded from the score and counted separately. A
  run where every attempt was unusable measured nothing: it is saved, but
  `caliper run` exits `2`.
- Activation has its own column, never blended into the score. A task without
  `activates:` shows *skipped*.
- A run stopped with Ctrl-C, by `--fail-fast` (`aborted`), or by a spending cap
  is scored over the attempts it has: a smaller sample, not a worse skill.
  Re-run before drawing a conclusion.
- `report` shows a `tool time` note (the wall-clock union of top-level tool
  calls, `tool_seconds`, as a share of wall time) and an `MCP servers` `time`
  column when available; `--verbose` adds a per-tool timing breakdown.
- `compare` shows `Δ = b − a` per task; any drop is flagged. Token, wall-time,
  and (when both sides report it) tool-time deltas are shown too, and are never
  a regression. It warns when a git-sourced
  skill's text drifted between the runs (pin `ref:`), when the declared skills
  differ, when the runs loaded user customizations differently, or when they
  were graded by different judges.

## Troubleshooting

**`Not logged in`**
The agent's or the judge's CLI login lapsed, so the run stopped with exit `2`.
The error says how to log in, usually by naming the backend's login command.
Ask the user before running it, then rerun. For agy or pi, ask the user to run
the CLI once in their own terminal: it opens a chat UI rather than exiting.

**`The <backend> judge cannot run` / `The <backend> judge was rate limited`**
The judge CLI reached the provider and the call was refused. Pass
`--judge-model <backend[:model]>` to pick an available judge engine or model. An
unavailable judge model, a failed judge login, or a spending cap stops the run
with exit `2`; a rate limit is retried, and one that outlasts the retries is a
per-attempt `judge_error`.
