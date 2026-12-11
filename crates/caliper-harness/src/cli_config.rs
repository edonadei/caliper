//! Rewrite a backend's CLI config into the attempt's config home and resolve operator config homes.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use caliper_core::RunContext;
use caliper_runtime::write_private;
use serde_json::{Map, Value};

use crate::base::HarnessError;
use crate::mcp::{merge_user_servers, resolve_servers, ResolvedMcpServer};
use crate::path_util::{expand_tilde, home_dir};

/// Standard operator config-home environment variables recognized by Caliper backends.
pub const CLAUDE_CONFIG_DIR: &str = "CLAUDE_CONFIG_DIR";
pub const CODEX_HOME: &str = "CODEX_HOME";
pub const PI_CODING_AGENT_DIR: &str = "PI_CODING_AGENT_DIR";
pub const HERMES_HOME: &str = "HERMES_HOME";
pub const XDG_CONFIG_HOME: &str = "XDG_CONFIG_HOME";
pub const XDG_DATA_HOME: &str = "XDG_DATA_HOME";

/// Return the expanded override directory when `env_var` is set and non-blank.
pub fn selected_config_home(env_var: &str) -> Option<PathBuf> {
    let raw = std::env::var(env_var).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(expand_tilde(Path::new(trimmed)))
    }
}

/// Validate that `env_var`, if set and non-blank, points to an existing directory.
pub fn validate_config_home_dir(
    env_var: &str,
    backend: &str,
) -> Result<Option<PathBuf>, HarnessError> {
    let Some(sel) = selected_config_home(env_var) else {
        return Ok(None);
    };
    if !sel.is_dir() {
        return Err(HarnessError::Configuration(format!(
            "{env_var} is set to {}, which is not a directory.\n\n\
             caliper reads {backend}'s login and config from there, as {backend} \
             itself does. Point {env_var} at your {backend} config home, or unset it \
             to use the default, then rerun caliper.",
            sel.display()
        )));
    }
    Ok(Some(sel))
}

/// Resolve an operator config home from an optional env var or `~/<default_relative>`,
/// refusing non-directory overrides with [`HarnessError::Configuration`].
pub fn resolve_config_home(
    env_var: Option<&str>,
    default_relative: &str,
    backend: &str,
) -> Result<PathBuf, HarnessError> {
    if let Some(var) = env_var {
        if let Some(dir) = validate_config_home_dir(var, backend)? {
            return Ok(dir);
        }
    }
    Ok(home_dir().join(default_relative))
}

/// Serialization format used by a backend's CLI configuration file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    Toml,
    Json,
    Jsonc,
    Yaml,
}

impl Codec {
    pub fn name(self) -> &'static str {
        match self {
            Self::Toml => "TOML",
            Self::Json => "JSON",
            Self::Jsonc => "JSONC",
            Self::Yaml => "YAML",
        }
    }

    /// Parse `text` into a JSON value according to this codec.
    pub fn loads(self, text: &str) -> Result<Value, String> {
        let stripped = text.strip_prefix('\u{feff}').unwrap_or(text);
        match self {
            Self::Toml => {
                let parsed: toml::Value = toml::from_str(stripped).map_err(|e| e.to_string())?;
                Ok(toml_to_json(parsed))
            }
            Self::Json => {
                if stripped.trim().is_empty() {
                    return Ok(Value::Object(Map::new()));
                }
                serde_json::from_str(stripped).map_err(|e| e.to_string())
            }
            Self::Jsonc => loads_jsonc(stripped),
            Self::Yaml => {
                let parsed: serde_yaml::Value =
                    serde_yaml::from_str(stripped).map_err(|e| e.to_string())?;
                yaml_to_json(parsed)
            }
        }
    }

    /// Serialize a top-level object map into UTF-8 text according to this codec.
    pub fn dumps(self, map: &Map<String, Value>) -> Result<String, String> {
        match self {
            Self::Toml => {
                let tbl = json_map_to_toml(map)?;
                toml::to_string_pretty(&toml::Value::Table(tbl)).map_err(|e| e.to_string())
            }
            Self::Json | Self::Jsonc => {
                serde_json::to_string_pretty(map).map_err(|e| e.to_string())
            }
            Self::Yaml => serde_yaml::to_string(map).map_err(|e| e.to_string()),
        }
    }
}

fn loads_jsonc(text: &str) -> Result<Value, String> {
    if text.is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    json5::from_str(text).map_err(|e| e.to_string())
}

