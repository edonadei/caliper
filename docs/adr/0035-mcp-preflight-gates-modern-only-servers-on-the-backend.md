# MCP preflight gates modern-only servers on the backend

MCP 2026-07-28 drops the `initialize` handshake, and a server that speaks only
that revision rejects it. Preflight still sends `initialize` first and sends
`server/discover` only after a rejection. A legacy server sees exactly the
exchange it saw before, and a server that speaks both revisions answers
`initialize`, so every backend can connect to it. The spec's discover-first
order is for a client choosing how to talk; preflight only asks whether this
backend's agent can connect. Claude Code still talks 2026-07-28 to a server that
speaks both, so for such a server preflight checks the older exchange, as it
did before this decision. *(Amended: on a backend that speaks 2026-07-28,
preflight now probes `server/discover` first — see below.)*

A modern-only server passes only when the backend declares
`speaks_modern_mcp`. A live modern server is not proof the agent can use it:
codex opens stdio servers with `initialize` only, and hermes falls forward to
`server/discover` only for some `initialize` errors. An
`UnsupportedProtocolVersion` reply (-32022) proves the server is alive, not that
it shares a version, so it stops the run too, as does a discovery result
that doesn't list 2026-07-28. A modern `tools/list` must carry the
`resultType`, whole-number `ttlMs` and `cacheScope` the revision requires, and
no `error` key beside its result: Claude Code drops a server's tools otherwise.
*(Amended: a field left out passes; only a disallowed value fails — see below.)*

The flag is per backend, not per installed version. Caliper assumes a current
`claude-code` (2.1.292 or later, where 2026-07-28 is the stdio default) rather
than probing the CLI version on every run.

## Amendment: preflight opens a server the way the backend's agent does

Checking the older exchange let a broken server through. A dual-era server
whose 2026-07-28 `tools/list` held a `ttlMs` of `1.5` answered `initialize`,
so it passed preflight, and then Claude Code dropped its tools: the attempt
scored as a task failure instead of stopping the run.

On a backend with `speaks_modern_mcp`, preflight now follows the stdio
transport's fallback, as Claude Code does. It sends `server/discover` first. A
discovery result is checked in 2026-07-28, an `UnsupportedProtocolVersion`
reply stops the run, and any other error falls back to `initialize` on the same
process. A server that stays silent past the 3-second discovery wait, exits, or
sends something unreadable is restarted before the fallback, since a read
from the abandoned probe may still be waiting on its output.

The other backends still send `initialize` first, because their agents do.
A legacy server on those backends still never sees `server/discover` unless
it rejects `initialize`.

## Amendment: a tool list may leave out what Claude Code does not need

Claude Code 2.1.306 lists and calls a server's tools when its 2026-07-28
`tools/list` leaves out `resultType`, `ttlMs` or `cacheScope`. Requiring them
stopped runs that would have worked. Preflight now rejects only a value the
revision does not allow: a `resultType` other than `complete`, a `ttlMs` that
is not a whole number from 0 to 2^53 − 1, or a `cacheScope` other than `public`
or `private`. Each of these made Claude Code drop the tools. So did `error:
null` beside the result, which preflight still rejects.

## Amendment: a remote server is checked with `initialize`

Preflight skipped `http` and `sse` servers, so a dead URL or a wrong token cost
the agent its tools and scored as a task failure. It now sends each remote
server an `initialize`, closes any session it opened, and stops the run only on a
failure the agent would hit too. When the answer proves nothing, the server passes, because stopping a run
that would have worked is worse than the old behaviour.

- **Down.** An unreachable server, a timeout or a 5xx is retried three times, as
  Claude Code does, before the run stops.
- **401 or 403.** Stops the run, unless the backend declares `signs_in_to_mcp`
  and the user's own login could fix it. An `Authorization` header in the spec
  rules that out: Claude Code then reports a failed connection and never falls
  back to OAuth. Other headers, such as an API key, rule it out unless the server
  asks for a bearer token.
- **2026-07-28 only.** Such a server usually rejects `initialize` with -32601 or
  an error from -32020 to -32022. On a backend with `speaks_modern_mcp` that
  passes, and any other error is settled by asking `server/discover`.
- **HTTP+SSE only.** A server that refuses the POST with 400, 404 or 405 gets a
  `GET`. If that opens a 2024-11-05 `endpoint` stream, the server passes unless
  the backend declares `SseMcp::Unsupported`. Claude Code opens a `type: sse`
  server with a `GET` alone, so preflight does too.
- **Not judged.** Redirects, 429, unexpired certificates that Caliper's bundled
  roots can't verify, and servers off localhost when the host sets a proxy
  variable. Attempts don't inherit that variable, but an agent can read a proxy
  from its own settings.

A firewall that refuses Caliper's client but not the agent's would still stop
the run. The tool list isn't checked, so a remote server whose 2026-07-28
`tools/list` is malformed still gets through. Checking it means speaking both
revisions over HTTP; do that if it ever costs someone a run.
