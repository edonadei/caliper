//! Saved-run, scoring, usage, activation, and run-comparison schemas.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use chrono::{DateTime, NaiveDateTime, Utc};
use indexmap::{IndexMap, IndexSet};
use serde::de;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::backends::mcp_server_of;

/// Era tag for runs using install-and-discover skill loading (docs/adr/0013).
pub const ERA_INSTALL_AND_DISCOVER: &str = "install-and-discover";

/// Prefix used in `RunMeta.ablated` and `RunMeta.loaded_user_customizations` for MCP servers.
pub const MCP_ABLATION_PREFIX: &str = "mcp:";

/// Validation error for saved-run / results schema invariants.
#[derive(Debug, Error)]
pub enum ResultsError {
    #[error("{0}")]
    Validation(String),
}

// ---------------------------------------------------------------------------
// Enums
// ---------------------------------------------------------------------------

/// Lifecycle hook phase that recorded a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookPhase {
    Setup,
    Cleanup,
}

impl HookPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Setup => "setup",
            Self::Cleanup => "cleanup",
        }
    }
}

impl fmt::Display for HookPhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Provenance of `RunMeta.effort` (docs/adr/0045).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffortSource {
    Reported,
    Named,
    Config,
}

impl EffortSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reported => "reported",
            Self::Named => "named",
            Self::Config => "config",
        }
    }
}

impl fmt::Display for EffortSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Typed result of a single attempt (docs/adr/0001, docs/CONTEXT.md → Outcome).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Pass,
    TaskFail,
    JudgeError,
    InfraError,
    Timeout,
    Cheat,
    NotChecked,
}

impl Outcome {
    /// All 7 outcome variants.
    pub const ALL: [Self; 7] = [
        Self::Pass,
        Self::TaskFail,
        Self::JudgeError,
        Self::InfraError,
        Self::Timeout,
        Self::Cheat,
        Self::NotChecked,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::TaskFail => "task_fail",
            Self::JudgeError => "judge_error",
            Self::InfraError => "infra_error",
            Self::Timeout => "timeout",
            Self::Cheat => "cheat",
            Self::NotChecked => "not_checked",
        }
    }

    pub fn is_usable(self) -> bool {
        matches!(self, Self::Pass | Self::TaskFail | Self::Cheat)
    }

    pub fn is_execution_noise(self) -> bool {
        matches!(self, Self::JudgeError | Self::InfraError | Self::Timeout)
    }

    pub fn is_activation_usable(self) -> bool {
        !matches!(self, Self::InfraError | Self::Timeout)
    }
}

impl Ord for Outcome {
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl PartialOrd for Outcome {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

// ---------------------------------------------------------------------------
// Deserialization validators
// ---------------------------------------------------------------------------

fn validate_seconds(val: f64, field: &str) -> Result<f64, String> {
    if !val.is_finite() || val < 0.0 {
        return Err(format!("{field} must be a finite number >= 0, got {val}"));
    }
    Ok(val)
}

fn validate_fraction(val: f64, field: &str) -> Result<f64, String> {
    if !val.is_finite() || !(0.0..=1.0).contains(&val) {
        return Err(format!(
            "{field} must be a finite number in 0..=1, got {val}"
        ));
    }
    Ok(val)
}

fn validate_finite(val: f64, field: &str) -> Result<f64, String> {
    if !val.is_finite() {
        return Err(format!("{field} must be finite, got {val}"));
    }
    Ok(val)
}

fn deserialize_seconds<'de, D>(deserializer: D) -> Result<f64, D::Error>
where
    D: Deserializer<'de>,
{
    let val = f64::deserialize(deserializer)?;
    validate_seconds(val, "duration").map_err(de::Error::custom)
}

fn deserialize_opt_seconds<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: Deserializer<'de>,
{
    let opt = Option::<f64>::deserialize(deserializer)?;
    match opt {
        Some(val) => validate_seconds(val, "duration")
            .map(Some)
            .map_err(de::Error::custom),
        None => Ok(None),
    }
}

fn deserialize_fraction<'de, D>(deserializer: D) -> Result<f64, D::Error>
where
    D: Deserializer<'de>,
{
    let val = f64::deserialize(deserializer)?;
    validate_fraction(val, "score").map_err(de::Error::custom)
}

fn deserialize_opt_fraction<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: Deserializer<'de>,
{
    let opt = Option::<f64>::deserialize(deserializer)?;
    match opt {
        Some(val) => validate_fraction(val, "score")
            .map(Some)
            .map_err(de::Error::custom),
        None => Ok(None),
    }
}

fn deserialize_opt_finite<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: Deserializer<'de>,
{
    let opt = Option::<f64>::deserialize(deserializer)?;
    match opt {
        Some(val) => validate_finite(val, "float")
            .map(Some)
            .map_err(de::Error::custom),
        None => Ok(None),
    }
}

fn deserialize_k<'de, D>(deserializer: D) -> Result<usize, D::Error>
where
    D: Deserializer<'de>,
{
    let val = usize::deserialize(deserializer)?;
    if val < 1 {
        return Err(de::Error::custom("k must be >= 1"));
    }
    Ok(val)
}

fn deserialize_present_usize<'de, D>(deserializer: D) -> Result<Option<usize>, D::Error>
where
    D: Deserializer<'de>,
{
    usize::deserialize(deserializer).map(Some)
}

fn serialize_timestamp<S>(dt: &DateTime<Utc>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    let micros = dt.timestamp_subsec_micros();
    let formatted = if micros == 0 {
        dt.format("%Y-%m-%dT%H:%M:%SZ").to_string()
    } else {
        format!("{}.{:06}Z", dt.format("%Y-%m-%dT%H:%M:%S"), micros)
    };
    serializer.serialize_str(&formatted)
}

fn deserialize_timestamp<'de, D>(deserializer: D) -> Result<DateTime<Utc>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = String::deserialize(deserializer)?;
    if let Ok(dt) = DateTime::parse_from_rfc3339(&raw) {
        return Ok(dt.with_timezone(&Utc));
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(&raw, "%Y-%m-%dT%H:%M:%S%.f") {
        return Ok(DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc));
    }
    Err(de::Error::custom(format!(
        "invalid ISO-8601 timestamp: {raw}"
    )))
}

fn mcp_names(names: Option<&[String]>) -> Vec<String> {
    names
        .unwrap_or(&[])
        .iter()
        .filter_map(|name| name.strip_prefix(MCP_ABLATION_PREFIX).map(str::to_string))
        .collect()
}

fn sum_optional_u64(values: impl IntoIterator<Item = Option<u64>>) -> Option<u64> {
    let mut sum: u64 = 0;
    let mut any = false;
    for val in values {
        let Some(v) = val else {
            continue;
        };
        sum += v;
        any = true;
    }
    any.then_some(sum)
}

// ---------------------------------------------------------------------------
// Scoring formulas
// ---------------------------------------------------------------------------

/// Exact binary exponentiation for non-negative integer powers (`exp: usize`).
fn pow_usize(mut base: f64, mut exp: usize) -> f64 {
    let mut acc = 1.0_f64;
    while exp > 0 {
        if exp & 1 == 1 {
            acc *= base;
        }
        exp >>= 1;
        if exp > 0 {
            base *= base;
        }
    }
    acc
}

/// Raw per-attempt success rate over usable attempts (docs/adr/0007).
pub fn success_rate(successes: usize, usable: usize) -> Option<f64> {
    (usable > 0).then(|| successes as f64 / usable as f64)
}

/// Optimistic `pass@k = 1 - (1 - p)^usable` evaluated at the observed rate.
pub fn pass_at_k(successes: usize, usable: usize) -> Option<f64> {
    if usable == 0 {
        None
    } else {
        Some(1.0 - pow_usize(1.0 - successes as f64 / usable as f64, usable))
    }
}

/// Strict `pass^k = p^usable` evaluated at the observed rate.
pub fn pass_hat_k(successes: usize, usable: usize) -> Option<f64> {
    if usable == 0 {
        None
    } else {
        Some(pow_usize(successes as f64 / usable as f64, usable))
    }
}

/// Order skill rows by declared spec order first, followed by remaining observed names sorted.
pub fn rows_in_spec_order(declared: Option<&[String]>, seen: &BTreeSet<String>) -> Vec<String> {
    let decl = declared.unwrap_or(&[]);
    let decl_set: BTreeSet<&str> = decl.iter().map(String::as_str).collect();
    let mut out: Vec<String> = decl.to_vec();
    for name in seen {
        if !decl_set.contains(name.as_str()) {
            out.push(name.clone());
        }
    }
    out
}

// ---------------------------------------------------------------------------
// TokenUsage
// ---------------------------------------------------------------------------

/// Disjoint per-attempt token counts; all optional (docs/adr/0006).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct TokenUsage {
    #[serde(default)]
    pub input_tokens: Option<u64>,
    #[serde(default)]
    pub output_tokens: Option<u64>,
    #[serde(default)]
    pub cache_read_tokens: Option<u64>,
    #[serde(default)]
    pub cache_creation_tokens: Option<u64>,
}

