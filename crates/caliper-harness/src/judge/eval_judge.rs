//! Default evaluation judge: static `assert:` scripts and LLM autorater over `run_prompt`.

use std::fs;
use std::io;
use std::sync::OnceLock;
use std::time::Instant;

use caliper_core::{
    assert_script_path, json_dict, ConversationTurn, JudgeResult, PlantedShellCall, PlantedTurn,
    TaskSpec, TranscriptTurn, DEFAULT_BACKEND,
};
use caliper_domain::attempt::AttemptWorkdirLike;
use caliper_runtime::{AttemptWorkdir, StepCancelled};
use serde::Serialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::backends::get_harness;
use crate::base::{HarnessBackend, HarnessError};
use crate::judge::base::{Judge, WorkdirAdapter, PYTHON_UNAVAILABLE_PREFIX, STEP_CANCELLED_PREFIX};
use crate::path_util::{tail_chars, truncate_chars};

const SYSTEM_PROMPT: &str = concat!(
    "You are an evaluation judge for an AI assistant. You will be shown the user's ",
    "request, the transcript of the assistant's attempt at it, and an expectation ",
    "describing what success looks like.\n\n",
    "You have two response modes:\n\n",
    "1. **Direct verdict** — if you can tell from the transcript alone whether the ",
    "expectation was met, respond with:\n",
    "   {\"mode\": \"verdict\", \"passed\": true|false, \"reasoning\": \"<one or two sentences>\"}\n\n",
    "2. **Assertion script** — if verifiable facts (files exist, output matches a ",
    "pattern, a value equals something) would make your judgment more reliable, write ",
    "a Python script that asserts those facts and respond with:\n",
    "   {\"mode\": \"script\", \"code\": \"<python script>\", \"reasoning\": \"<why you chose this>\"}\n\n",
    "The script must use `assert` statements. `assert` failure = task failed. ",
    "The script runs with no extra imports beyond the standard library, in the ",
    "directory the assistant worked in, so relative paths name the files it wrote.\n\n",
    "Respond with valid JSON only — no markdown fences, no extra text.\n",
);

/// SHA-256 fingerprint (first 12 hex chars) of the autorater prompt template and formatting.
///
/// Matches Python `caliper.judge.eval_judge.JUDGE_PROMPT_VERSION` byte-for-byte.
pub const JUDGE_PROMPT_VERSION: &str = "4512b58f1c54";

/// Common read-only view over [`ConversationTurn`] and [`TranscriptTurn`] for prompt rendering.
pub trait TurnLike {
    fn role(&self) -> &str;
    fn content(&self) -> &str;
    fn tool_name(&self) -> Option<&str>;
    fn tool_input(&self) -> Option<&Map<String, Value>>;
    fn tool_output(&self) -> Option<&str>;
}

impl TurnLike for ConversationTurn {
    fn role(&self) -> &str {
        &self.role
    }
    fn content(&self) -> &str {
        &self.content
    }
    fn tool_name(&self) -> Option<&str> {
        self.tool_name.as_deref()
    }
    fn tool_input(&self) -> Option<&Map<String, Value>> {
        self.tool_input.as_ref()
    }
    fn tool_output(&self) -> Option<&str> {
        self.tool_output.as_deref()
    }
}

impl TurnLike for TranscriptTurn {
    fn role(&self) -> &str {
        &self.role
    }
    fn content(&self) -> &str {
        &self.content
    }
    fn tool_name(&self) -> Option<&str> {
        self.tool_name.as_deref()
    }
    fn tool_input(&self) -> Option<&Map<String, Value>> {
        self.tool_input.as_ref()
    }
    fn tool_output(&self) -> Option<&str> {
        self.tool_output.as_deref()
    }
}

/// JSON formatter matching Python `json.dumps(..., ensure_ascii=False)` spacing (`", "` and `": "`).
struct PythonJsonFormatter;

impl serde_json::ser::Formatter for PythonJsonFormatter {
    fn begin_array_value<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }

    fn begin_object_key<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }

    fn begin_object_value<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        writer.write_all(b": ")
    }
}

fn python_json_dumps(map: &Map<String, Value>) -> String {
    let mut buf = Vec::new();
    let mut ser = serde_json::Serializer::with_formatter(&mut buf, PythonJsonFormatter);
    if map.serialize(&mut ser).is_ok() {
        String::from_utf8(buf).unwrap_or_default()
    } else {
        String::new()
    }
}

