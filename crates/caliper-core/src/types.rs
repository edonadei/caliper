//! Pure shared value types exchanged across domain, runtime, harness, and CLI crates.

use std::collections::BTreeSet;
use std::fmt;
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::schema::results::{EffortSource, TokenUsage, TranscriptTurn};
use crate::schema::spec::{McpServer, PlantedTurn};

/// Shared authentication-error markers used by refusal classifiers.
pub const AUTH_MARKERS: &str = r"401|unauthorized|not logged in|please (?:login|run /login)|authentication|invalid api key|subscription";

/// Category of a CLI-authored refusal (docs/CONTEXT.md → CLI refusal, docs/adr/0030).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalKind {
    SpendingCap,
    Throttle,
    Config,
}

impl RefusalKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SpendingCap => "spending_cap",
            Self::Throttle => "throttle",
            Self::Config => "config",
        }
    }
}

impl fmt::Display for RefusalKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Structured refusal reported when an agent or judge CLI declines to run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CliRefusal {
    pub kind: RefusalKind,
    pub message: String,
    #[serde(default)]
    pub login: bool,
}

impl CliRefusal {
    pub fn new(kind: RefusalKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            login: false,
        }
    }

    pub fn with_login(kind: RefusalKind, message: impl Into<String>, login: bool) -> Self {
        Self {
            kind,
            message: message.into(),
            login,
        }
    }
}

/// Pattern matchers for [`ConfigSignal`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignalMarkers {
    /// Regular expression searched with DOTALL against lowercased CLI output.
    Regex(String),
    /// Literal lowercased substrings where any match triggers the signal.
    Substrings(Vec<String>),
}

/// Backend-specific configuration-refusal pattern and diagnosis message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigSignal {
    pub markers: SignalMarkers,
    pub diagnosis: String,
    pub login: bool,
}

impl ConfigSignal {
    pub fn regex(pattern: impl Into<String>, diagnosis: impl Into<String>, login: bool) -> Self {
        Self {
            markers: SignalMarkers::Regex(pattern.into()),
            diagnosis: diagnosis.into(),
            login,
        }
    }

    pub fn substrings<I, S>(parts: I, diagnosis: impl Into<String>, login: bool) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            markers: SignalMarkers::Substrings(parts.into_iter().map(Into::into).collect()),
            diagnosis: diagnosis.into(),
            login,
        }
    }
}

/// One turn of an agent conversation transcript.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConversationTurn {
    pub role: String,
    pub content: String,
    #[serde(default)]
    pub tool_name: Option<String>,
    #[serde(default)]
    pub tool_input: Option<serde_json::Map<String, serde_json::Value>>,
    #[serde(default)]
    pub tool_output: Option<String>,
    #[serde(default)]
    pub duration_seconds: Option<f64>,
}

impl ConversationTurn {
    pub fn new(role: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            content: content.into(),
            tool_name: None,
            tool_input: None,
            tool_output: None,
            duration_seconds: None,
        }
    }
}

impl From<ConversationTurn> for TranscriptTurn {
    fn from(turn: ConversationTurn) -> Self {
        TranscriptTurn {
            role: turn.role,
            content: turn.content,
            tool_name: turn.tool_name,
            tool_input: turn.tool_input,
            tool_output: turn.tool_output,
            duration_seconds: turn.duration_seconds,
        }
    }
}

impl From<&ConversationTurn> for TranscriptTurn {
    fn from(turn: &ConversationTurn) -> Self {
        TranscriptTurn {
            role: turn.role.clone(),
            content: turn.content.clone(),
            tool_name: turn.tool_name.clone(),
            tool_input: turn.tool_input.clone(),
            tool_output: turn.tool_output.clone(),
            duration_seconds: turn.duration_seconds,
        }
    }
}

/// Result returned by a harness after running one invocation of an attempt.
#[derive(Debug, Clone, PartialEq)]
pub struct AttemptResult {
    pub transcript: Vec<ConversationTurn>,
    pub final_output: String,
    pub exit_code: i32,
    pub duration_seconds: f64,
    pub error: Option<String>,
    pub timed_out: bool,
    pub resolved_model: Option<String>,
    pub effort: Option<String>,
    pub effort_source: Option<EffortSource>,
    pub usage: Option<TokenUsage>,
    pub cancelled: bool,
    pub salvaged: bool,
    pub refusal: Option<CliRefusal>,
    pub loaded_user_customizations: Option<Vec<String>>,
    pub user_skill_names: Vec<String>,
    pub user_skill_paths: IndexMap<String, String>,
    pub builtin_skill_names: Option<Vec<String>>,
    pub tool_seconds: Option<f64>,
}

impl AttemptResult {
    pub fn new(
        transcript: Vec<ConversationTurn>,
        final_output: impl Into<String>,
        exit_code: i32,
        duration_seconds: f64,
    ) -> Self {
        Self {
            transcript,
            final_output: final_output.into(),
            exit_code,
            duration_seconds,
            error: None,
            timed_out: false,
            resolved_model: None,
            effort: None,
            effort_source: None,
            usage: None,
            cancelled: false,
            salvaged: false,
            refusal: None,
            loaded_user_customizations: None,
            user_skill_names: Vec::new(),
            user_skill_paths: IndexMap::new(),
            builtin_skill_names: None,
            tool_seconds: None,
        }
    }
}

