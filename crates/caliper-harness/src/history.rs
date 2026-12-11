//! Write planted history as a resumable CLI session (docs/adr/0036).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use caliper_core::{PlantedShellCall, PlantedTurn, RunContext, SkillRef};
use caliper_runtime::{declared_slash_command, skill_body};
use chrono::{DateTime, Utc};
use rand::Rng;
use regex::Regex;
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::path_util::resolve_path;

/// Concrete timing and path context for one planted CLI session.
#[derive(Debug, Clone)]
pub struct Session {
    pub id: String,
    pub cwd: String,
    pub config_dir: PathBuf,
    pub now: DateTime<Utc>,
    pub timestamp: String,
    pub stamp: String,
    pub millis: i64,
}

/// A declared slash-command turn resolved against the attempt's installed `SKILL.md`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlantedSkill {
    pub name: String,
    pub args: String,
    pub skill_md: PathBuf,
}

impl PlantedSkill {
    /// Full UTF-8 contents of the installed `SKILL.md`.
    pub fn text(&self) -> io::Result<String> {
        fs::read_to_string(&self.skill_md)
    }

    /// Body of the installed `SKILL.md` with leading YAML frontmatter stripped.
    pub fn body(&self) -> io::Result<String> {
        Ok(skill_body(&self.text()?))
    }
}

/// Handle returned after planting a resumable session on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlantedSession {
    pub id: String,
    pub path: PathBuf,
}

/// Expand a planted user turn into a [`PlantedSkill`] when it opens with a declared `/<skill>`.
pub fn expand_slash_command(
    turn: &PlantedTurn,
    skill_refs: &[SkillRef],
    skills_root: &Path,
) -> Option<PlantedSkill> {
    let (name, args) = declared_slash_command(turn, skill_refs)?;
    let skill_md = skills_root.join(&name).join("SKILL.md");
    Some(PlantedSkill {
        name,
        args,
        skill_md,
    })
}

/// Backend declaration of its resumable session file format (docs/adr/0020, 0036).
pub trait SessionFormat: Send + Sync {
    fn call_prefix(&self) -> &str {
        "call_planted"
    }

    fn session_id(&self, _now: DateTime<Utc>) -> String {
        Uuid::new_v4().to_string()
    }

    fn path(&self, sess: &Session) -> PathBuf;

    fn user(&self, text: &str) -> Vec<Value>;

    fn skill(&self, skill: &PlantedSkill) -> io::Result<Vec<Value>>;

    fn assistant(&self, text: Option<&str>, calls: &[(String, &PlantedShellCall)]) -> Vec<Value>;

    fn envelope(&self, msg: Value, prev: Option<&Value>, sess: &Session) -> Value;

    fn header(&self, _sess: &Session) -> Option<Value> {
        None
    }

    fn render(&self, lines: &[Value]) -> String {
        let mut out = String::new();
        for line in lines {
            if let Ok(s) = serde_json::to_string(line) {
                out.push_str(&s);
                out.push('\n');
            }
        }
        out
    }

    /// Materialize `ctx.history` into a resumable session file under `config_home`.
    fn plant(
        &self,
        ctx: &RunContext,
        config_home: &Path,
        skills_root: &Path,
    ) -> io::Result<PlantedSession> {
        let now = Utc::now();
        let cwd = resolve_path(Path::new(&ctx.workdir))
            .to_string_lossy()
            .into_owned();
        let timestamp = now.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();
        let stamp = now.format("%Y-%m-%dT%H-%M-%S").to_string();
        let millis = now.timestamp_millis();
        let sess = Session {
            id: self.session_id(now),
            cwd,
            config_dir: config_home.to_path_buf(),
            now,
            timestamp,
            stamp,
            millis,
        };

        let mut msgs: Vec<Value> = Vec::new();
        if let Some(ref history) = ctx.history {
            for (idx, turn) in history.iter().enumerate() {
                if turn.user.is_none() {
                    let pfx = format!("{}_{idx}", self.call_prefix());
                    let calls: Vec<(String, &PlantedShellCall)> = turn
                        .shell
                        .iter()
                        .enumerate()
                        .map(|(i, c)| (format!("{pfx}_{i}"), c))
                        .collect();
                    msgs.extend(self.assistant(turn.assistant.as_deref(), &calls));
                } else if let Some(planted_skill) =
                    expand_slash_command(turn, &ctx.skill_refs, skills_root)
                {
                    msgs.extend(self.skill(&planted_skill)?);
                } else if let Some(ref text) = turn.user {
                    msgs.extend(self.user(text));
                }
            }
        }

        let mut lines: Vec<Value> = Vec::with_capacity(msgs.len() + 1);
        for msg in msgs {
            let env = self.envelope(msg, lines.last(), &sess);
            lines.push(env);
        }
        if let Some(hdr) = self.header(&sess) {
            lines.insert(0, hdr);
        }

        let path = self.path(&sess);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&path, self.render(&lines))?;
        Ok(PlantedSession { id: sess.id, path })
    }
}

