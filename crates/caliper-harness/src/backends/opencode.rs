//! OpenCode CLI (`opencode`) harness backend (docs/adr/0012, 0028, 0036, 0038, 0050).

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use caliper_core::{
    finite_number_json, json_dict, json_dict_file, mcp_tool_name, merge_intervals, valid_seconds,
    AttemptResult, ConfigSignal, ProcessResult, PromptResult, RunContext, AUTH_MARKERS,
};
use caliper_runtime::{frontmatter, StepCancelled};
use indexmap::IndexMap;
use regex::Regex;
use serde_json::{Map, Value};
use walkdir::WalkDir;

use crate::base::{
    default_ensure_ready, default_model_flags, env_dir, probe_cli_version, qualified_model,
    resolve_cli, run_probe, sum_usage, timed_stream_events, AgentReport, CliHarness,
    CliHarnessHooks, CommandSpec, HarnessBackend, HarnessError, PromptCall,
};
use crate::cli_config::{CliConfig, Codec, XDG_CONFIG_HOME, XDG_DATA_HOME};
use crate::history::{OpenCodeSessionFormat, PlantedSession, SessionFormat};
use crate::mcp::ResolvedMcpServer;
use crate::path_util::{expand_tilde, home_dir, resolve_path};
use crate::user_layer;

const CONFIG_FILES: &[&str] = &["config.json", "opencode.json", "opencode.jsonc"];
const DATA_HOME: &str = ".local/share/opencode";
const USER_RULES: &[&str] = &["AGENTS.md"];
const EXTRA_SKILL_DIRS: &[&str] = &["skill"];
const LOGIN_ARGS: &[&str] = &["auth", "login"];

const CONN_KEYS: &[&str] = &[
    "provider",
    "enabled_providers",
    "disabled_providers",
    "model",
    "small_model",
];

const MD_EXTS: &[&str] = &["md"];
const JS_TS_EXTS: &[&str] = &["js", "ts"];

struct UserDirSpec {
    names: &'static [&'static str],
    kind: &'static str,
    recursive: bool,
    exts: &'static [&'static str],
}

const USER_DIR_SPECS: &[UserDirSpec] = &[
    UserDirSpec {
        names: &["agent", "agents"],
        kind: "settings",
        recursive: true,
        exts: MD_EXTS,
    },
    UserDirSpec {
        names: &["command", "commands"],
        kind: "settings",
        recursive: true,
        exts: MD_EXTS,
    },
    UserDirSpec {
        names: &["mode", "modes"],
        kind: "settings",
        recursive: false,
        exts: MD_EXTS,
    },
    UserDirSpec {
        names: &["plugin", "plugins"],
        kind: "plugin",
        recursive: false,
        exts: JS_TS_EXTS,
    },
    UserDirSpec {
        names: &["tool", "tools"],
        kind: "settings",
        recursive: false,
        exts: JS_TS_EXTS,
    },
];

const CLI_UNAVAILABLE_MESSAGE: &str =
    "opencode CLI is not available for the `opencode` backend.\n\n\
Install opencode (`npm install -g opencode-ai`) and authenticate \
(`opencode auth login`), or set `OPENCODE_CLI_PATH`, then rerun caliper.";

const AUTH_DIAGNOSIS: &str =
    "opencode cannot run with the current authentication configuration.\n\n\
Caliper reuses `$XDG_DATA_HOME/opencode/auth.json` (else \
`~/.local/share/opencode/auth.json`); shell API keys do not reach attempts. \
opencode returned:\n  {text}\n\nRun `{login}`, verify `opencode run 'Reply OK'`, \
then rerun caliper.";

fn ansi_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\x1b\[[0-9;]*m").expect("valid ANSI regex"))
}

fn opencode_entry(server: &ResolvedMcpServer) -> Map<String, Value> {
    let mut out = Map::new();
    if server.is_remote {
        out.insert("type".to_string(), Value::String("remote".to_string()));
        out.insert(
            "url".to_string(),
            Value::String(server.url.clone().unwrap_or_default()),
        );
        if !server.headers.is_empty() {
            let hdrs: Map<String, Value> = server
                .headers
                .iter()
                .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                .collect();
            out.insert("headers".to_string(), Value::Object(hdrs));
        }
    } else {
        out.insert("type".to_string(), Value::String("local".to_string()));
        let mut cmd = Vec::with_capacity(1 + server.args.len());
        if let Some(ref c) = server.command {
            cmd.push(Value::String(c.clone()));
        }
        for arg in &server.args {
            cmd.push(Value::String(arg.clone()));
        }
        out.insert("command".to_string(), Value::Array(cmd));
        if !server.env.is_empty() {
            let env_map: Map<String, Value> = server
                .env
                .iter()
                .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                .collect();
            out.insert("environment".to_string(), Value::Object(env_map));
        }
    }
    out
}