impl TokenUsage {
    /// Sum of reported token fields, or `None` when none are reported.
    pub fn total_tokens(&self) -> Option<u64> {
        sum_optional_u64([
            self.input_tokens,
            self.output_tokens,
            self.cache_read_tokens,
            self.cache_creation_tokens,
        ])
    }

    /// Merge token usage across multiple invocations (e.g. retries).
    pub fn merge<'a>(usages: impl IntoIterator<Item = Option<&'a TokenUsage>>) -> Option<Self> {
        let mut any_row = false;
        let mut input = (0u64, false);
        let mut output = (0u64, false);
        let mut cache_read = (0u64, false);
        let mut cache_creation = (0u64, false);
        for usage in usages {
            let Some(r) = usage else {
                continue;
            };
            any_row = true;
            if let Some(v) = r.input_tokens {
                input.0 += v;
                input.1 = true;
            }
            if let Some(v) = r.output_tokens {
                output.0 += v;
                output.1 = true;
            }
            if let Some(v) = r.cache_read_tokens {
                cache_read.0 += v;
                cache_read.1 = true;
            }
            if let Some(v) = r.cache_creation_tokens {
                cache_creation.0 += v;
                cache_creation.1 = true;
            }
        }
        any_row.then(|| Self {
            input_tokens: input.1.then_some(input.0),
            output_tokens: output.1.then_some(output.0),
            cache_read_tokens: cache_read.1.then_some(cache_read.0),
            cache_creation_tokens: cache_creation.1.then_some(cache_creation.0),
        })
    }
}

impl Serialize for TokenUsage {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        #[derive(Serialize)]
        struct Wire {
            input_tokens: Option<u64>,
            output_tokens: Option<u64>,
            cache_read_tokens: Option<u64>,
            cache_creation_tokens: Option<u64>,
            total_tokens: Option<u64>,
        }
        Wire {
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cache_read_tokens: self.cache_read_tokens,
            cache_creation_tokens: self.cache_creation_tokens,
            total_tokens: self.total_tokens(),
        }
        .serialize(serializer)
    }
}

// ---------------------------------------------------------------------------
// FileSnapshot & SkillSnapshot
// ---------------------------------------------------------------------------

/// Snapshot of a single installed file in a skill directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileSnapshot {
    #[serde(default)]
    pub content: Option<String>,
    pub hash: String,
}

fn default_source_kind() -> String {
    "path".to_string()
}

/// Snapshot of one declared skill's provenance and installed files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillSnapshot {
    #[serde(default)]
    pub name: String,
    pub path: String,
    #[serde(default = "default_source_kind")]
    pub source_kind: String,
    #[serde(default)]
    pub git_repo: Option<String>,
    #[serde(default)]
    pub git_sha: Option<String>,
    #[serde(default)]
    pub files: IndexMap<String, FileSnapshot>,
}

impl SkillSnapshot {
    /// SHA-256 hex digest over sorted `path:hash` lines of all snapshotted files.
    pub fn content_digest(&self) -> String {
        let mut keys: Vec<&str> = self.files.keys().map(String::as_str).collect();
        keys.sort_unstable();
        let joined: String = keys
            .into_iter()
            .map(|k| format!("{k}:{}", self.files[k].hash))
            .collect::<Vec<_>>()
            .join("\n");
        let digest = Sha256::digest(joined.as_bytes());
        hex::encode(digest)
    }
}

// ---------------------------------------------------------------------------
// TranscriptTurn & HookFailure
// ---------------------------------------------------------------------------

/// One persisted conversation turn inside `AttemptRecord.transcript`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TranscriptTurn {
    pub role: String,
    pub content: String,
    #[serde(default)]
    pub tool_name: Option<String>,
    #[serde(default)]
    pub tool_input: Option<serde_json::Map<String, serde_json::Value>>,
    #[serde(default)]
    pub tool_output: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_seconds")]
    pub duration_seconds: Option<f64>,
}

impl TranscriptTurn {
    pub fn validate(&self) -> Result<(), ResultsError> {
        if let Some(d) = self.duration_seconds {
            validate_seconds(d, "duration_seconds").map_err(ResultsError::Validation)?;
        }
        Ok(())
    }
}

/// Diagnostic record for a failed `setup:` or `cleanup:` lifecycle hook.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookFailure {
    pub task_id: String,
    pub attempt: usize,
    pub phase: HookPhase,
    pub exit_code: i32,
    #[serde(default)]
    pub output: String,
}

// ---------------------------------------------------------------------------
// RunMeta
// ---------------------------------------------------------------------------

/// Run-level metadata recorded in a saved results JSON file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunMeta {
    pub spec: String,
    #[serde(
        serialize_with = "serialize_timestamp",
        deserialize_with = "deserialize_timestamp"
    )]
    pub timestamp: DateTime<Utc>,
    #[serde(deserialize_with = "deserialize_k")]
    pub k: usize,
    pub backend: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub effort_source: Option<EffortSource>,
    #[serde(default)]
    pub era: Option<String>,
    #[serde(default)]
    pub ablated: Vec<String>,
    #[serde(default)]
    pub mcp_servers: Option<Vec<String>>,
    #[serde(default)]
    pub user_customizations: bool,
    #[serde(default)]
    pub loaded_user_customizations: Option<Vec<String>>,
    #[serde(default)]
    pub judge_backend: Option<String>,
    #[serde(default)]
    pub judge_model: Option<String>,
    #[serde(default)]
    pub judge_effort: Option<String>,
    #[serde(default)]
    pub judge_prompt_version: Option<String>,
    #[serde(default)]
    pub cli_version: Option<String>,
    #[serde(default)]
    pub judge_cli_version: Option<String>,
    #[serde(default)]
    pub interrupted: bool,
    #[serde(default)]
    pub hook_failures: Vec<HookFailure>,
}