/// Plant a session with any [`SessionFormat`] implementation.
pub fn plant_session(
    format: &dyn SessionFormat,
    ctx: &RunContext,
    config_home: &Path,
    skills_root: &Path,
) -> io::Result<PlantedSession> {
    format.plant(ctx, config_home, skills_root)
}

// ---------------------------------------------------------------------------
// Concrete SessionFormat implementations (Claude Code, Codex, Pi, OpenCode)
// ---------------------------------------------------------------------------

fn non_alnum_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[^A-Za-z0-9]").expect("valid slug regex"))
}

/// Claude Code chained JSONL session format (`~/.claude/projects/<slug>/<id>.jsonl`).
#[derive(Debug, Clone, Copy, Default)]
pub struct ClaudeSessionFormat;

impl SessionFormat for ClaudeSessionFormat {
    fn call_prefix(&self) -> &str {
        "toolu_planted"
    }

    fn path(&self, sess: &Session) -> PathBuf {
        let slug = non_alnum_re().replace_all(&sess.cwd, "-");
        sess.config_dir
            .join("projects")
            .join(slug.as_ref())
            .join(format!("{}.jsonl", sess.id))
    }

    fn user(&self, text: &str) -> Vec<Value> {
        vec![json!({"role": "user", "content": text})]
    }

    fn skill(&self, skill: &PlantedSkill) -> io::Result<Vec<Value>> {
        let mut lines = vec![format!("<command-name>/{}</command-name>", skill.name)];
        if !skill.args.is_empty() {
            lines.push(format!("<command-args>{}</command-args>", skill.args));
        }
        let parent = skill
            .skill_md
            .parent()
            .unwrap_or_else(|| Path::new(""))
            .display();
        lines.push(String::new());
        lines.push(format!("Base directory for this skill: {parent}"));
        lines.push(String::new());
        lines.push(skill.body()?);
        if !skill.args.is_empty() {
            lines.push(String::new());
            lines.push(format!("ARGUMENTS: {}", skill.args));
        }
        Ok(self.user(&lines.join("\n")))
    }

    fn assistant(&self, text: Option<&str>, calls: &[(String, &PlantedShellCall)]) -> Vec<Value> {
        let mut blocks: Vec<Value> = Vec::new();
        if let Some(t) = text.filter(|s| !s.is_empty()) {
            blocks.push(json!({"type": "text", "text": t}));
        }
        for (tid, call) in calls {
            blocks.push(json!({
                "type": "tool_use",
                "id": tid,
                "name": "Bash",
                "input": {"command": call.run},
            }));
        }
        let mut msgs = vec![json!({"role": "assistant", "content": blocks})];
        if !calls.is_empty() {
            let results: Vec<Value> = calls
                .iter()
                .map(|(tid, call)| {
                    json!({
                        "type": "tool_result",
                        "tool_use_id": tid,
                        "content": call.output,
                    })
                })
                .collect();
            msgs.push(json!({"role": "user", "content": results}));
        }
        msgs
    }

    fn envelope(&self, msg: Value, prev: Option<&Value>, sess: &Session) -> Value {
        let parent_uuid = prev
            .and_then(|p| p.get("uuid"))
            .cloned()
            .unwrap_or(Value::Null);
        let role = msg
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("user")
            .to_string();
        json!({
            "type": role,
            "uuid": Uuid::new_v4().to_string(),
            "parentUuid": parent_uuid,
            "sessionId": sess.id,
            "cwd": sess.cwd,
            "timestamp": sess.timestamp,
            "message": msg,
        })
    }
}

/// Codex dated JSONL rollout format (`~/.codex/sessions/YYYY/MM/DD/rollout-<stamp>-<id>.jsonl`).
#[derive(Debug, Clone, Copy, Default)]
pub struct CodexRolloutFormat;