fn model_string(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
        Value::Object(map) => {
            let p = map.get("providerID")?.as_str()?;
            let m = map.get("model")?.as_str()?;
            if !p.trim().is_empty() && !m.trim().is_empty() {
                Some(format!("{p}/{m}"))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn yaml_model_string(value: &serde_yaml::Value) -> Option<String> {
    match value {
        serde_yaml::Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
        serde_yaml::Value::Mapping(map) => {
            let p = map
                .get(serde_yaml::Value::String("providerID".to_string()))?
                .as_str()?;
            let m = map
                .get(serde_yaml::Value::String("model".to_string()))?
                .as_str()?;
            if !p.trim().is_empty() && !m.trim().is_empty() {
                Some(format!("{p}/{m}"))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn json_int(val: Option<&Value>) -> Option<i128> {
    let n = val?.as_number()?;
    n.as_i64()
        .map(i128::from)
        .or_else(|| n.as_u64().map(i128::from))
}

fn v2_subobject(val: Option<&Value>) -> Option<&Map<String, Value>> {
    let map = val?.as_object()?;
    let is_v1 = map.get("type").is_some_and(|v| !v.is_object())
        || map.get("enabled").is_some_and(|v| !v.is_object());
    (!is_v1).then_some(map)
}

/// Apply OpenCode's per-file V2 shorthands before merging across config files.
fn normalize_config(mut cfg: Map<String, Value>) -> Map<String, Value> {
    if let Some(mcp_cfg) = cfg.get("mcp").and_then(Value::as_object).cloned() {
        let servers = v2_subobject(mcp_cfg.get("servers")).cloned();
        let timeout = v2_subobject(mcp_cfg.get("timeout"))
            .filter(|t| {
                t.contains_key("startup")
                    || t.contains_key("catalog")
                    || t.contains_key("execution")
            })
            .cloned();
        let has_servers = servers.is_some();
        if has_servers || timeout.is_some() {
            let mut merged_mcp = servers.unwrap_or_default();
            for (k, v) in mcp_cfg {
                let dropped =
                    (k == "servers" && has_servers) || (k == "timeout" && timeout.is_some());
                if !dropped {
                    merged_mcp.insert(k, v);
                }
            }
            cfg.insert("mcp".to_string(), Value::Object(merged_mcp));

            if let Some(ref t) = timeout {
                if !t.contains_key("startup") {
                    let cat_val = t.get("catalog");
                    let cat_int = json_int(cat_val);
                    let exec_int = json_int(t.get("execution"));
                    let ok_exp = matches!(
                        cfg.get("experimental"),
                        None | Some(Value::Null) | Some(Value::Object(_))
                    );
                    if cat_int.is_some() && cat_int == exec_int && ok_exp {
                        let mut exp = Map::new();
                        if let Some(cv) = cat_val {
                            exp.insert("mcp_timeout".to_string(), cv.clone());
                        }
                        if let Some(existing) = cfg.get("experimental").and_then(Value::as_object) {
                            for (k, v) in existing {
                                exp.insert(k.clone(), v.clone());
                            }
                        }
                        cfg.insert("experimental".to_string(), Value::Object(exp));
                    }
                }
            }
        }
    }

    if let Some(perm) = cfg
        .get("permission")
        .and_then(Value::as_str)
        .map(str::to_string)
    {
        let mut pmap = Map::new();
        pmap.insert("*".to_string(), Value::String(perm));
        cfg.insert("permission".to_string(), Value::Object(pmap));
    }

    if cfg.get("model").is_some_and(Value::is_object) {
        if let Some(m) = model_string(cfg.get("model")) {
            cfg.insert("model".to_string(), Value::String(m));
        }
    }

    if let Some(arr) = cfg.get("skills").and_then(Value::as_array) {
        if arr.iter().all(Value::is_string) {
            let mut paths = Vec::new();
            let mut urls = Vec::new();
            for item in arr {
                let s = item.as_str().expect("checked string");
                let low = s.to_ascii_lowercase();
                if low.starts_with("http://") || low.starts_with("https://") {
                    urls.push(Value::String(s.to_string()));
                } else {
                    paths.push(Value::String(s.to_string()));
                }
            }
            let mut smap = Map::new();
            smap.insert("paths".to_string(), Value::Array(paths));
            smap.insert("urls".to_string(), Value::Array(urls));
            cfg.insert("skills".to_string(), Value::Object(smap));
        }
    }

    for (v2_key, v1_key) in [("agents", "agent"), ("commands", "command")] {
        let entries = cfg.remove(v2_key);
        let cur = cfg.get(v1_key);
        let bad_cur = cur.is_some_and(|v| !v.is_object());
        let Some(Value::Object(entries_map)) = entries else {
            continue;
        };
        if bad_cur {
            continue;
        }
        let had_cur_dict = cur.is_some_and(Value::is_object);
        let mut merged = cur.and_then(Value::as_object).cloned().unwrap_or_default();
        for (name, spec) in entries_map {
            if merged.contains_key(&name) {
                continue;
            }
            let Value::Object(mut low) = spec else {
                continue;
            };
            if v2_key == "agents" {
                if let Some(sys_val) = low.remove("system") {
                    low.entry("prompt".to_string()).or_insert(sys_val);
                }
            }
            if low.get("model").is_some_and(Value::is_object) {
                if let Some(m) = model_string(low.get("model")) {
                    low.insert("model".to_string(), Value::String(m));
                }
            }
            merged.insert(name, Value::Object(low));
        }
        if !merged.is_empty() || had_cur_dict {
            cfg.insert(v1_key.to_string(), Value::Object(merged));
        }
    }

    cfg
}

fn opencode_config() -> CliConfig {
    // Preserves provider definitions and default model when isolated (docs/adr/0012).
    CliConfig::new("opencode.json", Codec::Jsonc, CONN_KEYS.iter().copied())
        .with_servers_key("mcp")
        .with_entry(opencode_entry)
        .with_source_paths(CONFIG_FILES.iter().copied())
        .with_normalize(normalize_config)
}

fn sanitize_opencode_server(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn has_matching_ext(path: &Path, exts: &[&str]) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| exts.contains(&e))
}

fn walk_files(root: &Path, recursive: bool, exts: &[&str]) -> Vec<PathBuf> {
    if !root.is_dir() {
        return Vec::new();
    }
    let mut out = Vec::new();
    if !recursive {
        if let Ok(entries) = fs::read_dir(root) {
            for entry in entries.flatten() {
                let p = entry.path();
                if has_matching_ext(&p, exts) && p.is_file() {
                    out.push(p);
                }
            }
        }
        out.sort();
        return out;
    }
    for entry in WalkDir::new(root).follow_links(true).into_iter().flatten() {
        let p = entry.path();
        if has_matching_ext(p, exts) && p.is_file() {
            out.push(p.to_path_buf());
        }
    }
    out.sort();
    out
}

fn resume_model(home: &Path) -> Result<Option<String>, HarnessError> {
    let cfg = opencode_config().read(home)?;
    let agent = cfg
        .get("default_agent")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("build");

    for key in ["agent", "mode"] {
        if let Some(entry) = cfg
            .get(key)
            .and_then(Value::as_object)
            .and_then(|sec| sec.get(agent))
            .and_then(Value::as_object)
        {
            if model_string(entry.get("model")).is_some() {
                return Ok(None);
            }
        }
    }

    for dir_name in ["agent", "agents", "mode", "modes"] {
        let root = home.join(dir_name);
        let rec = dir_name.starts_with("agent");
        for path in walk_files(&root, rec, MD_EXTS) {
            let Ok(raw) = fs::read_to_string(&path) else {
                continue;
            };
            let text = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
            let meta = frontmatter(text);
            let rel = path
                .strip_prefix(&root)
                .ok()
                .map(|p| p.with_extension("").to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();
            let name = meta
                .get(serde_yaml::Value::String("name".to_string()))
                .and_then(serde_yaml::Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or(rel);
            let has_model = meta
                .get(serde_yaml::Value::String("model".to_string()))
                .and_then(yaml_model_string)
                .is_some();
            if name == agent && has_model {
                return Ok(None);
            }
        }
    }

    if let Some(configured) = model_string(cfg.get("model")) {
        return Ok(Some(configured));
    }

    Err(HarnessError::config(
        "opencode history: requires a model selected explicitly or configured.\n\n\
Pass `--model opencode:<provider>/<model>` or set `\"model\": \"<provider>/<model>\"` \
in opencode's config, then rerun.",
    ))
}

fn query_db_rows_sqlite3(db: &Path, session_id: Option<&str>) -> Option<Vec<String>> {
    let sqlite_bin = which::which("sqlite3").ok()?;
    let sql = match session_id {
        Some(sid) => {
            if sid.contains('\0') {
                return Some(Vec::new());
            }
            let escaped = sid.replace('\'', "''");
            format!(
                "SELECT hex(data) FROM message WHERE session_id = '{escaped}' ORDER BY time_created DESC;"
            )
        }
        None => "SELECT hex(data) FROM message ORDER BY time_created DESC;".to_string(),
    };
    let resolved = resolve_path(db);
    let argv = vec![
        sqlite_bin.to_string_lossy().into_owned(),
        "-readonly".to_string(),
        "-cmd".to_string(),
        ".timeout 1000".to_string(),
        resolved.to_string_lossy().into_owned(),
        sql,
    ];
    let res = run_probe(&argv, 2, None)?;
    if res.returncode != 0 {
        return Some(Vec::new());
    }
    let mut rows = Vec::new();
    for line in res.stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(bytes) = hex::decode(trimmed) {
            if let Ok(s) = String::from_utf8(bytes) {
                rows.push(s);
            }
        }
    }
    Some(rows)
}

fn query_db_rows_python(db: &Path, session_id: Option<&str>) -> Option<Vec<String>> {
    let py = if cfg!(windows) { "python" } else { "python3" };
    let script = "\
import json, pathlib, sqlite3, sys
db = pathlib.Path(sys.argv[1])
sid = sys.argv[2] if len(sys.argv) > 2 else None
uri = f'{db.resolve().as_uri()}?mode=ro'
con = sqlite3.connect(uri, uri=True, timeout=1.0)
try:
    if sid is not None:
        cur = con.execute('SELECT data FROM message WHERE session_id = ? ORDER BY time_created DESC', (sid,))
    else:
        cur = con.execute('SELECT data FROM message ORDER BY time_created DESC')
    print(json.dumps([r[0] for r in cur if isinstance(r[0], str)]))
finally:
    con.close()
";
    let mut argv = vec![
        py.to_string(),
        "-c".to_string(),
        script.to_string(),
        db.to_string_lossy().into_owned(),
    ];
    if let Some(sid) = session_id {
        argv.push(sid.to_string());
    }
    let res = run_probe(&argv, 3, None)?;
    if res.returncode != 0 {
        return None;
    }
    serde_json::from_str::<Vec<String>>(res.stdout.trim()).ok()
}

fn db_model(db: &Path, session_id: Option<&str>) -> Option<String> {
    if !db.is_file() {
        return None;
    }
    let rows =
        query_db_rows_sqlite3(db, session_id).or_else(|| query_db_rows_python(db, session_id))?;
    for data in rows {
        let Some(info) = json_dict(&data) else {
            continue;
        };
        if info.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let prov = info.get("providerID").and_then(Value::as_str);
        let model = info.get("modelID").and_then(Value::as_str);
        if prov == Some("caliper") && model == Some("planted") {
            continue;
        }
        return qualified_model(prov, model);
    }
    None
}

struct OpenCodeHooks {
    model: Option<String>,
    effort: Option<String>,
    version_cache: Arc<OnceLock<Option<String>>>,
}

impl OpenCodeHooks {
    fn probe_only() -> Self {
        Self {
            model: None,
            effort: None,
            version_cache: Arc::new(OnceLock::new()),
        }
    }

    fn user_data_home(&self) -> PathBuf {
        env_dir(XDG_DATA_HOME, ".local/share").join("opencode")
    }

    fn has_wellknown_auth(&self, ctx: &RunContext) -> bool {
        let path = Path::new(&ctx.isolated_home)
            .join(DATA_HOME)
            .join("auth.json");
        let Some(auth) = json_dict_file(&path) else {
            return false;
        };
        auth.values().any(|v| {
            v.as_object()
                .and_then(|o| o.get("type"))
                .and_then(Value::as_str)
                == Some("wellknown")
        })
    }

    fn run_argv(&self, cli: &str, model: Option<&str>, auto: bool) -> Vec<String> {
        // Fixed title avoids extra small-model call; ERROR logs surface failure causes.
        let mut cmd = vec![
            cli.to_string(),
            "run".to_string(),
            "--format".to_string(),
            "json".to_string(),
            "--print-logs".to_string(),
            "--log-level".to_string(),
            "ERROR".to_string(),
            "--title".to_string(),
            "caliper".to_string(),
        ];
        if auto {
            cmd.push("--auto".to_string());
        }
        cmd.extend(default_model_flags(
            model,
            self.effort.as_deref(),
            "--variant",
        ));
        cmd
    }

    fn read_stream(&self, proc: &ProcessResult, ctx: Option<&RunContext>) -> AgentReport {
        let servers: HashSet<String> = ctx
            .map(|c| opencode_config().servers(&self.attempt_config_home(c)))
            .unwrap_or_default();
        let mut srvs: Vec<String> = servers.iter().cloned().collect();
        srvs.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        let ordered: Vec<(String, String)> = srvs
            .into_iter()
            .map(|s| {
                let pfx = format!("{}_", sanitize_opencode_server(&s));
                (s, pfx)
            })
            .collect();

        let mut report = AgentReport::new();
        let mut usages: Vec<Map<String, Value>> = Vec::new();
        let mut session_id: Option<String> = None;
        let mut seen_parts: HashSet<String> = HashSet::new();
        let mut intervals: Vec<(f64, f64)> = Vec::new();
        let mut seen_tool = false;
        let mut saw_ts = proc.stdout_lines.is_some();

        for (_, ev) in timed_stream_events(proc) {
            saw_ts = saw_ts || ev.get("timestamp").and_then(finite_number_json).is_some();
            let etype = ev.get("type").and_then(Value::as_str);
            let part = ev.get("part").and_then(Value::as_object);

            if let Some(sid) = ev
                .get("sessionID")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    part.and_then(|p| p.get("sessionID"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                })
            {
                session_id = Some(sid.to_string());
            }

            match etype {
                Some("error") => {
                    if let Some(err) = ev.get("error").and_then(Value::as_object) {
                        let data = err.get("data").and_then(Value::as_object);
                        if let Some(msg) = data
                            .and_then(|d| d.get("message"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            let st = data
                                .and_then(|d| d.get("statusCode"))
                                .and_then(Value::as_i64);
                            let name = match err.get("name") {
                                Some(Value::String(s)) if !s.is_empty() => s.clone(),
                                Some(v) if !v.is_null() && *v != Value::Bool(false) => {
                                    v.to_string()
                                }
                                _ => "error".to_string(),
                            };
                            let label = match st {
                                Some(code) => format!("{name} ({code})"),
                                None => name,
                            };
                            report.cli_errors.push(format!("{label}: {msg}"));
                        }
                    }
                }
                Some("text") => {
                    if let Some(text) = part
                        .and_then(|p| p.get("text"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        report.say(text);
                    }
                }
                Some("tool_use") => {
                    seen_tool = true;
                    let st = part.and_then(|p| p.get("state")).and_then(Value::as_object);
                    let tm = st.and_then(|s| s.get("time")).and_then(Value::as_object);
                    let pkey = part
                        .and_then(|p| p.get("id"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(|s| format!("id:{s}"));
                    let ckey = part
                        .and_then(|p| p.get("callID"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(|s| format!("call:{s}"));
                    let compacted = tm
                        .and_then(|t| t.get("compacted"))
                        .is_some_and(|v| !v.is_null());
                    // SessionCompaction.prune re-emits completed parts; skip duplicates.
                    if pkey.as_ref().is_some_and(|k| seen_parts.contains(k))
                        || (compacted && ckey.as_ref().is_some_and(|k| seen_parts.contains(k)))
                    {
                        continue;
                    }
                    if let Some(k) = pkey {
                        seen_parts.insert(k);
                    }
                    if let Some(k) = ckey {
                        seen_parts.insert(k);
                    }

                    let mut tool = part
                        .and_then(|p| p.get("tool"))
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    if let Some(ref raw_tool) = tool {
                        for (srv, pfx) in &ordered {
                            if let Some(rest) = raw_tool.strip_prefix(pfx.as_str()) {
                                tool = Some(mcp_tool_name("opencode", srv, rest));
                                break;
                            }
                        }
                    }

                    let out = st
                        .and_then(|s| s.get("output"))
                        .and_then(Value::as_str)
                        .or_else(|| st.and_then(|s| s.get("error")).and_then(Value::as_str))
                        .map(str::to_string);
                    let s_ms = tm.and_then(|t| t.get("start")).and_then(finite_number_json);
                    let e_ms = tm.and_then(|t| t.get("end")).and_then(finite_number_json);
                    let mut dur = None;
                    if let (Some(s), Some(e)) = (s_ms, e_ms) {
                        dur = valid_seconds((e - s) / 1000.0);
                        if dur.is_some() {
                            intervals.push((s / 1000.0, e / 1000.0));
                        }
                    }
                    let input = st
                        .and_then(|s| s.get("input"))
                        .and_then(Value::as_object)
                        .cloned();
                    report.tool(tool, input, Some(out), None, dur);
                }
                Some("step_finish") => {
                    if let Some(tok) = part
                        .and_then(|p| p.get("tokens"))
                        .and_then(Value::as_object)
                    {
                        usages.push(tok.clone());
                    }
                }
                _ => {}
            }
        }

        if !intervals.is_empty() {
            report.set_tool_seconds(Some(merge_intervals(intervals)));
        } else if !seen_tool && saw_ts && !report.transcript.is_empty() {
            report.set_tool_seconds(Some(0.0));
        }

        if !usages.is_empty() {
            // input is non-cached; fold reasoning back into output_tokens.
            report.usage = sum_usage(
                &usages,
                "input",
                &["output", "reasoning"],
                (Some("read"), Some("write")),
                Some("cache"),
                false,
            );
        }

        // opencode echoes --variant into opencode.db unvalidated; read model only.
        if let Some(c) = ctx {
            if !self.has_wellknown_auth(c) {
                let mut srv_list: Vec<String> = servers.into_iter().collect();
                srv_list.sort();
                report.mcp_servers = Some(srv_list);
            }
            let db = Path::new(&c.isolated_home)
                .join(DATA_HOME)
                .join("opencode.db");
            report.resolved_model = db_model(&db, session_id.as_deref());
        } else if let Some(ref sid) = session_id {
            let db = self.user_data_home().join("opencode.db");
            report.resolved_model = db_model(&db, Some(sid.as_str()));
        }

        report
    }
}

impl CliHarnessHooks for OpenCodeHooks {
    fn name(&self) -> &str {
        "opencode"
    }

    fn config_home(&self) -> &str {
        ".config/opencode"
    }

    fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    fn effort(&self) -> Option<&str> {
        self.effort.as_deref()
    }

    fn supports_mcp(&self) -> bool {
        true
    }

    fn activation_tool_names(&self) -> HashSet<String> {
        HashSet::from(["skill".to_string()])
    }

    fn cli_config(&self) -> Option<CliConfig> {
        Some(opencode_config())
    }

    fn user_rules(&self) -> &[&str] {
        USER_RULES
    }

    fn user_settings_files(&self) -> &[&str] {
        CONFIG_FILES
    }

    fn extra_skill_dirs(&self) -> &[&str] {
        EXTRA_SKILL_DIRS
    }

    fn cli_name(&self) -> Option<&str> {
        Some("opencode")
    }

    fn cli_path_env_var(&self) -> Option<&str> {
        Some("OPENCODE_CLI_PATH")
    }

    fn cli_unavailable_message(&self) -> Option<&str> {
        Some(CLI_UNAVAILABLE_MESSAGE)
    }

    fn env_extra(&self) -> Vec<(&str, &str)> {
        vec![("OPENCODE_DISABLE_AUTOUPDATE", "1")]
    }

    fn login_args(&self) -> &[&str] {
        LOGIN_ARGS
    }

    fn model_error(&self) -> Option<(&str, &str, &str)> {
        Some((
            r#"Model not found: [^"\n]*"#,
            "opencode cannot run the requested model.",
            "Run `opencode models`, pass `--model opencode:<provider>/<model>`, or log in via `opencode auth login`, then retry.",
        ))
    }

    fn session_format(&self) -> Option<Box<dyn SessionFormat>> {
        let cache = Arc::clone(&self.version_cache);
        Some(Box::new(OpenCodeSessionFormat::with_version_fn(
            move || {
                cache
                    .get_or_init(|| probe_cli_version(&OpenCodeHooks::probe_only(), false))
                    .clone()
            },
        )))
    }

    fn config_signals(&self) -> Vec<ConfigSignal> {
        vec![ConfigSignal::regex(
            format!("{AUTH_MARKERS}|invalid x-api-key|api key"),
            AUTH_DIAGNOSIS,
            true,
        )]
    }

    fn user_config_home(&self) -> PathBuf {
        env_dir(XDG_CONFIG_HOME, ".config").join("opencode")
    }

    fn ensure_ready(&self, ctx: &RunContext) -> Result<(), HarnessError> {
        // Validate XDG homes up front so missing dirs fail early (docs/adr/0038).
        for var in [XDG_CONFIG_HOME, XDG_DATA_HOME] {
            if let Ok(raw) = std::env::var(var) {
                let sel = raw.trim();
                if !sel.is_empty() && !expand_tilde(Path::new(sel)).is_dir() {
                    return Err(HarnessError::config(format!(
                        "{var} is set to {sel}, which is not a directory.\n\n\
                         Point {var} at an existing directory or unset it, then rerun."
                    )));
                }
            }
        }
        default_ensure_ready(self, ctx)
    }

    fn user_path(&self, isolated: &Path, ctx: &RunContext) -> PathBuf {
        let data_root = Path::new(&ctx.isolated_home).join(DATA_HOME);
        if let Ok(rel) = isolated.strip_prefix(&data_root) {
            return self.user_data_home().join(rel);
        }
        let home = self.attempt_config_home(ctx);
        if let Ok(rel) = isolated.strip_prefix(&home) {
            return self.user_config_home().join(rel);
        }
        if let Ok(rel) = isolated.strip_prefix(Path::new(&ctx.isolated_home)) {
            return home_dir().join(rel);
        }
        isolated.to_path_buf()
    }

    fn seed_files(&self, ctx: &RunContext) -> Vec<PathBuf> {
        vec![Path::new(&ctx.isolated_home)
            .join(DATA_HOME)
            .join("auth.json")]
    }

    fn prepare(&self, ctx: &RunContext) -> Result<(), HarnessError> {
        if !self.has_wellknown_auth(ctx) {
            return Ok(());
        }
        if !ctx.user_customizations {
            return Err(HarnessError::config(
                "opencode's wellknown login imports remote settings that Caliper cannot \
                 isolate.\n\nRun with --user-customizations or configure API/OAuth \
                 credentials via `opencode auth login`, then retry.",
            ));
        }
        if !ctx.spec_mcp_names.is_empty() || ctx.mcp_servers.as_ref().is_some_and(|m| !m.is_empty())
        {
            return Err(HarnessError::config(
                "opencode's wellknown login imports remote MCP settings that Caliper \
                 cannot merge with declared or ablated mcp: servers.\n\nConfigure \
                 API/OAuth credentials via `opencode auth login` or drop `mcp:`, then retry.",
            ));
        }
        Ok(())
    }

    fn stage_plugins(
        &self,
        ctx: &RunContext,
    ) -> Result<(Vec<String>, IndexMap<String, String>), HarnessError> {
        let real = self.user_config_home();
        let home = self.attempt_config_home(ctx);
        let mut files = Vec::new();
        for spec in USER_DIR_SPECS {
            for &name in spec.names {
                let src = real.join(name);
                if src.is_dir() {
                    let copied = home.join(name);
                    user_layer::copy_user_tree(&src, &copied).map_err(|e| {
                        HarnessError::config(format!(
                            "failed to stage opencode user directory {}: {e}",
                            src.display()
                        ))
                    })?;
                    if !walk_files(&copied, spec.recursive, spec.exts).is_empty() {
                        files.push(format!("{}:{name}/", spec.kind));
                    }
                }
            }
        }
        Ok((files, IndexMap::new()))
    }

    fn command(
        &self,
        ctx: &RunContext,
        planted: Option<&PlantedSession>,
    ) -> Result<CommandSpec, HarnessError> {
        let home = self.attempt_config_home(ctx);
        let model = match ctx.model.as_deref().filter(|s| !s.is_empty()) {
            Some(m) => Some(m.to_string()),
            None => {
                if planted.is_some() {
                    resume_model(&home)?
                } else {
                    None
                }
            }
        };
        let cli = resolve_cli(self, false)?;
        let mut cmd = self.run_argv(&cli, model.as_deref(), true);

        if let Some(p) = planted {
            let icmd = vec![
                cli,
                "import".to_string(),
                p.path.to_string_lossy().into_owned(),
            ];
            let env = self.environment(ctx)?;
            let proc = self.execute(&icmd, &env, Path::new(&ctx.workdir), ctx.timeout, None);
            if proc.cancelled {
                return Err(HarnessError::Cancelled(StepCancelled {
                    phase: "history import".to_string(),
                }));
            }
            if proc.timed_out || proc.returncode != 0 {
                let raw = if !proc.stderr.is_empty() {
                    &proc.stderr
                } else {
                    &proc.stdout
                };
                let said = ansi_re().replace_all(raw, "").trim().to_string();
                let detail = if proc.timed_out {
                    format!(": timed out after {}s", ctx.timeout)
                } else {
                    format!(".\n\nCaliper ran {}:\n  {said}", icmd.join(" "))
                };
                return Err(HarnessError::config(format!(
                    "opencode could not import planted history{detail}"
                )));
            }
            cmd.push("--session".to_string());
            cmd.push(p.id.clone());
        }

        Ok(CommandSpec::new(cmd).with_stdin(ctx.prompt.clone()))
    }

    fn read(&self, proc: &ProcessResult, ctx: &RunContext) -> AgentReport {
        self.read_stream(proc, Some(ctx))
    }

    fn prompt_command(
        &self,
        prompt: &str,
        model: Option<&str>,
    ) -> Result<PromptCall, HarnessError> {
        let cli = resolve_cli(self, true)?;
        let argv = self.run_argv(&cli, model, false);
        Ok(PromptCall::new(argv).with_stdin(prompt))
    }

    fn read_prompt(&self, proc: &ProcessResult) -> AgentReport {
        self.read_stream(proc, None)
    }
}

/// CLI-subprocess backend for the `opencode` coding agent.
pub struct OpenCodeHarness(CliHarness<OpenCodeHooks>);

impl OpenCodeHarness {
    pub fn new(model: Option<&str>, effort: Option<&str>) -> Self {
        Self(CliHarness::new(OpenCodeHooks {
            model: model.map(str::to_string),
            effort: effort.map(str::to_string),
            version_cache: Arc::new(OnceLock::new()),
        }))
    }
}

impl HarnessBackend for OpenCodeHarness {
    fn name(&self) -> &str {
        self.0.name()
    }

    fn model(&self) -> Option<&str> {
        self.0.model()
    }

    fn effort(&self) -> Option<&str> {
        self.0.effort()
    }

    fn supports_mcp(&self) -> bool {
        self.0.supports_mcp()
    }

    fn speaks_modern_mcp(&self) -> bool {
        self.0.speaks_modern_mcp()
    }

    fn mcp_unsupported_hint(&self) -> Option<&str> {
        self.0.mcp_unsupported_hint()
    }

    fn supports_history(&self) -> bool {
        self.0.supports_history()
    }

    fn history_unsupported_hint(&self) -> Option<&str> {
        self.0.history_unsupported_hint()
    }

    fn activation_tool_names(&self) -> HashSet<String> {
        self.0.activation_tool_names()
    }

    fn login_command(&self) -> Option<Vec<String>> {
        self.0.login_command()
    }

    fn cli_version(&self, prompt: bool) -> Option<String> {
        self.0.cli_version(prompt)
    }

    fn prompt_cli_missing(&self) -> bool {
        self.0.prompt_cli_missing()
    }

    fn run(&self, ctx: &RunContext) -> Result<AttemptResult, HarnessError> {
        self.0.run(ctx)
    }

    fn run_prompt(
        &self,
        prompt: &str,
        cwd: &Path,
        timeout: u64,
    ) -> Result<PromptResult, HarnessError> {
        self.0.run_prompt(prompt, cwd, timeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::base::classify_refusal;
    use caliper_core::RefusalKind;
    use serde_json::json;
    use std::collections::BTreeSet;
    use tempfile::TempDir;

    fn dummy_ctx(iso: &Path) -> RunContext {
        RunContext {
            task_id: "t1".to_string(),
            attempt: 1,
            prompt: "p".to_string(),
            skill_refs: Vec::new(),
            model: None,
            timeout: 30,
            isolated_home: iso.to_string_lossy().into_owned(),
            workdir: "/tmp".to_string(),
            extra_path: Vec::new(),
            forbidden_files: Vec::new(),
            mcp_servers: None,
            user_customizations: false,
            spec_mcp_names: BTreeSet::new(),
            spec_skill_names: BTreeSet::new(),
            history: None,
        }
    }

    fn stdout_of(events: &[Value]) -> String {
        events
            .iter()
            .map(|e| serde_json::to_string(e).unwrap())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "unit-test fixture builder for synthetic OpenCode tool events"
    )]
    fn tool_ev(
        tool: &str,
        start: Option<Value>,
        end: Option<Value>,
        pid: Option<&str>,
        cid: Option<&str>,
        compacted: Option<i64>,
        out: Option<&str>,
        err: Option<&str>,
    ) -> Value {
        let mut tm = Map::new();
        if let Some(s) = start {
            tm.insert("start".to_string(), s);
        }
        if let Some(e) = end {
            tm.insert("end".to_string(), e);
        }
        if let Some(c) = compacted {
            tm.insert("compacted".to_string(), json!(c));
        }
        let mut st = Map::new();
        st.insert(
            "status".to_string(),
            json!(if err.is_some() { "error" } else { "completed" }),
        );
        st.insert("time".to_string(), Value::Object(tm));
        if let Some(o) = out {
            st.insert("output".to_string(), json!(o));
        }
        if let Some(e) = err {
            st.insert("error".to_string(), json!(e));
        }
        let mut part = Map::new();
        part.insert("type".to_string(), json!("tool"));
        part.insert("tool".to_string(), json!(tool));
        part.insert("state".to_string(), Value::Object(st));
        if let Some(p) = pid {
            part.insert("id".to_string(), json!(p));
        }
        if let Some(c) = cid {
            part.insert("callID".to_string(), json!(c));
        }
        json!({"type": "tool_use", "part": Value::Object(part), "timestamp": 1000})
    }

    fn assert_approx(actual: Option<f64>, expected: f64) {
        let v = actual.expect("expected Some(f64)");
        assert!((v - expected).abs() < 1e-6, "expected ~{expected}, got {v}");
    }

    #[test]
    fn throttle_in_error_event_is_retried_not_refused() {
        let hooks = OpenCodeHooks::probe_only();
        let tmp = TempDir::new().unwrap();
        let throttled = json!({
            "type": "error",
            "error": {
                "name": "APIError",
                "data": {"message": "slow down", "statusCode": 429}
            }
        });
        let proc = ProcessResult {
            stdout: stdout_of(&[throttled]),
            stderr: String::new(),
            returncode: 1,
            timed_out: false,
            cancelled: false,
            stdout_lines: None,
            end_monotonic: None,
        };
        let rep = hooks.read(&proc, &dummy_ctx(tmp.path()));
        let refusal = classify_refusal(&hooks, &proc, &rep, None).expect("refusal");
        assert_eq!(refusal.kind, RefusalKind::Throttle);
    }

    #[test]
    fn tool_time_sequential_parallel_errored_compaction_and_malformed() {
        let hooks = OpenCodeHooks::probe_only();
        let tmp = TempDir::new().unwrap();
        let ctx = dummy_ctx(tmp.path());

        let seq = vec![
            tool_ev(
                "read",
                Some(json!(0)),
                Some(json!(1250)),
                Some("1"),
                None,
                None,
                Some("ok"),
                None,
            ),
            tool_ev(
                "bash",
                Some(json!(3000)),
                Some(json!(3750)),
                Some("2"),
                None,
                None,
                Some("ok"),
                None,
            ),
        ];
        let rep = hooks.read(
            &ProcessResult {
                stdout: stdout_of(&seq),
                stderr: String::new(),
                returncode: 0,
                timed_out: false,
                cancelled: false,
                stdout_lines: None,
                end_monotonic: None,
            },
            &ctx,
        );
        assert_approx(rep.tool_seconds, 2.0);
        let uses: Vec<_> = rep
            .transcript
            .iter()
            .filter(|t| t.role == "tool_use")
            .collect();
        assert_approx(uses[0].duration_seconds, 1.25);
        assert_approx(uses[1].duration_seconds, 0.75);

        let par = vec![
            tool_ev(
                "bash",
                Some(json!(0)),
                Some(json!(2000)),
                Some("a"),
                None,
                None,
                Some("ok"),
                None,
            ),
            tool_ev(
                "read",
                Some(json!(1000)),
                Some(json!(3500)),
                Some("b"),
                None,
                None,
                Some("ok"),
                None,
            ),
        ];
        let par_rep = hooks.read(
            &ProcessResult {
                stdout: stdout_of(&par),
                stderr: String::new(),
                returncode: 0,
                timed_out: false,
                cancelled: false,
                stdout_lines: None,
                end_monotonic: None,
            },
            &ctx,
        );
        assert_approx(par_rep.tool_seconds, 3.5);

        let dedup = vec![
            tool_ev(
                "bash",
                Some(json!(0)),
                Some(json!(1500)),
                Some("p1"),
                Some("c1"),
                None,
                Some("ok"),
                None,
            ),
            tool_ev(
                "bash",
                Some(json!(5000)),
                Some(json!(7000)),
                Some("p1"),
                Some("c1"),
                Some(9000),
                Some("ok"),
                None,
            ),
            tool_ev(
                "read",
                Some(json!(10000)),
                Some(json!(10500)),
                None,
                Some("c2"),
                None,
                Some("ok"),
                None,
            ),
            tool_ev(
                "read",
                Some(json!(12000)),
                Some(json!(13000)),
                None,
                Some("c2"),
                Some(14000),
                Some("ok"),
                None,
            ),
            tool_ev("read", None, None, Some("pu"), None, None, Some("ok"), None),
            tool_ev(
                "read",
                None,
                None,
                Some("pu"),
                None,
                Some(20000),
                Some("ok"),
                None,
            ),
            tool_ev(
                "bash",
                Some(json!(21000)),
                Some(json!(21500)),
                None,
                Some("shared"),
                None,
                Some("ok"),
                None,
            ),
            tool_ev(
                "bash",
                Some(json!(22000)),
                Some(json!(22500)),
                None,
                Some("shared"),
                None,
                Some("ok"),
                None,
            ),
        ];
        let drep = hooks.read(
            &ProcessResult {
                stdout: stdout_of(&dedup),
                stderr: String::new(),
                returncode: 0,
                timed_out: false,
                cancelled: false,
                stdout_lines: None,
                end_monotonic: None,
            },
            &ctx,
        );
        let duses: Vec<_> = drep
            .transcript
            .iter()
            .filter(|t| t.role == "tool_use")
            .collect();
        let names: Vec<_> = duses
            .iter()
            .map(|t| t.tool_name.as_deref().unwrap())
            .collect();
        assert_eq!(names, vec!["bash", "read", "read", "bash", "bash"]);
        assert_approx(duses[0].duration_seconds, 1.5);
        assert_approx(duses[1].duration_seconds, 0.5);
        assert_eq!(duses[2].duration_seconds, None);
        assert_approx(duses[3].duration_seconds, 0.5);
        assert_approx(duses[4].duration_seconds, 0.5);
        assert_eq!(
            drep.transcript
                .iter()
                .filter(|t| t.role == "tool_result")
                .count(),
            5
        );
        assert_approx(drep.tool_seconds, 3.0);

        // Zero-tool timed vs untimed vs error vs malformed
        let live_zero = hooks.read_prompt(&ProcessResult {
            stdout: stdout_of(&[json!({"type": "text", "part": {"text": "Hi"}})]),
            stderr: String::new(),
            returncode: 0,
            timed_out: false,
            cancelled: false,
            stdout_lines: Some(vec![(
                1.0,
                r#"{"type":"text","part":{"text":"Hi"}}"#.to_string(),
            )]),
            end_monotonic: Some(1.5),
        });
        assert_eq!(live_zero.tool_seconds, Some(0.0));

        let err_only = hooks.read_prompt(&ProcessResult {
            stdout: stdout_of(&[json!({"type": "error", "timestamp": 1000, "error": {"name": "E", "data": {"message": "boom"}}})]),
            stderr: String::new(),
            returncode: 1,
            timed_out: false,
            cancelled: false,
            stdout_lines: None,
            end_monotonic: None,
        });
        assert_eq!(err_only.tool_seconds, None);

        let bad = vec![
            tool_ev(
                "r",
                Some(json!(true)),
                Some(json!(2000)),
                None,
                None,
                None,
                Some("ok"),
                None,
            ),
            tool_ev(
                "r",
                Some(json!(3000)),
                Some(json!(2000)),
                None,
                None,
                None,
                Some("ok"),
                None,
            ),
            tool_ev(
                "r",
                Some(json!(1000)),
                None,
                None,
                None,
                None,
                Some("ok"),
                None,
            ),
        ];
        let brep = hooks.read(
            &ProcessResult {
                stdout: stdout_of(&bad),
                stderr: String::new(),
                returncode: 0,
                timed_out: false,
                cancelled: false,
                stdout_lines: None,
                end_monotonic: None,
            },
            &ctx,
        );
        assert_eq!(brep.tool_seconds, None);
        assert!(brep
            .transcript
            .iter()
            .filter(|t| t.role == "tool_use")
            .all(|t| t.duration_seconds.is_none()));
    }

    #[test]
    fn v2_config_normalization_preserves_v1_servers_named_servers() {
        let raw = json!({
            "mcp": {
                "servers": {"type": "local", "command": ["v1-named-servers"]}
            },
            "permission": "allow",
            "model": {"providerID": "local", "model": "v2"},
            "skills": ["/dir-one", "https://example.com/skill"],
            "agents": {
                "reviewer": {
                    "system": "Review carefully.",
                    "model": {"providerID": "openai", "model": "gpt-6.1-terra"}
                }
            },
            "commands": {
                "ship": {
                    "template": "Ship it.",
                    "model": {"providerID": "openai", "model": "gpt-6.1-mini"}
                }
            }
        });
        let norm = normalize_config(raw.as_object().unwrap().clone());
        assert_eq!(
            norm["mcp"],
            json!({"servers": {"type": "local", "command": ["v1-named-servers"]}})
        );
        assert_eq!(norm["permission"], json!({"*": "allow"}));
        assert_eq!(norm["model"], json!("local/v2"));
        assert_eq!(
            norm["skills"],
            json!({"paths": ["/dir-one"], "urls": ["https://example.com/skill"]})
        );
        assert!(!norm.contains_key("agents"));
        assert_eq!(
            norm["agent"]["reviewer"],
            json!({"prompt": "Review carefully.", "model": "openai/gpt-6.1-terra"})
        );
        assert!(!norm.contains_key("commands"));
        assert_eq!(
            norm["command"]["ship"]["model"],
            json!("openai/gpt-6.1-mini")
        );
    }

    #[test]
    fn db_model_reads_assistant_rows_and_skips_planted() {
        let tmp = TempDir::new().unwrap();
        let db = tmp.path().join("opencode.db");
        let py = if cfg!(windows) { "python" } else { "python3" };
        let init_script = format!(
            "import json, sqlite3\n\
             con = sqlite3.connect({:?})\n\
             con.execute('CREATE TABLE message (id text, session_id text, time_created integer, time_updated integer, data text)')\n\
             rows = [\n\
               ('m1', 'ses_1', 1, 1, json.dumps({{'role': 'assistant', 'providerID': 'caliper', 'modelID': 'planted'}})),\n\
               ('m2', 'ses_1', 2, 2, json.dumps({{'role': 'user', 'providerID': 'wrong', 'modelID': 'u'}})),\n\
               ('m3', 'ses_1', 3, 3, json.dumps({{'role': 'assistant', 'providerID': 'openai', 'modelID': 'gpt-6', 'variant': 'low'}})),\n\
               ('m4', 'ses_other', 99, 99, json.dumps({{'role': 'assistant', 'providerID': 'anthropic', 'modelID': 'other'}})),\n\
             ]\n\
             con.executemany('INSERT INTO message VALUES (?, ?, ?, ?, ?)', rows)\n\
             con.commit(); con.close()\n",
            db.to_string_lossy()
        );
        let st = std::process::Command::new(py)
            .args(["-c", &init_script])
            .status()
            .expect("python3 available");
        assert!(st.success());

        assert_eq!(
            db_model(&db, Some("ses_1")),
            Some("openai/gpt-6".to_string())
        );
        assert_eq!(db_model(&db, None), Some("anthropic/other".to_string()));
        assert_eq!(db_model(&db, Some("ses_missing")), None);
    }
}