impl RunMeta {
    pub fn ablated_skills(&self) -> Vec<String> {
        self.ablated
            .iter()
            .filter(|val| !val.starts_with(MCP_ABLATION_PREFIX))
            .cloned()
            .collect()
    }

    pub fn ablated_servers(&self) -> Vec<String> {
        mcp_names(Some(&self.ablated))
    }

    pub fn validate(&self) -> Result<(), ResultsError> {
        if self.k < 1 {
            return Err(ResultsError::Validation("k must be >= 1".to_string()));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// AttemptRecord
// ---------------------------------------------------------------------------

/// Persisted record for a single attempt of a task.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct AttemptRecord {
    pub attempt: usize,
    pub output: String,
    #[serde(deserialize_with = "deserialize_seconds")]
    pub duration_seconds: f64,
    pub outcome: Outcome,
    #[serde(default)]
    pub hook_failures: Vec<HookFailure>,
    #[serde(default)]
    pub usage: Option<TokenUsage>,
    #[serde(default)]
    pub transcript: Option<Vec<TranscriptTurn>>,
    #[serde(default)]
    pub cheat_evidence: Vec<String>,
    #[serde(default)]
    pub activated: Option<Vec<String>>,
    #[serde(default)]
    pub activation_passed: Option<bool>,
    #[serde(default)]
    pub builtin_activated: Option<Vec<String>>,
    #[serde(default)]
    pub assert_passed: Option<bool>,
    #[serde(default)]
    pub assert_evidence: Option<String>,
    #[serde(default)]
    pub autorater_passed: Option<bool>,
    #[serde(default)]
    pub autorater_reasoning: Option<String>,
    #[serde(default)]
    pub autorater_script: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_seconds")]
    pub judge_seconds: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_opt_seconds")]
    pub tool_seconds: Option<f64>,
    #[serde(default)]
    pub retries: usize,
}

impl AttemptRecord {
    pub fn activation_scored(&self) -> bool {
        self.outcome.is_activation_usable() && self.activation_passed.is_some()
    }

    pub fn activation_observed(&self) -> bool {
        self.outcome.is_activation_usable() && self.activated.is_some()
    }

    pub fn passed(&self) -> bool {
        self.outcome == Outcome::Pass
    }

    pub fn cheated(&self) -> bool {
        self.outcome == Outcome::Cheat
    }

    pub fn validate(&self) -> Result<(), ResultsError> {
        validate_seconds(self.duration_seconds, "duration_seconds")
            .map_err(ResultsError::Validation)?;
        if let Some(j) = self.judge_seconds {
            validate_seconds(j, "judge_seconds").map_err(ResultsError::Validation)?;
        }
        if let Some(t) = self.tool_seconds {
            validate_seconds(t, "tool_seconds").map_err(ResultsError::Validation)?;
        }
        if let Some(ref turns) = self.transcript {
            for turn in turns {
                turn.validate()?;
            }
        }
        Ok(())
    }
}

impl Serialize for AttemptRecord {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        #[derive(Serialize)]
        struct Wire<'a> {
            attempt: usize,
            output: &'a str,
            duration_seconds: f64,
            outcome: Outcome,
            hook_failures: &'a [HookFailure],
            usage: &'a Option<TokenUsage>,
            transcript: &'a Option<Vec<TranscriptTurn>>,
            cheat_evidence: &'a [String],
            activated: &'a Option<Vec<String>>,
            activation_passed: Option<bool>,
            builtin_activated: &'a Option<Vec<String>>,
            assert_passed: Option<bool>,
            assert_evidence: &'a Option<String>,
            autorater_passed: Option<bool>,
            autorater_reasoning: &'a Option<String>,
            autorater_script: &'a Option<String>,
            judge_seconds: Option<f64>,
            tool_seconds: Option<f64>,
            retries: usize,
            passed: bool,
            cheated: bool,
        }
        Wire {
            attempt: self.attempt,
            output: &self.output,
            duration_seconds: self.duration_seconds,
            outcome: self.outcome,
            hook_failures: &self.hook_failures,
            usage: &self.usage,
            transcript: &self.transcript,
            cheat_evidence: &self.cheat_evidence,
            activated: &self.activated,
            activation_passed: self.activation_passed,
            builtin_activated: &self.builtin_activated,
            assert_passed: self.assert_passed,
            assert_evidence: &self.assert_evidence,
            autorater_passed: self.autorater_passed,
            autorater_reasoning: &self.autorater_reasoning,
            autorater_script: &self.autorater_script,
            judge_seconds: self.judge_seconds,
            tool_seconds: self.tool_seconds,
            retries: self.retries,
            passed: self.passed(),
            cheated: self.cheated(),
        }
        .serialize(serializer)
    }
}

// ---------------------------------------------------------------------------
// PooledCount & OutcomeCounts
// ---------------------------------------------------------------------------

/// Pooled `(successes, usable)` counts alongside the number of contributing tasks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PooledCount {
    pub successes: usize,
    pub usable: usize,
    pub tasks: usize,
}

impl PooledCount {
    pub fn of(pairs: &[(usize, usize)]) -> Self {
        let successes = pairs.iter().map(|(ok, _)| *ok).sum();
        let usable = pairs.iter().map(|(_, tot)| *tot).sum();
        Self {
            successes,
            usable,
            tasks: pairs.len(),
        }
    }

    pub fn rate(&self) -> Option<f64> {
        success_rate(self.successes, self.usable)
    }
}

/// Outcome tallies and scoring views derived from a list of outcomes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OutcomeCounts {
    pub outcomes: Vec<Outcome>,
}

impl OutcomeCounts {
    pub fn new(outcomes: Vec<Outcome>) -> Self {
        Self { outcomes }
    }

    pub fn add(&mut self, outcome: Outcome) {
        self.outcomes.push(outcome);
    }

    pub fn successes(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|&&o| o == Outcome::Pass)
            .count()
    }

    pub fn usable(&self) -> usize {
        self.outcomes.iter().filter(|o| o.is_usable()).count()
    }

    pub fn unusable(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|o| o.is_execution_noise())
            .count()
    }

    pub fn score(&self) -> Option<f64> {
        success_rate(self.successes(), self.usable())
    }

    pub fn pass_at_k(&self) -> Option<f64> {
        pass_at_k(self.successes(), self.usable())
    }

    pub fn pass_hat_k(&self) -> Option<f64> {
        pass_hat_k(self.successes(), self.usable())
    }

    pub fn trigger_only(&self) -> bool {
        let has_not_checked = self.outcomes.contains(&Outcome::NotChecked);
        let has_graded = self
            .outcomes
            .iter()
            .any(|o| matches!(o, Outcome::Pass | Outcome::TaskFail));
        has_not_checked && !has_graded
    }

    pub fn completed(&self) -> usize {
        self.outcomes.len()
    }

    pub fn unchecked(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|&&o| o == Outcome::NotChecked)
            .count()
    }

    pub fn failed(&self) -> usize {
        self.usable() - self.successes()
    }

    pub fn cheated(&self) -> bool {
        self.outcomes.contains(&Outcome::Cheat)
    }
}

// ---------------------------------------------------------------------------
// TaskResult
// ---------------------------------------------------------------------------

/// Per-task results and derived execution / activation metrics.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct TaskResult {
    pub task_id: String,
    pub task_name: String,
    pub attempts: Vec<AttemptRecord>,
    #[serde(default)]
    pub activation_expected: Option<Vec<String>>,
    #[serde(default)]
    pub expect: Option<String>,
    #[serde(default)]
    pub prompt: Option<String>,
}

