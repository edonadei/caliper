# Support native MCP servers and user customizations on `pi`

Supersedes [ADR 0010](0010-pi-mcp-unsupported-by-design.md).

Starting in `0.99.0`, `@earendil-works/pi-coding-agent` ships first-class native
MCP support: a built-in MCP extension, `mcp.json` (`mcpServers`) in the config
home (`$PI_CODING_AGENT_DIR`, else `~/.pi/agent`), `pi mcp` CLI commands, and
stdio and Streamable HTTP transports. ADR 0010 anticipated this: "If pi ever
ships first-class MCP, this ADR is superseded — flip `supports_mcp` and drop the
hint."

We now enable `supports_mcp = True` on `PiHarness`, drop
`mcp_unsupported_hint`, materialize declared `mcp:` servers into the attempt's
isolated `mcp.json`, and enable user customizations on `pi`.

## Materializing `mcp:` onto `pi`

- **Config file.** `PI_MCP_CONFIG` (`CliConfig("mcp.json", JSON, frozenset(),
  "mcpServers")`) rewrites `mcp.json` into the attempt's config home with `0600`
  permissions (ADR 0009), keeping only declared servers when isolated and
  merging user servers underneath declared ones (spec wins collisions, including
  ablated names) when user customizations are on (ADR 0028).
- **Transports.** `ResolvedMcpServer.entry()` omits `type`, emitting
  `command`/`args`/`env` for stdio and `url`/`headers` for remotes. `pi` rejects
  `"type": "sse"` and speaks only Streamable HTTP for remote URLs, so `http` and
  `sse` collapse onto Streamable HTTP, matching `codex` and `antigravity`.
- **Literal escaping for declared servers.** `pi` parses `env` and `headers`
  values in `mcp.json` with the same resolver as `models.json` (`!command`,
  `$NAME`/`${NAME}`, `$$`, `$!`). After Caliper interpolates `${VAR}` at the
  harness boundary (ADR 0009), `_pi_mcp_entry` escapes `$` → `$$` and a leading
  `!` → `$!` so resolved secrets are read literally and spec entries never
  execute `!command` or fail on `$` inside a secret.
- **Default `codemode` exposure.** Caliper leaves `exposure` unset on declared
  entries so `pi` runs with its real default (`codemode`). Nested tool calls
  made from codemode scripts still run through `pi`'s tool pipeline and emit
  `tool_execution_start`/`tool_execution_end` events carrying
  `mcp__<server>__<tool>` in `--mode json`.
- **Tool-name normalization.** `pi` replaces characters outside `[A-Za-z0-9_]`
  with `_` when forming `mcp__<server>__<tool>` (so `my-server` becomes
  `mcp__my_server__<tool>`). `PiHarness._read()` normalizes matching prefixes
  back to the configured server name (`mcp__my-server__<tool>`), matching
  `opencode` so `mcp_server_of` attributes hyphenated servers accurately.
- **Protocol version.** `@earendil-works/pi-mcp` speaks MCP `2025-11-25` down to
  `2024-11-05` (`initialize` + `notifications/initialized`), not `2026-07-28`,
  so `speaks_modern_mcp` stays `False` (ADR 0035).

## User customizations on `pi`

With `supports_mcp = True`, `pi` opts into the standard user-customization layer
(ADR 0028):

- **User `mcp.json` and `mcp-auth.json`.** Enabled user servers merge under
  declared ones; servers marked `"enabled": false` stay disabled and are omitted
  from `loaded_user_customizations`. Host `!command` and `$NAME`/`${NAME}`
  values in enabled user servers (`env`, `headers`, `oauth.clientSecret`)
  resolve on the host during `_prepare` (following ADR 0040, skipping
  spec-declared names). `mcp-auth.json` is copied into the attempt only when
  user customizations are on so user OAuth MCP servers remain signed in.
- **Skills, rules, and settings.** User skills from `<config-home>/skills`
  (recursive, declared names win), rule files (`AGENTS.override.md`,
  `AGENTS.md`, `CLAUDE.md`, `SYSTEM.md`, `APPEND_SYSTEM.md`), and
  `settings.json` are staged and recorded with their kind prefixes. User
  `extensions/`, `prompts/`, and `~/.agents/skills/` are not staged yet.

## Considered options

- **Pass `--no-mcp` on isolated attempts with no declared servers.** Rejected:
  `--no-mcp` was added in `pi 1.0.4`, whereas native MCP landed in `0.99.0` and
  non-MCP evals still run on older `pi` CLIs (`0.8x`). Stripping `mcp.json`
  through `PI_MCP_CONFIG` leaves `pi 0.99.0+` with zero servers (skipping the
  lazy MCP runtime altogether) without breaking older CLIs with an unknown flag.
- **Force `"exposure": "direct"` on declared servers.** Rejected: `pi` defaults
  to `codemode` for user-configured servers (`pi mcp add`), and nested codemode
  calls already emit `tool_execution_start` with `mcp__<server>__<tool>`. Using
  `pi`'s default matches how real users run `pi`.

## Consequences

- Every registered Caliper backend now supports `mcp:` and user customizations.
- Specs that previously failed on `pi` with ADR 0010's refusal now run natively
  against `pi` 0.99.0+.
- `pi` runs load user customizations by default (ADR 0028); pass
  `--no-user-customizations` or pin `user_customizations: false` for portable
  runs.