fn toml_to_json(val: toml::Value) -> Value {
    match val {
        toml::Value::String(s) => Value::String(s),
        toml::Value::Integer(n) => Value::Number(n.into()),
        toml::Value::Float(f) => serde_json::Number::from_f64(f)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        toml::Value::Boolean(b) => Value::Bool(b),
        toml::Value::Datetime(dt) => Value::String(dt.to_string()),
        toml::Value::Array(items) => Value::Array(items.into_iter().map(toml_to_json).collect()),
        toml::Value::Table(tbl) => {
            let mut map = Map::new();
            for (k, v) in tbl {
                map.insert(k, toml_to_json(v));
            }
            Value::Object(map)
        }
    }
}

fn json_to_toml(val: &Value) -> Result<Option<toml::Value>, String> {
    match val {
        Value::Null => Ok(None),
        Value::Bool(b) => Ok(Some(toml::Value::Boolean(*b))),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(Some(toml::Value::Integer(i)))
            } else if let Some(u) = n.as_u64() {
                if let Ok(i) = i64::try_from(u) {
                    Ok(Some(toml::Value::Integer(i)))
                } else {
                    Ok(Some(toml::Value::Float(u as f64)))
                }
            } else if let Some(f) = n.as_f64() {
                Ok(Some(toml::Value::Float(f)))
            } else {
                Err(format!("unsupported TOML number: {n}"))
            }
        }
        Value::String(s) => Ok(Some(toml::Value::String(s.clone()))),
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                if let Some(v) = json_to_toml(item)? {
                    out.push(v);
                }
            }
            Ok(Some(toml::Value::Array(out)))
        }
        Value::Object(map) => Ok(Some(toml::Value::Table(json_map_to_toml(map)?))),
    }
}

fn json_map_to_toml(
    map: &Map<String, Value>,
) -> Result<toml::map::Map<String, toml::Value>, String> {
    let mut tbl = toml::map::Map::new();
    for (k, v) in map {
        if let Some(tv) = json_to_toml(v)? {
            tbl.insert(k.clone(), tv);
        }
    }
    Ok(tbl)
}

fn yaml_to_json(val: serde_yaml::Value) -> Result<Value, String> {
    serde_json::to_value(val).map_err(|e| e.to_string())
}

fn is_disabled(entry: &Value) -> bool {
    let Some(map) = entry.as_object() else {
        return false;
    };
    map.get("enabled") == Some(&Value::Bool(false))
        || map.get("disabled") == Some(&Value::Bool(true))
}

fn deep_merge(earlier: Map<String, Value>, later: Map<String, Value>) -> Map<String, Value> {
    let mut out = earlier;
    for (k, v) in later {
        match (out.remove(&k), v) {
            (Some(Value::Object(prev)), Value::Object(next)) => {
                out.insert(k, Value::Object(deep_merge(prev, next)));
            }
            (_, next) => {
                out.insert(k, next);
            }
        }
    }
    out
}

pub type McpEntryFn = Arc<dyn Fn(&ResolvedMcpServer) -> Map<String, Value> + Send + Sync>;
pub type PinnedFn = Arc<dyn Fn() -> Map<String, Value> + Send + Sync>;
pub type NormalizeFn = Arc<dyn Fn(Map<String, Value>) -> Map<String, Value> + Send + Sync>;

/// Declarative CLI config spec for a backend (docs/adr/0012, 0020, 0028).
#[derive(Clone)]
pub struct CliConfig {
    pub path: String,
    pub codec: Codec,
    pub connection_keys: HashSet<String>,
    pub servers_key: Option<String>,
    pub dropped_keys: HashSet<String>,
    pub entry: McpEntryFn,
    pub pinned: PinnedFn,
    pub source_paths: Vec<String>,
    pub normalize: NormalizeFn,
}