impl TaskResult {
    pub fn outcomes(&self) -> Vec<Outcome> {
        self.attempts.iter().map(|a| a.outcome).collect()
    }

    pub fn counts(&self) -> OutcomeCounts {
        OutcomeCounts::new(self.outcomes())
    }

    pub fn successes(&self) -> usize {
        self.attempts
            .iter()
            .filter(|a| a.outcome == Outcome::Pass)
            .count()
    }

    pub fn usable(&self) -> usize {
        self.attempts
            .iter()
            .filter(|a| a.outcome.is_usable())
            .count()
    }

    pub fn unusable(&self) -> usize {
        self.attempts
            .iter()
            .filter(|a| a.outcome.is_execution_noise())
            .count()
    }

    pub fn score(&self) -> Option<f64> {
        success_rate(self.successes(), self.usable())
    }

    pub fn pass_at_k(&self) -> Option<f64> {
        pass_at_k(self.successes(), self.usable())
    }

    pub fn pass_hat_k(&self) -> Option<f64> {
        pass_hat_k(self.successes(), self.usable())
    }

    pub fn trigger_only(&self) -> bool {
        self.counts().trigger_only()
    }

    pub fn activation_usable(&self) -> usize {
        self.attempts
            .iter()
            .filter(|a| a.activation_scored())
            .count()
    }

    pub fn activation_successes(&self) -> usize {
        self.attempts
            .iter()
            .filter(|a| a.activation_scored() && a.activation_passed == Some(true))
            .count()
    }

    pub fn activation_score(&self) -> Option<f64> {
        success_rate(self.activation_successes(), self.activation_usable())
    }

    pub fn any_cheat(&self) -> bool {
        self.attempts.iter().any(|a| a.outcome == Outcome::Cheat)
    }

    pub fn aborted(&self, k: usize) -> bool {
        self.attempts.len() < k && self.score().is_none() && !self.trigger_only()
    }

    pub fn usage(&self) -> UsageTotals {
        UsageTotals::from_task_results(std::slice::from_ref(self))
    }

    pub fn validate(&self) -> Result<(), ResultsError> {
        for att in &self.attempts {
            att.validate()?;
        }
        Ok(())
    }
}

impl Serialize for TaskResult {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        #[derive(Serialize)]
        struct Wire<'a> {
            task_id: &'a str,
            task_name: &'a str,
            attempts: &'a [AttemptRecord],
            activation_expected: &'a Option<Vec<String>>,
            expect: &'a Option<String>,
            prompt: &'a Option<String>,
            successes: usize,
            usable: usize,
            unusable: usize,
            score: Option<f64>,
            pass_at_k: Option<f64>,
            pass_hat_k: Option<f64>,
            activation_usable: usize,
            activation_successes: usize,
            activation_score: Option<f64>,
        }
        Wire {
            task_id: &self.task_id,
            task_name: &self.task_name,
            attempts: &self.attempts,
            activation_expected: &self.activation_expected,
            expect: &self.expect,
            prompt: &self.prompt,
            successes: self.successes(),
            usable: self.usable(),
            unusable: self.unusable(),
            score: self.score(),
            pass_at_k: self.pass_at_k(),
            pass_hat_k: self.pass_hat_k(),
            activation_usable: self.activation_usable(),
            activation_successes: self.activation_successes(),
            activation_score: self.activation_score(),
        }
        .serialize(serializer)
    }
}

// ---------------------------------------------------------------------------
// UsageTotals
// ---------------------------------------------------------------------------

/// Derived token, wall-clock, judge-time, tool-time, and retry totals across attempts.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct UsageTotals {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_creation_tokens: u64,
    #[serde(default, deserialize_with = "deserialize_seconds")]
    pub wall_seconds: f64,
    #[serde(default)]
    pub attempts: usize,
    #[serde(default)]
    pub tokens_reported: bool,
    #[serde(default)]
    pub usable_tokens_reported: bool,
    #[serde(default)]
    pub unusable_tokens: u64,
    #[serde(default, deserialize_with = "deserialize_seconds")]
    pub unusable_wall_seconds: f64,
    #[serde(default)]
    pub unusable_attempts: usize,
    #[serde(default, deserialize_with = "deserialize_seconds")]
    pub judge_seconds: f64,
    #[serde(default)]
    pub judged_attempts: usize,
    #[serde(default, deserialize_with = "deserialize_seconds")]
    pub tool_seconds: f64,
    #[serde(default, deserialize_with = "deserialize_seconds")]
    pub unusable_tool_seconds: f64,
    #[serde(default)]
    pub tool_timed_attempts: usize,
    #[serde(default)]
    pub usable_tool_timed_attempts: usize,
    #[serde(default, deserialize_with = "deserialize_seconds")]
    pub tool_timed_wall_seconds: f64,
    #[serde(default)]
    pub retries: usize,
    #[serde(default)]
    pub retried_attempts: usize,
}

impl UsageTotals {
    pub fn prompt_tokens(&self) -> u64 {
        self.input_tokens + self.cache_read_tokens + self.cache_creation_tokens
    }

    pub fn total_tokens(&self) -> u64 {
        self.prompt_tokens() + self.output_tokens
    }

    pub fn usable_attempts(&self) -> usize {
        self.attempts.saturating_sub(self.unusable_attempts)
    }

    pub fn usable_wall_seconds(&self) -> f64 {
        self.wall_seconds - self.unusable_wall_seconds
    }

    pub fn tokens_per_attempt(&self) -> Option<u64> {
        let cnt = self.usable_attempts();
        if !self.usable_tokens_reported || cnt == 0 {
            return None;
        }
        Some(self.total_tokens().saturating_sub(self.unusable_tokens) / cnt as u64)
    }

    pub fn wall_per_attempt(&self) -> Option<f64> {
        let cnt = self.usable_attempts();
        (cnt > 0).then(|| self.usable_wall_seconds() / cnt as f64)
    }

    pub fn judge_per_attempt(&self) -> Option<f64> {
        (self.judged_attempts > 0).then(|| self.judge_seconds / self.judged_attempts as f64)
    }

    pub fn usable_tool_seconds(&self) -> f64 {
        self.tool_seconds - self.unusable_tool_seconds
    }

    pub fn tool_per_attempt(&self) -> Option<f64> {
        (self.usable_tool_timed_attempts > 0)
            .then(|| self.usable_tool_seconds() / self.usable_tool_timed_attempts as f64)
    }

    pub fn tool_share(&self) -> Option<f64> {
        if self.tool_timed_wall_seconds <= 0.0 || self.tool_timed_attempts == 0 {
            return None;
        }
        Some((self.tool_seconds / self.tool_timed_wall_seconds).min(1.0))
    }

