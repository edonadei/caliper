//! Registered CLI agent backends and facts needed outside their harnesses (docs/adr/0020).

/// Metadata for a registered CLI agent backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Backend {
    pub name: &'static str,
    pub harness: &'static str,
    pub mcp_tool_separator: &'static str,
    pub effort_levels: Option<&'static [&'static str]>,
}

impl Backend {
    /// Returns whether this backend accepts the given effort level.
    ///
    /// Backends with `effort_levels == None` (such as `codex`) pass any effort
    /// word through to their CLI without upfront validation.
    pub fn accepts_effort(&self, level: &str) -> bool {
        match self.effort_levels {
            None => true,
            Some(levels) => levels.contains(&level),
        }
    }
}

const BASE_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
const HERMES_EFFORTS: &[&str] = &[
    "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
];
const PI_EFFORTS: &[&str] = &["off", "minimal", "low", "medium", "high", "xhigh", "max"];
const OPENCODE_EFFORTS: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// All registered backends in canonical definition order.
pub const BACKENDS: &[Backend] = &[
    Backend {
        name: "claude-code",
        harness: "caliper.harness.claude_code:ClaudeCodeHarness",
        mcp_tool_separator: "__",
        effort_levels: Some(BASE_EFFORTS),
    },
    Backend {
        name: "codex",
        harness: "caliper.harness.codex:CodexHarness",
        mcp_tool_separator: "__",
        effort_levels: None,
    },
    Backend {
        name: "hermes",
        harness: "caliper.harness.hermes:HermesHarness",
        mcp_tool_separator: "__",
        effort_levels: Some(HERMES_EFFORTS),
    },
    Backend {
        name: "pi",
        harness: "caliper.harness.pi:PiHarness",
        mcp_tool_separator: "__",
        effort_levels: Some(PI_EFFORTS),
    },
    Backend {
        name: "antigravity",
        harness: "caliper.harness.antigravity:AntigravityHarness",
        mcp_tool_separator: "_",
        effort_levels: Some(BASE_EFFORTS),
    },
    Backend {
        name: "opencode",
        harness: "caliper.harness.opencode:OpenCodeHarness",
        mcp_tool_separator: "__",
        effort_levels: Some(OPENCODE_EFFORTS),
    },
];

/// Canonical names of all registered backends.
pub const VALID_BACKENDS: &[&str] = &[
    "claude-code",
    "codex",
    "hermes",
    "pi",
    "antigravity",
    "opencode",
];

/// All recognized effort level keywords across every backend.
pub const EFFORT_WORDS: &[&str] = &[
    "none", "off", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
];

/// Runtime default backend when none is named (docs/adr/0004, docs/adr/0034).
pub const DEFAULT_BACKEND: &str = "claude-code";

/// Resolve known backend aliases to their canonical backend name.
pub fn normalize_backend(value: &str) -> &str {
    match value {
        "claude" | "claude_code" => "claude-code",
        "agy" => "antigravity",
        other => other,
    }
}

/// Look up a registered backend by canonical name or alias.
pub fn get_backend(name: &str) -> Option<&'static Backend> {
    let canonical = normalize_backend(name);
    BACKENDS.iter().find(|b| b.name == canonical)
}

/// Returns `true` if `name` is an exact canonical backend name in [`VALID_BACKENDS`].
pub fn is_valid_backend(name: &str) -> bool {
    VALID_BACKENDS.contains(&name)
}

/// Returns `true` if `word` is in [`EFFORT_WORDS`].
pub fn is_effort_word(word: &str) -> bool {
    EFFORT_WORDS.contains(&word)
}

/// Return the MCP tool name separator for `backend` (`"__"` by default, `"_"` for antigravity).
pub fn mcp_tool_separator(backend: &str) -> &'static str {
    get_backend(backend)
        .map(|entry| entry.mcp_tool_separator)
        .unwrap_or("__")
}

/// Format an MCP tool name as `mcp<sep><server><sep><tool>` (docs/adr/0043).
pub fn mcp_tool_name(backend: &str, server: &str, tool: &str) -> String {
    let sep = mcp_tool_separator(backend);
    format!("mcp{sep}{server}{sep}{tool}")
}

/// Return the longest matching MCP server prefix for `tool_name`, or `None`.
///
/// On equal-length matches, the first server in `servers` wins (matching Python `max(..., key=len)`).
pub fn mcp_server_of<'a, S: AsRef<str>>(
    tool_name: &str,
    servers: &'a [S],
    backend: &str,
) -> Option<&'a str> {
    let sep = mcp_tool_separator(backend);
    let after_mcp = tool_name.strip_prefix("mcp")?.strip_prefix(sep)?;
    let mut best: Option<&'a str> = None;
    for srv in servers {
        let name = srv.as_ref();
        if let Some(rest) = after_mcp.strip_prefix(name) {
            if rest.starts_with(sep) && best.is_none_or(|prev| name.len() > prev.len()) {
                best = Some(name);
            }
        }
    }
    best
}