fn codex_message(role: &str, text: &str) -> Value {
    let kind = if role == "user" {
        "input_text"
    } else {
        "output_text"
    };
    json!({
        "type": "message",
        "role": role,
        "content": [{"type": kind, "text": text}],
    })
}

impl SessionFormat for CodexRolloutFormat {
    fn path(&self, sess: &Session) -> PathBuf {
        let rel = format!(
            "sessions/{}/rollout-{}-{}.jsonl",
            sess.now.format("%Y/%m/%d"),
            sess.stamp,
            sess.id
        );
        sess.config_dir.join(rel)
    }

    fn header(&self, sess: &Session) -> Option<Value> {
        Some(json!({
            "timestamp": sess.timestamp,
            "type": "session_meta",
            "payload": {
                "id": sess.id,
                "session_id": sess.id,
                "timestamp": sess.timestamp,
                "cwd": sess.cwd,
                "originator": "caliper",
                "cli_version": "",
                "source": "exec",
                "model_provider": "openai",
            },
        }))
    }

    fn user(&self, text: &str) -> Vec<Value> {
        vec![codex_message("user", text)]
    }

    fn skill(&self, skill: &PlantedSkill) -> io::Result<Vec<Value>> {
        let mention = format!("${} {}", skill.name, skill.args)
            .trim_end()
            .to_string();
        let body = format!(
            "<skill>\n<name>{}</name>\n<path>{}</path>\n{}\n</skill>",
            skill.name,
            skill.skill_md.display(),
            skill.text()?
        );
        Ok(vec![
            codex_message("user", &mention),
            codex_message("user", &body),
        ])
    }

    fn assistant(&self, text: Option<&str>, calls: &[(String, &PlantedShellCall)]) -> Vec<Value> {
        let mut items: Vec<Value> = Vec::new();
        if let Some(t) = text.filter(|s| !s.is_empty()) {
            items.push(codex_message("assistant", t));
        }
        for (cid, call) in calls {
            let args_str = serde_json::to_string(&json!({"cmd": call.run})).unwrap_or_default();
            items.push(json!({
                "type": "function_call",
                "name": "exec_command",
                "call_id": cid,
                "arguments": args_str,
            }));
            items.push(json!({
                "type": "function_call_output",
                "call_id": cid,
                "output": call.output,
            }));
        }
        items
    }

    fn envelope(&self, msg: Value, _prev: Option<&Value>, sess: &Session) -> Value {
        json!({
            "timestamp": sess.timestamp,
            "type": "response_item",
            "payload": msg,
        })
    }
}

/// Pi v3 JSONL session format (`~/.pi/agent/sessions/<stamp>_<id>.jsonl`).
#[derive(Debug, Clone, Copy, Default)]
pub struct PiSessionFormat;

impl SessionFormat for PiSessionFormat {
    fn path(&self, sess: &Session) -> PathBuf {
        sess.config_dir
            .join("sessions")
            .join(format!("{}_{}.jsonl", sess.stamp, sess.id))
    }

    fn header(&self, sess: &Session) -> Option<Value> {
        Some(json!({
            "type": "session",
            "version": 3,
            "id": sess.id,
            "timestamp": sess.timestamp,
            "cwd": sess.cwd,
        }))
    }

    fn user(&self, text: &str) -> Vec<Value> {
        vec![json!({"role": "user", "content": [{"type": "text", "text": text}]})]
    }

    fn skill(&self, skill: &PlantedSkill) -> io::Result<Vec<Value>> {
        let parent = skill
            .skill_md
            .parent()
            .unwrap_or_else(|| Path::new(""))
            .display();
        let block = format!(
            "<skill name=\"{}\" location=\"{}\">\nReferences are relative to {parent}.\n\n{}\n</skill>",
            skill.name,
            skill.skill_md.display(),
            skill.body()?
        );
        let full = if skill.args.is_empty() {
            block
        } else {
            format!("{block}\n\n{}", skill.args)
        };
        Ok(self.user(&full))
    }