    /// Aggregate usage totals from all attempts across `task_results`.
    pub fn from_task_results(task_results: &[TaskResult]) -> Self {
        let mut out = Self::default();
        for task in task_results {
            for att in &task.attempts {
                out.attempts += 1;
                out.wall_seconds += att.duration_seconds;
                out.retries += att.retries;
                if att.retries > 0 {
                    out.retried_attempts += 1;
                }
                if let Some(js) = att.judge_seconds {
                    out.judge_seconds += js;
                    out.judged_attempts += 1;
                }
                let noise = att.outcome.is_execution_noise();
                if noise {
                    out.unusable_attempts += 1;
                    out.unusable_wall_seconds += att.duration_seconds;
                }
                if let Some(ts) = att.tool_seconds {
                    out.tool_seconds += ts;
                    out.tool_timed_attempts += 1;
                    out.tool_timed_wall_seconds += att.duration_seconds;
                    if noise {
                        out.unusable_tool_seconds += ts;
                    } else {
                        out.usable_tool_timed_attempts += 1;
                    }
                }
                if let Some(ref usage) = att.usage {
                    if let Some(tot) = usage.total_tokens() {
                        out.tokens_reported = true;
                        out.usable_tokens_reported |= !noise;
                        if noise {
                            out.unusable_tokens += tot;
                        }
                        out.input_tokens += usage.input_tokens.unwrap_or(0);
                        out.output_tokens += usage.output_tokens.unwrap_or(0);
                        out.cache_read_tokens += usage.cache_read_tokens.unwrap_or(0);
                        out.cache_creation_tokens += usage.cache_creation_tokens.unwrap_or(0);
                    }
                }
            }
        }
        out
    }

    pub fn validate(&self) -> Result<(), ResultsError> {
        for (name, val) in [
            ("wall_seconds", self.wall_seconds),
            ("unusable_wall_seconds", self.unusable_wall_seconds),
            ("judge_seconds", self.judge_seconds),
            ("tool_seconds", self.tool_seconds),
            ("unusable_tool_seconds", self.unusable_tool_seconds),
            ("tool_timed_wall_seconds", self.tool_timed_wall_seconds),
        ] {
            validate_seconds(val, name).map_err(ResultsError::Validation)?;
        }
        Ok(())
    }
}

impl Serialize for UsageTotals {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        #[derive(Serialize)]
        struct Wire {
            input_tokens: u64,
            output_tokens: u64,
            cache_read_tokens: u64,
            cache_creation_tokens: u64,
            wall_seconds: f64,
            attempts: usize,
            tokens_reported: bool,
            usable_tokens_reported: bool,
            unusable_tokens: u64,
            unusable_wall_seconds: f64,
            unusable_attempts: usize,
            judge_seconds: f64,
            judged_attempts: usize,
            tool_seconds: f64,
            unusable_tool_seconds: f64,
            tool_timed_attempts: usize,
            usable_tool_timed_attempts: usize,
            tool_timed_wall_seconds: f64,
            retries: usize,
            retried_attempts: usize,
            total_tokens: u64,
            prompt_tokens: u64,
            usable_attempts: usize,
            usable_wall_seconds: f64,
            tokens_per_attempt: Option<u64>,
            wall_per_attempt: Option<f64>,
            judge_per_attempt: Option<f64>,
            usable_tool_seconds: f64,
            tool_per_attempt: Option<f64>,
            tool_share: Option<f64>,
        }
        Wire {
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cache_read_tokens: self.cache_read_tokens,
            cache_creation_tokens: self.cache_creation_tokens,
            wall_seconds: self.wall_seconds,
            attempts: self.attempts,
            tokens_reported: self.tokens_reported,
            usable_tokens_reported: self.usable_tokens_reported,
            unusable_tokens: self.unusable_tokens,
            unusable_wall_seconds: self.unusable_wall_seconds,
            unusable_attempts: self.unusable_attempts,
            judge_seconds: self.judge_seconds,
            judged_attempts: self.judged_attempts,
            tool_seconds: self.tool_seconds,
            unusable_tool_seconds: self.unusable_tool_seconds,
            tool_timed_attempts: self.tool_timed_attempts,
            usable_tool_timed_attempts: self.usable_tool_timed_attempts,
            tool_timed_wall_seconds: self.tool_timed_wall_seconds,
            retries: self.retries,
            retried_attempts: self.retried_attempts,
            total_tokens: self.total_tokens(),
            prompt_tokens: self.prompt_tokens(),
            usable_attempts: self.usable_attempts(),
            usable_wall_seconds: self.usable_wall_seconds(),
            tokens_per_attempt: self.tokens_per_attempt(),
            wall_per_attempt: self.wall_per_attempt(),
            judge_per_attempt: self.judge_per_attempt(),
            usable_tool_seconds: self.usable_tool_seconds(),
            tool_per_attempt: self.tool_per_attempt(),
            tool_share: self.tool_share(),
        }
        .serialize(serializer)
    }
}

// ---------------------------------------------------------------------------
// TaskScore, SkillActivationStats, AggregateScore
// ---------------------------------------------------------------------------

/// Per-task summary row in `AggregateScore.per_task`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskScore {
    pub task_id: String,
    pub task_name: String,
    pub k: usize,
    pub successes: usize,
    #[serde(deserialize_with = "deserialize_opt_fraction")]
    pub score: Option<f64>,
}

impl TaskScore {
    pub fn validate(&self) -> Result<(), ResultsError> {
        if let Some(s) = self.score {
            validate_fraction(s, "score").map_err(ResultsError::Validation)?;
        }
        Ok(())
    }
}

/// Per-skill recall, precision, and over-firing stats across asserted activation attempts.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SkillActivationStats {
    pub skill: String,
    #[serde(default)]
    pub total: usize,
    pub expected: usize,
    pub fired: usize,
    pub hits: usize,
}

impl SkillActivationStats {
    pub fn recall(&self) -> Option<f64> {
        success_rate(self.hits, self.expected)
    }

    pub fn precision(&self) -> Option<f64> {
        success_rate(self.hits, self.fired)
    }

    pub fn opportunities(&self) -> usize {
        self.total.saturating_sub(self.expected)
    }

    pub fn unwanted(&self) -> i64 {
        (self.fired as i64) - (self.hits as i64)
    }

    pub fn unwanted_rate(&self) -> Option<f64> {
        let opp = self.opportunities();
        (opp > 0).then(|| self.unwanted() as f64 / opp as f64)
    }
}

impl Serialize for SkillActivationStats {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        #[derive(Serialize)]
        struct Wire<'a> {
            skill: &'a str,
            total: usize,
            expected: usize,
            fired: usize,
            hits: usize,
            recall: Option<f64>,
            precision: Option<f64>,
            opportunities: usize,
            unwanted: i64,
            unwanted_rate: Option<f64>,
        }
        Wire {
            skill: &self.skill,
            total: self.total,
            expected: self.expected,
            fired: self.fired,
            hits: self.hits,
            recall: self.recall(),
            precision: self.precision(),
            opportunities: self.opportunities(),
            unwanted: self.unwanted(),
            unwanted_rate: self.unwanted_rate(),
        }
        .serialize(serializer)
    }
}

/// Run-level execution and activation scoreboards (docs/adr/0007, docs/adr/0014).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AggregateScore {
    pub avg_score: f64,
    pub scored_tasks: usize,
    pub per_task: Vec<TaskScore>,
    pub avg_activation_score: Option<f64>,
    pub activation_tasks: usize,
    pub activation_asserted: usize,
    pub activation_per_skill: Vec<SkillActivationStats>,
}

#[derive(Deserialize)]
struct RawAggregateScore {
    #[serde(deserialize_with = "deserialize_fraction")]
    avg_score: f64,
    #[serde(default, deserialize_with = "deserialize_present_usize")]
    scored_tasks: Option<usize>,
    per_task: Vec<TaskScore>,
    #[serde(default, deserialize_with = "deserialize_opt_fraction")]
    avg_activation_score: Option<f64>,
    #[serde(default)]
    activation_tasks: usize,
    #[serde(default)]
    activation_asserted: usize,
    #[serde(default)]
    activation_per_skill: Vec<SkillActivationStats>,
}