fn format_transcript<T: TurnLike>(turns: &[T]) -> String {
    let mut lines: Vec<String> = Vec::new();
    for turn in turns {
        match turn.role() {
            "assistant" => lines.push(format!("[assistant] {}", turn.content())),
            "tool_use" => {
                let inp = match turn.tool_input().filter(|m| !m.is_empty()) {
                    Some(m) => python_json_dumps(m),
                    None => String::new(),
                };
                let name = turn.tool_name().unwrap_or("None");
                lines.push(format!("[tool_use: {name}] {inp}"));
            }
            "tool_result" => {
                let out = truncate_chars(turn.tool_output().unwrap_or(""), 2000);
                lines.push(format!("[tool_result] {out}"));
            }
            _ => {}
        }
    }
    if lines.is_empty() {
        "(empty transcript)".to_string()
    } else {
        lines.join("\n")
    }
}

/// Render the autorater prompt so saved runs can rebuild it identically (docs/adr/0036).
pub fn render_judge_prompt<T: TurnLike>(
    expect: &str,
    request: &str,
    transcript: &[T],
    history: Option<&[PlantedTurn]>,
) -> String {
    let prior = match history {
        Some(turns) if !turns.is_empty() => {
            let mut out: Vec<String> = Vec::new();
            for turn in turns {
                if let Some(ref user_text) = turn.user {
                    out.push(format!("[user] {user_text}"));
                    continue;
                }
                if let Some(ref asst_text) = turn.assistant {
                    if !asst_text.is_empty() {
                        out.push(format!("[assistant] {asst_text}"));
                    }
                }
                for call in &turn.shell {
                    out.push(format!("[tool_use: shell] {}", call.run));
                    out.push(format!(
                        "[tool_result] {}",
                        truncate_chars(&call.output, 2000)
                    ));
                }
            }
            format!(
                "\n<prior_context>\nEarlier turns of this conversation, written by the \
                 eval author, not the agent's. Use them as context; grade only the \
                 transcript below.\n{}\n</prior_context>\n",
                out.join("\n")
            )
        }
        _ => String::new(),
    };

    format!(
        "{SYSTEM_PROMPT}\n\n<expectation>\n{expect}\n</expectation>\n{prior}\n\
         <request>\n{request}\n</request>\n\n\
         <transcript>\n{}\n</transcript>\n\n\
         Evaluate the transcript. Respond with JSON.\n",
        format_transcript(transcript)
    )
}

/// Compute the 12-hex-char SHA-256 prompt version fingerprint dynamically.
pub fn compute_prompt_version() -> String {
    let mut path_input = Map::new();
    path_input.insert("path".to_string(), Value::String("é".to_string()));
    let big_x = "x".repeat(100_000);

    let probe = vec![
        TranscriptTurn {
            role: "user".to_string(),
            content: "question".to_string(),
            tool_name: None,
            tool_input: None,
            tool_output: None,
            duration_seconds: None,
        },
        TranscriptTurn {
            role: "assistant".to_string(),
            content: "answer".to_string(),
            tool_name: None,
            tool_input: None,
            tool_output: None,
            duration_seconds: None,
        },
        TranscriptTurn {
            role: "tool_use".to_string(),
            content: String::new(),
            tool_name: Some("Write".to_string()),
            tool_input: Some(path_input),
            tool_output: None,
            duration_seconds: None,
        },
        TranscriptTurn {
            role: "tool_result".to_string(),
            content: String::new(),
            tool_name: None,
            tool_input: None,
            tool_output: Some(big_x.clone()),
            duration_seconds: None,
        },
        TranscriptTurn {
            role: "tool_result".to_string(),
            content: String::new(),
            tool_name: None,
            tool_input: None,
            tool_output: None,
            duration_seconds: None,
        },
    ];

    let hist = vec![
        PlantedTurn::user("question"),
        PlantedTurn::assistant(
            "looking",
            vec![PlantedShellCall {
                run: "ls".to_string(),
                output: big_x,
            }],
        ),
        PlantedTurn::assistant(
            "",
            vec![PlantedShellCall {
                run: "pwd".to_string(),
                output: "/".to_string(),
            }],
        ),
    ];

    let empty: Vec<TranscriptTurn> = Vec::new();
    let mut rendered = String::new();
    rendered.push_str(&render_judge_prompt("expectation", "request", &probe, None));
    rendered.push_str(&render_judge_prompt("expectation", "request", &empty, None));
    rendered.push_str(&render_judge_prompt(
        "expectation",
        "request",
        &empty,
        Some(&hist),
    ));

    let digest = Sha256::digest(rendered.as_bytes());
    hex::encode(digest)[..12].to_string()
}