    fn assistant(&self, text: Option<&str>, calls: &[(String, &PlantedShellCall)]) -> Vec<Value> {
        let mut content: Vec<Value> = Vec::new();
        if let Some(t) = text.filter(|s| !s.is_empty()) {
            content.push(json!({"type": "text", "text": t}));
        }
        let mut results: Vec<Value> = Vec::new();
        for (cid, call) in calls {
            content.push(json!({
                "type": "toolCall",
                "id": cid,
                "name": "bash",
                "arguments": {"command": call.run},
            }));
            results.push(json!({
                "role": "toolResult",
                "toolCallId": cid,
                "toolName": "bash",
                "content": [{"type": "text", "text": call.output}],
                "isError": false,
            }));
        }
        let stop = if calls.is_empty() { "stop" } else { "toolUse" };
        let mut msgs = vec![json!({
            "role": "assistant",
            "api": "caliper",
            "provider": "caliper",
            "model": "planted",
            "usage": {
                "input": 0,
                "output": 0,
                "cacheRead": 0,
                "cacheWrite": 0,
                "totalTokens": 0,
            },
            "content": content,
            "stopReason": stop,
        })];
        msgs.extend(results);
        msgs
    }

    fn envelope(&self, msg: Value, prev: Option<&Value>, sess: &Session) -> Value {
        let parent = prev
            .and_then(|p| p.get("id"))
            .cloned()
            .unwrap_or(Value::Null);
        let id = Uuid::new_v4().simple().to_string()[..8].to_string();
        let mut body = match msg {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        body.insert("timestamp".to_string(), Value::from(sess.millis));
        json!({
            "type": "message",
            "id": id,
            "parentId": parent,
            "timestamp": sess.timestamp,
            "message": Value::Object(body),
        })
    }
}

/// OpenCode single-JSON export document format for `opencode import`.
#[derive(Clone)]
pub struct OpenCodeSessionFormat {
    version_fn: Arc<dyn Fn() -> Option<String> + Send + Sync>,
}

impl Default for OpenCodeSessionFormat {
    fn default() -> Self {
        Self::new()
    }
}

impl OpenCodeSessionFormat {
    pub fn new() -> Self {
        Self {
            version_fn: Arc::new(|| None),
        }
    }

    pub fn with_version_fn<F>(f: F) -> Self
    where
        F: Fn() -> Option<String> + Send + Sync + 'static,
    {
        Self {
            version_fn: Arc::new(f),
        }
    }
}

const OPENCODE_ID_CHARS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";

fn opencode_identifier(prefix: &str, now: DateTime<Utc>, counter: u64, descending: bool) -> String {
    let ms = now.timestamp_millis().max(0) as u64;
    let raw = ms.wrapping_mul(0x1000).wrapping_add(counter);
    let mask: u64 = (1u64 << 48) - 1;
    let val = if descending { !raw } else { raw } & mask;
    let mut rng = rand::thread_rng();
    let mut tail = String::with_capacity(14);
    for _ in 0..14 {
        let idx = rng.gen_range(0..OPENCODE_ID_CHARS.len());
        tail.push(OPENCODE_ID_CHARS[idx] as char);
    }
    format!("{prefix}_{val:012x}{tail}")
}

fn semver_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\d+\.\d+\.\d+\S*").expect("valid semver regex"))
}

impl SessionFormat for OpenCodeSessionFormat {
    fn session_id(&self, now: DateTime<Utc>) -> String {
        opencode_identifier("ses", now, 0, true)
    }

    fn path(&self, sess: &Session) -> PathBuf {
        sess.config_dir
            .join("planted")
            .join(format!("{}.json", sess.id))
    }

    fn header(&self, sess: &Session) -> Option<Value> {
        let raw_ver = (self.version_fn)().unwrap_or_default();
        let ver = semver_re()
            .find(&raw_ver)
            .map(|m| m.as_str().to_string())
            .unwrap_or_else(|| "0.0.0".to_string());
        Some(json!({
            "id": sess.id,
            "slug": "caliper-planted",
            "projectID": "global",
            "directory": sess.cwd,
            "title": "caliper",
            "version": ver,
            "time": {"created": sess.millis, "updated": sess.millis},
        }))
    }

    fn user(&self, text: &str) -> Vec<Value> {
        vec![json!({
            "info": {
                "role": "user",
                "agent": "build",
                "model": {"providerID": "caliper", "modelID": "planted"},
            },
            "parts": [{"type": "text", "text": text}],
        })]
    }