impl<'de> Deserialize<'de> for AggregateScore {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = RawAggregateScore::deserialize(deserializer)?;
        let scored_tasks = raw
            .scored_tasks
            .unwrap_or_else(|| raw.per_task.iter().filter(|t| t.score.is_some()).count());
        Ok(Self {
            avg_score: raw.avg_score,
            scored_tasks,
            per_task: raw.per_task,
            avg_activation_score: raw.avg_activation_score,
            activation_tasks: raw.activation_tasks,
            activation_asserted: raw.activation_asserted,
            activation_per_skill: raw.activation_per_skill,
        })
    }
}

impl AggregateScore {
    /// Build execution and activation scoreboards from task results.
    pub fn from_task_results(
        task_results: &[TaskResult],
        k: usize,
        declared: Option<&[String]>,
    ) -> Self {
        let per_task: Vec<TaskScore> = task_results
            .iter()
            .map(|row| TaskScore {
                task_id: row.task_id.clone(),
                task_name: row.task_name.clone(),
                k,
                successes: row.successes(),
                score: row.score(),
            })
            .collect();

        let scored: Vec<f64> = per_task.iter().filter_map(|row| row.score).collect();
        let act: Vec<f64> = task_results
            .iter()
            .filter_map(|row| row.activation_score())
            .collect();
        let asserted: Vec<&TaskResult> = task_results
            .iter()
            .filter(|row| row.activation_expected.is_some())
            .collect();

        let mut pairs: Vec<(BTreeSet<&str>, BTreeSet<&str>)> = Vec::new();
        for row in &asserted {
            let wanted: BTreeSet<&str> = row
                .activation_expected
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .map(String::as_str)
                .collect();
            for att in &row.attempts {
                if att.activation_scored() {
                    let seen: BTreeSet<&str> = att
                        .activated
                        .as_deref()
                        .unwrap_or(&[])
                        .iter()
                        .map(String::as_str)
                        .collect();
                    pairs.push((wanted.clone(), seen));
                }
            }
        }

        let mut expected: BTreeMap<String, usize> = BTreeMap::new();
        let mut fired: BTreeMap<String, usize> = BTreeMap::new();
        let mut hits: BTreeMap<String, usize> = BTreeMap::new();
        let mut all_seen: BTreeSet<String> = BTreeSet::new();
        for (wanted, seen) in &pairs {
            for &name in wanted {
                *expected.entry(name.to_string()).or_insert(0) += 1;
                all_seen.insert(name.to_string());
            }
            for &name in seen {
                *fired.entry(name.to_string()).or_insert(0) += 1;
                all_seen.insert(name.to_string());
            }
            for &name in wanted.intersection(seen) {
                *hits.entry(name.to_string()).or_insert(0) += 1;
            }
        }

        let total_pairs = pairs.len();
        let activation_per_skill: Vec<SkillActivationStats> =
            rows_in_spec_order(declared, &all_seen)
                .into_iter()
                .map(|name| SkillActivationStats {
                    total: total_pairs,
                    expected: expected.get(&name).copied().unwrap_or(0),
                    fired: fired.get(&name).copied().unwrap_or(0),
                    hits: hits.get(&name).copied().unwrap_or(0),
                    skill: name,
                })
                .collect();

        let avg_score = if scored.is_empty() {
            0.0
        } else {
            scored.iter().sum::<f64>() / scored.len() as f64
        };
        let avg_activation_score = if act.is_empty() {
            None
        } else {
            Some(act.iter().sum::<f64>() / act.len() as f64)
        };

        Self {
            avg_score,
            scored_tasks: scored.len(),
            per_task,
            avg_activation_score,
            activation_tasks: act.len(),
            activation_asserted: asserted.len(),
            activation_per_skill,
        }
    }

    pub fn measured(&self) -> bool {
        self.scored_tasks > 0
    }

    pub fn validate(&self) -> Result<(), ResultsError> {
        validate_fraction(self.avg_score, "avg_score").map_err(ResultsError::Validation)?;
        if let Some(a) = self.avg_activation_score {
            validate_fraction(a, "avg_activation_score").map_err(ResultsError::Validation)?;
        }
        for row in &self.per_task {
            row.validate()?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// ObservedActivation, McpUsage, ToolUsage
// ---------------------------------------------------------------------------

/// Unasserted activation counts per skill (docs/adr/0015).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedActivation {
    pub skill: String,
    pub fired: usize,
    pub observed: usize,
}

impl ObservedActivation {
    fn tally(
        tasks: &[TaskResult],
        picker: fn(&AttemptRecord) -> Option<&[String]>,
    ) -> (BTreeMap<String, usize>, usize) {
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        let mut obs = 0;
        for task in tasks {
            for att in &task.attempts {
                if !att.outcome.is_activation_usable() {
                    continue;
                }
                if let Some(names) = picker(att) {
                    obs += 1;
                    for name in names {
                        *counts.entry(name.clone()).or_insert(0) += 1;
                    }
                }
            }
        }
        (counts, obs)
    }

    pub fn from_task_results(tasks: &[TaskResult], declared: Option<&[String]>) -> Vec<Self> {
        let (fired, observed) = Self::tally(tasks, |att| att.activated.as_deref());
        let seen: BTreeSet<String> = fired.keys().cloned().collect();
        rows_in_spec_order(declared, &seen)
            .into_iter()
            .map(|skill| Self {
                fired: fired.get(&skill).copied().unwrap_or(0),
                observed,
                skill,
            })
            .collect()
    }

    pub fn builtin_from_task_results(tasks: &[TaskResult]) -> Vec<Self> {
        let (fired, observed) = Self::tally(tasks, |att| att.builtin_activated.as_deref());
        let mut rows: Vec<Self> = fired
            .into_iter()
            .map(|(skill, count)| Self {
                skill,
                fired: count,
                observed,
            })
            .collect();
        rows.sort_by(|a, b| b.fired.cmp(&a.fired).then_with(|| a.skill.cmp(&b.skill)));
        rows
    }
}

/// Per-MCP-server call counts and per-call summed duration across activation-usable attempts.
#[derive(Debug, Clone, PartialEq)]
pub struct McpUsage {
    pub server: String,
    pub declared: bool,
    pub used: usize,
    pub observed: usize,
    pub calls: usize,
    pub tool_seconds: Option<f64>,
}

impl McpUsage {
    pub fn from_run_results(results: &RunResults) -> Vec<Self> {
        let decl = results.run.mcp_servers.as_deref().unwrap_or(&[]);
        let decl_set: BTreeSet<&str> = decl.iter().map(String::as_str).collect();
        let user = mcp_names(results.run.loaded_user_customizations.as_deref());

        let mut servers_set: IndexSet<String> = IndexSet::new();
        for s in decl {
            servers_set.insert(s.clone());
        }
        for s in user {
            servers_set.insert(s);
        }
        let servers: Vec<String> = servers_set.into_iter().collect();

        let mut used: BTreeMap<String, usize> = BTreeMap::new();
        let mut calls: BTreeMap<String, usize> = BTreeMap::new();
        let mut secs: BTreeMap<String, f64> = BTreeMap::new();
        let mut obs = 0;

        for task in &results.task_results {
            for att in &task.attempts {
                let Some(ref transcript) = att.transcript else {
                    continue;
                };
                if !att.outcome.is_activation_usable() {
                    continue;
                }
                obs += 1;
                let mut seen: BTreeSet<String> = BTreeSet::new();
                for turn in transcript {
                    if turn.role != "tool_use" {
                        continue;
                    }
                    let Some(ref tool) = turn.tool_name else {
                        continue;
                    };
                    if let Some(srv) = mcp_server_of(tool, &servers, &results.run.backend) {
                        let srv_owned = srv.to_string();
                        *calls.entry(srv_owned.clone()).or_insert(0) += 1;
                        seen.insert(srv_owned.clone());
                        if let Some(dur) = turn.duration_seconds {
                            *secs.entry(srv_owned).or_insert(0.0) += dur;
                        }
                    }
                }
                for srv in seen {
                    *used.entry(srv).or_insert(0) += 1;
                }
            }
        }

        servers
            .into_iter()
            .map(|server| {
                let is_decl = decl_set.contains(server.as_str());
                let used_cnt = used.get(&server).copied().unwrap_or(0);
                let calls_cnt = calls.get(&server).copied().unwrap_or(0);
                let tool_secs = secs.get(&server).copied();
                Self {
                    server,
                    declared: is_decl,
                    used: used_cnt,
                    observed: obs,
                    calls: calls_cnt,
                    tool_seconds: tool_secs,
                }
            })
            .collect()
    }
}

/// Per-tool call sums across all transcripts, including timeouts (docs/adr/0050).
#[derive(Debug, Clone, PartialEq)]
pub struct ToolUsage {
    pub tool: String,
    pub calls: usize,
    pub timed_calls: usize,
    pub total_seconds: f64,
}

impl ToolUsage {
    pub fn avg_seconds(&self) -> Option<f64> {
        (self.timed_calls > 0).then(|| self.total_seconds / self.timed_calls as f64)
    }

    pub fn from_run_results(results: &RunResults) -> Vec<Self> {
        let mut calls: BTreeMap<String, usize> = BTreeMap::new();
        let mut timed: BTreeMap<String, usize> = BTreeMap::new();
        let mut totals: BTreeMap<String, f64> = BTreeMap::new();

        for task in &results.task_results {
            for att in &task.attempts {
                let Some(ref transcript) = att.transcript else {
                    continue;
                };
                for turn in transcript {
                    if turn.role != "tool_use" {
                        continue;
                    }
                    let Some(ref name) = turn.tool_name else {
                        continue;
                    };
                    if name.is_empty() {
                        continue;
                    }
                    *calls.entry(name.clone()).or_insert(0) += 1;
                    if let Some(dur) = turn.duration_seconds {
                        *timed.entry(name.clone()).or_insert(0) += 1;
                        *totals.entry(name.clone()).or_insert(0.0) += dur;
                    }
                }
            }
        }

        let mut rows: Vec<Self> = timed
            .into_iter()
            .map(|(tool, timed_calls)| {
                let total_calls = calls.get(&tool).copied().unwrap_or(0);
                let total_seconds = totals.get(&tool).copied().unwrap_or(0.0);
                Self {
                    tool,
                    calls: total_calls,
                    timed_calls,
                    total_seconds,
                }
            })
            .collect();
        rows.sort_by(|a, b| {
            b.total_seconds
                .total_cmp(&a.total_seconds)
                .then_with(|| a.tool.cmp(&b.tool))
        });
        rows
    }
}

// ---------------------------------------------------------------------------
// RunResults
// ---------------------------------------------------------------------------

/// Top-level saved evaluation run payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunResults {
    pub run: RunMeta,
    #[serde(default)]
    pub skill_snapshots: Vec<SkillSnapshot>,
    pub task_results: Vec<TaskResult>,
    pub aggregate: AggregateScore,
}

impl RunResults {
    pub fn usage(&self) -> UsageTotals {
        UsageTotals::from_task_results(&self.task_results)
    }