enum ScriptOutcome {
    Passed,
    Failed(String),
    TimedOut(String),
    Errored(String),
}

fn run_script(
    code: &str,
    wd: &dyn AttemptWorkdirLike,
    phase: &str,
) -> Result<ScriptOutcome, HarnessError> {
    let step = match wd.run_python(phase, code) {
        Ok(s) => s,
        Err(err) => {
            if let Some(cancelled_phase) = err.strip_prefix(STEP_CANCELLED_PREFIX) {
                return Err(HarnessError::Cancelled(StepCancelled {
                    phase: cancelled_phase.to_string(),
                }));
            }
            if let Some(detail) = err.strip_prefix(PYTHON_UNAVAILABLE_PREFIX) {
                return Err(HarnessError::Configuration(format!(
                    "Python 3 is required to run `{phase}` scripts ({detail}).\n\nInstall Python 3 and ensure it is on your PATH, then rerun."
                )));
            }
            return Ok(ScriptOutcome::Errored(err));
        }
    };
    if let Some(secs) = step.timed_out_after {
        return Ok(ScriptOutcome::TimedOut(format!(
            "{phase} timed out after {secs}s"
        )));
    }
    if step.ok() {
        Ok(ScriptOutcome::Passed)
    } else {
        Ok(ScriptOutcome::Failed(
            tail_chars(&step.output, 500).to_string(),
        ))
    }
}

fn apply_verdict(
    raw: &str,
    wd: &dyn AttemptWorkdirLike,
    out: &mut JudgeResult,
) -> Result<(), HarnessError> {
    let mut text = raw.trim().to_string();
    if text.starts_with("```") {
        let kept: Vec<&str> = text.lines().filter(|ln| !ln.starts_with("```")).collect();
        text = kept.join("\n").trim().to_string();
    }
    out.autorater_reasoning = Some(format!(
        "Judge returned malformed response: {}",
        truncate_chars(&text, 200)
    ));
    let Some(data) = json_dict(&text) else {
        return Ok(());
    };
    let mode = match data.get("mode") {
        None => Some("verdict"),
        Some(Value::String(s)) => Some(s.as_str()),
        Some(_) => None,
    };
    let why = match data.get("reasoning") {
        None => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) => "None".to_string(),
        Some(other) => other.to_string(),
    };
    if mode == Some("script") {
        if let Some(code) = data.get("code").and_then(Value::as_str) {
            if !code.trim().is_empty() {
                let (ok, ev) = match run_script(code, wd, "check")? {
                    ScriptOutcome::Passed => (Some(true), String::new()),
                    ScriptOutcome::Failed(ev) => (Some(false), ev),
                    ScriptOutcome::TimedOut(ev) | ScriptOutcome::Errored(ev) => (None, ev),
                };
                out.autorater_passed = ok;
                out.autorater_script = Some(code.to_string());
                let suffix = if ok == Some(true) { "ok" } else { ev.as_str() };
                out.autorater_reasoning = Some(format!("{why} | script: {suffix}"));
            }
        }
    } else if mode == Some("verdict") {
        if let Some(Value::Bool(ok)) = data.get("passed") {
            out.autorater_passed = Some(*ok);
            out.autorater_reasoning = Some(why);
        }
    }
    Ok(())
}

/// Evaluation judge combining optional static `assert:` scripts with an optional LLM autorater.
pub struct EvalJudge {
    backend: String,
    model: Option<String>,
    effort: Option<String>,
    harness: OnceLock<Option<Box<dyn HarnessBackend>>>,
}

impl Default for EvalJudge {
    fn default() -> Self {
        Self::new(DEFAULT_BACKEND, None, None)
    }
}

impl EvalJudge {
    pub fn new(backend: impl Into<String>, model: Option<&str>, effort: Option<&str>) -> Self {
        Self {
            backend: backend.into(),
            model: model.map(str::to_string),
            effort: effort.map(str::to_string),
            harness: OnceLock::new(),
        }
    }

    /// Construct an `EvalJudge` backed by an explicit harness (used in tests and custom runners).
    pub fn with_harness(
        backend: impl Into<String>,
        model: Option<&str>,
        effort: Option<&str>,
        harness: Box<dyn HarnessBackend>,
    ) -> Self {
        let cell = OnceLock::new();
        let _ = cell.set(Some(harness));
        Self {
            backend: backend.into(),
            model: model.map(str::to_string),
            effort: effort.map(str::to_string),
            harness: cell,
        }
    }