impl CliConfig {
    /// Construct a `CliConfig` with default `servers_key = Some("mcp_servers")` and default entry rendering.
    pub fn new<I, S>(path: impl Into<String>, codec: Codec, connection_keys: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            path: path.into(),
            codec,
            connection_keys: connection_keys.into_iter().map(Into::into).collect(),
            servers_key: Some("mcp_servers".to_string()),
            dropped_keys: HashSet::new(),
            entry: Arc::new(ResolvedMcpServer::entry),
            pinned: Arc::new(Map::new),
            source_paths: Vec::new(),
            normalize: Arc::new(|cfg| cfg),
        }
    }

    pub fn with_servers_key(mut self, key: impl Into<String>) -> Self {
        self.servers_key = Some(key.into());
        self
    }

    pub fn without_servers(mut self) -> Self {
        self.servers_key = None;
        self
    }

    pub fn with_dropped_keys<I, S>(mut self, keys: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.dropped_keys = keys.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_entry<F>(mut self, f: F) -> Self
    where
        F: Fn(&ResolvedMcpServer) -> Map<String, Value> + Send + Sync + 'static,
    {
        self.entry = Arc::new(f);
        self
    }

    pub fn with_pinned<F>(mut self, f: F) -> Self
    where
        F: Fn() -> Map<String, Value> + Send + Sync + 'static,
    {
        self.pinned = Arc::new(f);
        self
    }

    pub fn with_source_paths<I, S>(mut self, paths: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.source_paths = paths.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_normalize<F>(mut self, f: F) -> Self
    where
        F: Fn(Map<String, Value>) -> Map<String, Value> + Send + Sync + 'static,
    {
        self.normalize = Arc::new(f);
        self
    }

    /// Return the operator source files to merge for `real`.
    pub fn sources(&self, real: &Path) -> Vec<PathBuf> {
        if !self.source_paths.is_empty()
            && real.file_name().and_then(|n| n.to_str()) == Some(self.path.as_str())
        {
            if let Some(parent) = real.parent() {
                return self
                    .source_paths
                    .iter()
                    .map(|n| parent.join(n))
                    .filter(|p| p.is_file())
                    .collect();
            }
        }
        if real.is_file() {
            vec![real.to_path_buf()]
        } else {
            Vec::new()
        }
    }

    /// Write the `0o600` rewritten attempt config copy into `home` (docs/adr/0009, 0028).
    pub fn write(
        &self,
        ctx: &RunContext,
        home: &Path,
        backend: &str,
        real: &Path,
    ) -> Result<(), HarnessError> {
        let mut declared = Map::new();
        if self.servers_key.is_some() {
            for (name, srv) in resolve_servers(ctx.mcp_servers.as_ref())? {
                declared.insert(name, Value::Object((self.entry)(&srv)));
            }
        }
        let pinned = (self.pinned)();
        let sources = self.sources(real);
        if sources.is_empty() && declared.is_empty() && pinned.is_empty() {
            return Ok(());
        }

        let mut cfg = Map::new();
        for src in sources {
            let loaded = self.read_file(&src, Some(backend))?;
            let normalized = (self.normalize)(loaded);
            cfg = deep_merge(cfg, normalized);
        }

        let servers = match self.servers_key {
            Some(ref key) => merge_user_servers(cfg.get(key), &declared, ctx),
            None => Map::new(),
        };

        let mut filtered = Map::new();
        for (k, v) in cfg {
            let keep = ctx.user_customizations || self.connection_keys.contains(&k);
            if keep && !self.dropped_keys.contains(&k) {
                filtered.insert(k, v);
            }
        }

        if !pinned.is_empty() {
            filtered = deep_merge(filtered, pinned);
        }

        if let Some(ref key) = self.servers_key {
            filtered.remove(key);
            if !servers.is_empty() {
                filtered.insert(key.clone(), Value::Object(servers));
            }
        }

        let rendered = self.codec.dumps(&filtered).map_err(|e| {
            HarnessError::Configuration(format!(
                "failed to serialize {backend}'s {} config: {e}",
                self.codec.name()
            ))
        })?;
        write_private(&home.join(&self.path), &rendered).map_err(|e| {
            HarnessError::Configuration(format!(
                "failed to write {backend}'s config at {}: {e}",
                home.join(&self.path).display()
            ))
        })
    }

    fn read_file(
        &self,
        path: &Path,
        backend: Option<&str>,
    ) -> Result<Map<String, Value>, HarnessError> {
        let text = fs::read_to_string(path).map_err(|e| {
            HarnessError::Configuration(format!("failed to read {}: {e}", path.display()))
        })?;
        let loaded = self.codec.loads(&text).map_err(|exc| match backend {
            Some(name) => HarnessError::Configuration(format!(
                "{name}'s config at {} is not valid {} ({exc}).\n\n\
                 caliper copies it into each attempt, and {name} would refuse it \
                 there too. Fix the file, then rerun caliper.",
                path.display(),
                self.codec.name()
            )),
            None => HarnessError::Configuration(format!(
                "config at {} is not valid {}: {exc}",
                path.display(),
                self.codec.name()
            )),
        })?;
        Ok(match loaded {
            Value::Object(map) => map,
            _ => Map::new(),
        })
    }

    /// Read the rewritten config file from `home`, returning an empty map if absent.
    pub fn read(&self, home: &Path) -> Result<Map<String, Value>, HarnessError> {
        let path = home.join(&self.path);
        if path.exists() {
            self.read_file(&path, None)
        } else {
            Ok(Map::new())
        }
    }

    /// Return the enabled MCP server names declared in `home`'s rewritten config.
    pub fn servers(&self, home: &Path) -> HashSet<String> {
        let Some(ref key) = self.servers_key else {
            return HashSet::new();
        };
        let Ok(cfg) = self.read(home) else {
            return HashSet::new();
        };
        let Some(servers) = cfg.get(key).and_then(Value::as_object) else {
            return HashSet::new();
        };
        servers
            .iter()
            .filter(|(_, entry)| !is_disabled(entry))
            .map(|(name, _)| name.clone())
            .collect()
    }
}