    fn skill(&self, skill: &PlantedSkill) -> io::Result<Vec<Value>> {
        let parent = skill
            .skill_md
            .parent()
            .unwrap_or_else(|| Path::new(""))
            .display();
        let text = format!(
            "{}\n\n\nBase directory for this skill: {parent}\n\
             Relative paths in this skill (e.g., scripts/, references/) are relative to this base directory.",
            skill.body()?.trim()
        );
        let full = if skill.args.is_empty() {
            text
        } else {
            format!("{text}\n\n{}", skill.args)
        };
        Ok(self.user(&full))
    }

    fn assistant(&self, text: Option<&str>, calls: &[(String, &PlantedShellCall)]) -> Vec<Value> {
        let mut parts: Vec<Value> = Vec::new();
        if let Some(t) = text.filter(|s| !s.is_empty()) {
            parts.push(json!({"type": "text", "text": t}));
        }
        for (cid, call) in calls {
            parts.push(json!({
                "type": "tool",
                "tool": "bash",
                "callID": cid,
                "state": {
                    "status": "completed",
                    "input": {"command": call.run, "description": call.run},
                    "output": call.output,
                    "title": call.run,
                    "metadata": {},
                },
            }));
        }
        vec![json!({
            "info": {
                "role": "assistant",
                "mode": "build",
                "agent": "build",
                "cost": 0,
                "tokens": {
                    "input": 0,
                    "output": 0,
                    "reasoning": 0,
                    "cache": {"read": 0, "write": 0},
                },
                "providerID": "caliper",
                "modelID": "planted",
                "finish": "stop",
            },
            "parts": parts,
        })]
    }

    fn envelope(&self, msg: Value, prev: Option<&Value>, sess: &Session) -> Value {
        let idx = prev
            .and_then(|p| p.get("_index"))
            .and_then(Value::as_u64)
            .map(|n| n + 1)
            .unwrap_or(1);
        let ms = sess.millis;
        let mid = opencode_identifier("msg", sess.now, idx * 100, false);
        let prev_user = prev
            .and_then(|p| p.get("_user"))
            .and_then(Value::as_str)
            .map(str::to_string);

        let mut info = msg
            .get("info")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        info.insert("id".to_string(), Value::String(mid.clone()));
        info.insert("sessionID".to_string(), Value::String(sess.id.clone()));
        let mut time_obj = Map::new();
        time_obj.insert("created".to_string(), Value::from(ms));
        let is_assistant = info.get("role").and_then(Value::as_str) == Some("assistant");
        if is_assistant {
            if let Some(ref pu) = prev_user {
                info.insert("parentID".to_string(), Value::String(pu.clone()));
            }
            info.insert(
                "path".to_string(),
                json!({"cwd": sess.cwd, "root": sess.cwd}),
            );
            time_obj.insert("completed".to_string(), Value::from(ms));
        }
        info.insert("time".to_string(), Value::Object(time_obj));

        let raw_parts = msg
            .get("parts")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut parts = Vec::with_capacity(raw_parts.len());
        for (i, raw) in raw_parts.into_iter().enumerate() {
            let offset = (i + 1) as u64;
            let pid = opencode_identifier("prt", sess.now, idx * 100 + offset, false);
            let mut part = match raw {
                Value::Object(m) => m,
                _ => Map::new(),
            };
            part.insert("id".to_string(), Value::String(pid));
            part.insert("sessionID".to_string(), Value::String(sess.id.clone()));
            part.insert("messageID".to_string(), Value::String(mid.clone()));
            if part.get("type").and_then(Value::as_str) == Some("tool") {
                if let Some(Value::Object(ref mut st)) = part.get_mut("state") {
                    st.insert("time".to_string(), json!({"start": ms, "end": ms}));
                }
            }
            parts.push(Value::Object(part));
        }

        let last_user = if info.get("role").and_then(Value::as_str) == Some("user") {
            Value::String(mid)
        } else {
            prev_user.map(Value::String).unwrap_or(Value::Null)
        };

        json!({
            "info": Value::Object(info),
            "parts": Value::Array(parts),
            "_index": idx,
            "_user": last_user,
        })
    }

    fn render(&self, lines: &[Value]) -> String {
        let Some((header, rest)) = lines.split_first() else {
            return "{}".to_string();
        };
        let messages: Vec<Value> = rest
            .iter()
            .map(|m| {
                json!({
                    "info": m.get("info").cloned().unwrap_or(Value::Null),
                    "parts": m.get("parts").cloned().unwrap_or(Value::Array(Vec::new())),
                })
            })
            .collect();
        serde_json::to_string(&json!({"info": header, "messages": messages})).unwrap_or_default()
    }
}