    pub fn trigger_only(&self) -> bool {
        !self.task_results.is_empty() && self.task_results.iter().all(TaskResult::trigger_only)
    }

    pub fn pooled_success(&self) -> PooledCount {
        let pairs: Vec<(usize, usize)> = self
            .task_results
            .iter()
            .filter(|row| row.score().is_some())
            .map(|row| (row.successes(), row.usable()))
            .collect();
        PooledCount::of(&pairs)
    }

    pub fn pooled_activation(&self) -> PooledCount {
        let pairs: Vec<(usize, usize)> = self
            .task_results
            .iter()
            .filter(|row| row.activation_score().is_some())
            .map(|row| (row.activation_successes(), row.activation_usable()))
            .collect();
        PooledCount::of(&pairs)
    }

    pub fn noise_counts(&self) -> BTreeMap<Outcome, usize> {
        let mut counts: BTreeMap<Outcome, usize> = BTreeMap::new();
        for task in &self.task_results {
            for att in &task.attempts {
                if att.outcome.is_execution_noise() {
                    *counts.entry(att.outcome).or_insert(0) += 1;
                }
            }
        }
        counts
    }

    pub fn validate(&self) -> Result<(), ResultsError> {
        self.run.validate()?;
        for task in &self.task_results {
            task.validate()?;
        }
        self.aggregate.validate()?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// TaskComparison, SkillDriftRecord, RunComparison
// ---------------------------------------------------------------------------

/// Side-by-side comparison of one matched task across two runs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskComparison {
    pub task_name: String,
    #[serde(deserialize_with = "deserialize_opt_finite")]
    pub a_score: Option<f64>,
    #[serde(deserialize_with = "deserialize_opt_finite")]
    pub b_score: Option<f64>,
    #[serde(deserialize_with = "deserialize_opt_finite")]
    pub delta: Option<f64>,
    pub regression: bool,
    pub a_outcomes: Vec<Outcome>,
    pub b_outcomes: Vec<Outcome>,
    #[serde(default, deserialize_with = "deserialize_opt_finite")]
    pub a_activation: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_opt_finite")]
    pub b_activation: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_opt_finite")]
    pub activation_delta: Option<f64>,
    #[serde(default)]
    pub activation_regression: bool,
}

impl TaskComparison {
    pub fn a_counts(&self) -> OutcomeCounts {
        OutcomeCounts::new(self.a_outcomes.clone())
    }

    pub fn b_counts(&self) -> OutcomeCounts {
        OutcomeCounts::new(self.b_outcomes.clone())
    }

    pub fn probe(&self) -> bool {
        self.a_counts().trigger_only() && self.b_counts().trigger_only()
    }
}

/// Neighbourhood member whose text differs between runs (docs/CONTEXT.md → Skill drift).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillDriftRecord {
    pub name: String,
    pub source_kind: String,
    pub a_ref: String,
    pub b_ref: String,
}

impl SkillDriftRecord {
    pub fn message(&self) -> String {
        let ref_pair = format!("{} → {}", self.a_ref, self.b_ref);
        let detail = if self.source_kind == "git" {
            format!("git source, {ref_pair}; pin `ref:` to hold it fixed")
        } else {
            format!("path, {ref_pair}")
        };
        format!("{} changed between runs — {detail}", self.name)
    }
}

/// Complete diff between two saved runs (`caliper compare`).
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct RunComparison {
    pub a: RunMeta,
    pub b: RunMeta,
    #[serde(default)]
    pub a_label: Option<String>,
    #[serde(default)]
    pub b_label: Option<String>,
    #[serde(default)]
    pub a_skills: Vec<String>,
    #[serde(default)]
    pub b_skills: Vec<String>,
    pub matched: Vec<TaskComparison>,
    pub unmatched_a: Vec<String>,
    pub unmatched_b: Vec<String>,
    pub k_mismatch: bool,
    pub spec_mismatch: bool,
    #[serde(default)]
    pub neighbourhood_mismatch: bool,
    #[serde(default)]
    pub mcp_mismatch: bool,
    #[serde(default)]
    pub user_customizations_mismatch: bool,
    #[serde(default)]
    pub cross_backend_user_customizations: bool,
    #[serde(default)]
    pub judge_mismatch: bool,
    #[serde(default)]
    pub unknown_model: bool,
    #[serde(default)]
    pub skill_drift: Vec<SkillDriftRecord>,
    pub warnings: Vec<String>,
    pub a_usage: UsageTotals,
    pub b_usage: UsageTotals,
}

impl RunComparison {
    pub fn comparable(&self) -> Vec<&TaskComparison> {
        self.matched
            .iter()
            .filter(|tc| tc.a_score.is_some() && tc.b_score.is_some())
            .collect()
    }