/// Outcome produced by the judge evaluating one attempt.
#[derive(Debug, Clone, PartialEq)]
pub struct JudgeResult {
    pub passed: bool,
    pub assert_passed: Option<bool>,
    pub assert_evidence: Option<String>,
    pub autorater_passed: Option<bool>,
    pub autorater_reasoning: Option<String>,
    pub errored: bool,
    pub resolved_model: Option<String>,
    pub autorater_seconds: Option<f64>,
    pub autorater_script: Option<String>,
}

impl JudgeResult {
    pub fn new(passed: bool) -> Self {
        Self {
            passed,
            assert_passed: None,
            assert_evidence: None,
            autorater_passed: None,
            autorater_reasoning: None,
            errored: false,
            resolved_model: None,
            autorater_seconds: None,
            autorater_script: None,
        }
    }
}

/// Resolved reference to a skill in the neighbourhood (docs/adr/0013, 0016, 0017).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillRef {
    pub name: String,
    pub path: PathBuf,
    pub source_kind: String,
    pub git_repo: Option<String>,
    pub git_sha: Option<String>,
}

impl SkillRef {
    pub fn from_path(name: impl Into<String>, path: impl Into<PathBuf>) -> Self {
        Self {
            name: name.into(),
            path: path.into(),
            source_kind: "path".to_string(),
            git_repo: None,
            git_sha: None,
        }
    }

    pub fn from_git(
        name: impl Into<String>,
        path: impl Into<PathBuf>,
        git_repo: impl Into<String>,
        git_sha: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            path: path.into(),
            source_kind: "git".to_string(),
            git_repo: Some(git_repo.into()),
            git_sha: Some(git_sha.into()),
        }
    }

    /// Directory containing this skill's `SKILL.md`.
    pub fn directory(&self) -> &Path {
        self.path.parent().unwrap_or_else(|| Path::new(""))
    }
}

/// Per-attempt execution context handed to a harness backend.
#[derive(Debug, Clone, PartialEq)]
pub struct RunContext {
    pub task_id: String,
    pub attempt: usize,
    pub prompt: String,
    pub skill_refs: Vec<SkillRef>,
    pub model: Option<String>,
    pub timeout: u64,
    pub isolated_home: String,
    pub workdir: String,
    pub extra_path: Vec<String>,
    pub forbidden_files: Vec<String>,
    pub mcp_servers: Option<IndexMap<String, McpServer>>,
    pub user_customizations: bool,
    pub spec_mcp_names: BTreeSet<String>,
    pub spec_skill_names: BTreeSet<String>,
    pub history: Option<Vec<PlantedTurn>>,
}

impl RunContext {
    /// Ensure `spec_skill_names` includes every skill in `skill_refs` and
    /// `spec_mcp_names` includes every server key in `mcp_servers` (matching Python `__post_init__`).
    pub fn populate_spec_names(&mut self) {
        for r in &self.skill_refs {
            self.spec_skill_names.insert(r.name.clone());
        }
        if let Some(ref servers) = self.mcp_servers {
            for name in servers.keys() {
                self.spec_mcp_names.insert(name.clone());
            }
        }
    }
}

/// Result of running a lifecycle hook or assertion step in an attempt workdir.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepResult {
    pub exit_code: i32,
    pub output: String,
    pub timed_out_after: Option<u64>,
}

impl StepResult {
    pub fn ok(&self) -> bool {
        self.exit_code == 0 && self.timed_out_after.is_none()
    }
}

/// Captured subprocess execution result with optional per-line monotonic timestamps.
#[derive(Debug, Clone, PartialEq)]
pub struct ProcessResult {
    pub stdout: String,
    pub stderr: String,
    pub returncode: i32,
    pub timed_out: bool,
    pub cancelled: bool,
    pub stdout_lines: Option<Vec<(f64, String)>>,
    pub end_monotonic: Option<f64>,
}

/// Result of a single prompt invocation (typically the LLM judge autorater).
#[derive(Debug, Clone, PartialEq)]
pub struct PromptResult {
    pub text: String,
    pub resolved_model: Option<String>,
    pub error: Option<String>,
    pub refusal: Option<CliRefusal>,
    pub seconds: Option<f64>,
}

impl PromptResult {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            resolved_model: None,
            error: None,
            refusal: None,
            seconds: None,
        }
    }
}

/// Return the content of the last non-empty `assistant` turn in `transcript`, or `""`.
pub fn last_assistant(transcript: &[ConversationTurn]) -> &str {
    transcript
        .iter()
        .rev()
        .filter(|turn| turn.role == "assistant")
        .map(|turn| turn.content.as_str())
        .find(|text| !text.is_empty())
        .unwrap_or("")
}

/// Parse a JSON string and return its top-level object map, or `None` on parse failure or non-object.
pub fn json_dict(raw: &str) -> Option<serde_json::Map<String, serde_json::Value>> {
    match serde_json::from_str::<serde_json::Value>(raw).ok()? {
        serde_json::Value::Object(map) => Some(map),
        _ => None,
    }
}

/// Read a UTF-8 file (stripping an optional UTF-8 BOM) and parse its top-level JSON object.
pub fn json_dict_file(path: &Path) -> Option<serde_json::Map<String, serde_json::Value>> {
    let text = std::fs::read_to_string(path).ok()?;
    let trimmed = text.strip_prefix('\u{feff}').unwrap_or(&text);
    json_dict(trimmed)
}