    fn prompt_harness(&self) -> Option<&dyn HarnessBackend> {
        self.harness
            .get_or_init(|| {
                get_harness(&self.backend, self.model.as_deref(), self.effort.as_deref()).ok()
            })
            .as_deref()
    }

    /// Convenience helper to evaluate directly against a concrete [`AttemptWorkdir`].
    pub fn evaluate_in_workdir(
        &self,
        task: &TaskSpec,
        transcript: &[ConversationTurn],
        workdir: &AttemptWorkdir,
        history: Option<&[PlantedTurn]>,
    ) -> Result<JudgeResult, HarnessError> {
        let adapter = WorkdirAdapter::new(workdir);
        self.evaluate(task, transcript, &adapter, history)
    }
}

impl Judge for EvalJudge {
    fn backend(&self) -> &str {
        &self.backend
    }

    fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    fn effort(&self) -> Option<&str> {
        self.effort.as_deref()
    }

    fn prompt_version(&self) -> Option<&str> {
        Some(JUDGE_PROMPT_VERSION)
    }

    fn cli_version(&self) -> Option<String> {
        self.prompt_harness().and_then(|hb| hb.cli_version(true))
    }

    fn evaluate(
        &self,
        task: &TaskSpec,
        transcript: &[ConversationTurn],
        workdir: &dyn AttemptWorkdirLike,
        history: Option<&[PlantedTurn]>,
    ) -> Result<JudgeResult, HarnessError> {
        let mut out = JudgeResult::new(false);
        let mut assert_exec_error = false;

        if let Some(script) = task.assert_script.as_deref().filter(|s| !s.is_empty()) {
            let outcome = match assert_script_path(script, workdir.spec_dir()) {
                Some(path) if !path.is_file() => {
                    ScriptOutcome::Failed(format!("assert script not found: {}", path.display()))
                }
                Some(path) => match fs::read_to_string(&path) {
                    Ok(code) => run_script(&code, workdir, "assert")?,
                    Err(e) => ScriptOutcome::Failed(format!(
                        "cannot read assert script {}: {e}",
                        path.display()
                    )),
                },
                None => run_script(script.trim(), workdir, "assert")?,
            };
            match outcome {
                ScriptOutcome::Passed => {
                    out.assert_passed = Some(true);
                    out.assert_evidence = Some(String::new());
                }
                ScriptOutcome::Failed(ev) => {
                    out.assert_passed = Some(false);
                    out.assert_evidence = Some(ev);
                }
                // Timeouts yield no verdict under ADR 0029 (Rule B); spawn errors must never pass.
                ScriptOutcome::TimedOut(ev) => {
                    out.assert_passed = None;
                    out.assert_evidence = Some(ev);
                }
                ScriptOutcome::Errored(ev) => {
                    out.assert_passed = None;
                    out.assert_evidence = Some(ev);
                    assert_exec_error = true;
                }
            }
        }

        if !assert_exec_error {
            if let Some(expect) = task.expect.as_deref().filter(|s| !s.is_empty()) {
                match self.prompt_harness() {
                    None => {
                        out.autorater_reasoning =
                            Some(format!("Unknown judge backend: '{}'", self.backend));
                    }
                    Some(harness) => {
                        let prompt = render_judge_prompt(expect, &task.prompt, transcript, history);
                        let started = Instant::now();
                        let res = harness.run_prompt(&prompt, &workdir.path(), 60)?;
                        let elapsed = started.elapsed().as_secs_f64();
                        out.autorater_seconds = Some(res.seconds.unwrap_or(elapsed));
                        out.resolved_model = res.resolved_model;
                        if let Some(err) = res.error.filter(|s| !s.is_empty()) {
                            out.autorater_reasoning = Some(err);
                        } else {
                            apply_verdict(&res.text, workdir, &mut out)?;
                        }
                    }
                }
            }
        }

        let checks: Vec<bool> = [out.assert_passed, out.autorater_passed]
            .into_iter()
            .flatten()
            .collect();
        if assert_exec_error {
            out.passed = false;
            out.errored = true;
        } else {
            out.passed = !checks.is_empty() && checks.iter().all(|&c| c);
            out.errored = checks.is_empty();
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn judge_prompt_version_matches_python_hash() {
        assert_eq!(JUDGE_PROMPT_VERSION, "4512b58f1c54");
        assert_eq!(compute_prompt_version(), JUDGE_PROMPT_VERSION);
    }
}