    pub fn activation_comparable(&self) -> Vec<&TaskComparison> {
        self.matched
            .iter()
            .filter(|tc| tc.a_activation.is_some() && tc.b_activation.is_some())
            .collect()
    }

    fn avg_by(
        items: &[&TaskComparison],
        f: impl Fn(&TaskComparison) -> Option<f64>,
    ) -> Option<f64> {
        if items.is_empty() {
            return None;
        }
        let sum: f64 = items.iter().filter_map(|tc| f(tc)).sum();
        Some(sum / items.len() as f64)
    }

    pub fn a_matched_avg(&self) -> f64 {
        Self::avg_by(&self.comparable(), |tc| tc.a_score).unwrap_or(0.0)
    }

    pub fn b_matched_avg(&self) -> f64 {
        Self::avg_by(&self.comparable(), |tc| tc.b_score).unwrap_or(0.0)
    }

    pub fn aggregate_delta(&self) -> f64 {
        self.b_matched_avg() - self.a_matched_avg()
    }

    pub fn a_pooled(&self) -> PooledCount {
        let pairs: Vec<(usize, usize)> = self
            .comparable()
            .into_iter()
            .map(|tc| {
                let c = tc.a_counts();
                (c.successes(), c.usable())
            })
            .collect();
        PooledCount::of(&pairs)
    }

    pub fn b_pooled(&self) -> PooledCount {
        let pairs: Vec<(usize, usize)> = self
            .comparable()
            .into_iter()
            .map(|tc| {
                let c = tc.b_counts();
                (c.successes(), c.usable())
            })
            .collect();
        PooledCount::of(&pairs)
    }

    pub fn a_matched_activation_avg(&self) -> Option<f64> {
        Self::avg_by(&self.activation_comparable(), |tc| tc.a_activation)
    }

    pub fn b_matched_activation_avg(&self) -> Option<f64> {
        Self::avg_by(&self.activation_comparable(), |tc| tc.b_activation)
    }

    pub fn aggregate_activation_delta(&self) -> Option<f64> {
        match (
            self.a_matched_activation_avg(),
            self.b_matched_activation_avg(),
        ) {
            (Some(a), Some(b)) => Some(b - a),
            _ => None,
        }
    }

    pub fn regressions(&self) -> Vec<String> {
        self.matched
            .iter()
            .filter(|tc| tc.regression)
            .map(|tc| tc.task_name.clone())
            .collect()
    }

    pub fn has_regression(&self) -> bool {
        self.matched.iter().any(|tc| tc.regression)
    }

    pub fn activation_regressions(&self) -> Vec<String> {
        self.matched
            .iter()
            .filter(|tc| tc.activation_regression)
            .map(|tc| tc.task_name.clone())
            .collect()
    }

    pub fn has_activation_regression(&self) -> bool {
        self.matched.iter().any(|tc| tc.activation_regression)
    }

    pub fn unmeasured(&self) -> Vec<String> {
        self.matched
            .iter()
            .filter(|tc| !tc.probe() && (tc.a_score.is_none() || tc.b_score.is_none()))
            .map(|tc| tc.task_name.clone())
            .collect()
    }

    pub fn token_delta(&self) -> i64 {
        (self.b_usage.total_tokens() as i64) - (self.a_usage.total_tokens() as i64)
    }

    pub fn wall_delta(&self) -> f64 {
        self.b_usage.wall_seconds - self.a_usage.wall_seconds
    }

    /// Cost delta only; `None` unless both sides timed, never a regression (docs/adr/0050).
    pub fn tool_delta(&self) -> Option<f64> {
        if self.a_usage.tool_timed_attempts == 0 || self.b_usage.tool_timed_attempts == 0 {
            return None;
        }
        Some(self.b_usage.tool_seconds - self.a_usage.tool_seconds)
    }
}

impl Serialize for RunComparison {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        #[derive(Serialize)]
        struct Wire<'a> {
            a: &'a RunMeta,
            b: &'a RunMeta,
            a_label: &'a Option<String>,
            b_label: &'a Option<String>,
            a_skills: &'a [String],
            b_skills: &'a [String],
            matched: &'a [TaskComparison],
            unmatched_a: &'a [String],
            unmatched_b: &'a [String],
            k_mismatch: bool,
            spec_mismatch: bool,
            neighbourhood_mismatch: bool,
            mcp_mismatch: bool,
            user_customizations_mismatch: bool,
            cross_backend_user_customizations: bool,
            judge_mismatch: bool,
            unknown_model: bool,
            skill_drift: &'a [SkillDriftRecord],
            warnings: &'a [String],
            a_usage: &'a UsageTotals,
            b_usage: &'a UsageTotals,
            a_matched_avg: f64,
            b_matched_avg: f64,
            aggregate_delta: f64,
            a_matched_activation_avg: Option<f64>,
            b_matched_activation_avg: Option<f64>,
            aggregate_activation_delta: Option<f64>,
            regressions: Vec<String>,
            has_regression: bool,
            activation_regressions: Vec<String>,
            has_activation_regression: bool,
            unmeasured: Vec<String>,
            token_delta: i64,
            wall_delta: f64,
            tool_delta: Option<f64>,
        }
        Wire {
            a: &self.a,
            b: &self.b,
            a_label: &self.a_label,
            b_label: &self.b_label,
            a_skills: &self.a_skills,
            b_skills: &self.b_skills,
            matched: &self.matched,
            unmatched_a: &self.unmatched_a,
            unmatched_b: &self.unmatched_b,
            k_mismatch: self.k_mismatch,
            spec_mismatch: self.spec_mismatch,
            neighbourhood_mismatch: self.neighbourhood_mismatch,
            mcp_mismatch: self.mcp_mismatch,
            user_customizations_mismatch: self.user_customizations_mismatch,
            cross_backend_user_customizations: self.cross_backend_user_customizations,
            judge_mismatch: self.judge_mismatch,
            unknown_model: self.unknown_model,
            skill_drift: &self.skill_drift,
            warnings: &self.warnings,
            a_usage: &self.a_usage,
            b_usage: &self.b_usage,
            a_matched_avg: self.a_matched_avg(),
            b_matched_avg: self.b_matched_avg(),
            aggregate_delta: self.aggregate_delta(),
            a_matched_activation_avg: self.a_matched_activation_avg(),
            b_matched_activation_avg: self.b_matched_activation_avg(),
            aggregate_activation_delta: self.aggregate_activation_delta(),
            regressions: self.regressions(),
            has_regression: self.has_regression(),
            activation_regressions: self.activation_regressions(),
            has_activation_regression: self.has_activation_regression(),
            unmeasured: self.unmeasured(),
            token_delta: self.token_delta(),
            wall_delta: self.wall_delta(),
            tool_delta: self.tool_delta(),
        }
        .serialize(serializer)
    }
}
