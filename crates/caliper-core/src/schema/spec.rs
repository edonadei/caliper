//! Eval spec (`.eval.yaml`) and planted history schemas and loader.

use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use indexmap::IndexMap;
use regex::Regex;
use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, VariantAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use thiserror::Error;

use crate::backends::{is_effort_word, is_valid_backend, normalize_backend, DEFAULT_BACKEND};

/// Default value for `user_customizations` when neither CLI flag nor spec sets it (docs/adr/0028).
pub const DEFAULT_USER_CUSTOMIZATIONS: bool = true;

/// Errors produced when reading, parsing, or validating an eval spec or planted history.
///
/// Mirrors Python's `UnreadableSpec` vs `pydantic.ValidationError` boundary.
#[derive(Debug, Error)]
pub enum SpecError {
    /// File could not be read, spec name is unusable, YAML is malformed/duplicate, or
    /// legacy migration keys (`skill:`, `judge:`) are present.
    #[error("{0}")]
    Unreadable(String),

    /// Parsed YAML violated schema constraints, regex syntax, or referenced files.
    #[error("{0}")]
    Validation(String),
}

impl SpecError {
    pub fn is_unreadable(&self) -> bool {
        matches!(self, Self::Unreadable(_))
    }

    pub fn is_validation(&self) -> bool {
        matches!(self, Self::Validation(_))
    }
}

/// Split `s` at the last occurrence of ASCII byte `needle` (`needle < 0x80`).
fn rsplit_once_ascii(s: &str, needle: u8) -> Option<(&str, &str)> {
    let bytes = s.as_bytes();
    let mut i = bytes.len();
    while i > 0 {
        i -= 1;
        if bytes[i] == needle {
            return Some((&s[..i], &s[i + 1..]));
        }
    }
    None
}

/// Split `s` at the first occurrence of ASCII byte `needle` (`needle < 0x80`).
fn split_once_ascii(s: &str, needle: u8) -> Option<(&str, &str)> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == needle {
            return Some((&s[..i], &s[i + 1..]));
        }
        i += 1;
    }
    None
}

/// Parse `[backend][:model][@effort]` into `(backend, model, effort)` (docs/adr/0045).
pub fn parse_target(value: &str) -> (Option<String>, Option<String>, Option<String>) {
    let mut target = value;
    let mut effort = None;
    if let Some((head, word)) = rsplit_once_ascii(value, b'@') {
        if is_effort_word(word) || is_valid_backend(normalize_backend(head)) {
            target = head;
            effort = (!word.is_empty()).then(|| word.to_string());
        }
    }
    if let Some((backend, model)) = split_once_ascii(target, b':') {
        let norm = normalize_backend(backend);
        return (
            (!norm.is_empty()).then(|| norm.to_string()),
            (!model.is_empty()).then(|| model.to_string()),
            effort,
        );
    }
    let norm = normalize_backend(target);
    if is_valid_backend(norm) {
        return (Some(norm.to_string()), None, effort);
    }
    (
        None,
        (!target.is_empty()).then(|| target.to_string()),
        effort,
    )
}

/// Resolve an `assert:` value to a `.py` path beside `spec_dir`, or `None` for inline Python.
pub fn assert_script_path(raw: &str, spec_dir: &Path) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.contains('\n') || !trimmed.ends_with(".py") {
        None
    } else {
        Some(spec_dir.join(trimmed))
    }
}

/// Derive a spec's logical name from its filename (stripping `.yaml`/`.yml` and `.eval`).
pub fn spec_name(path: &Path) -> String {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_else(|| path.file_name().and_then(|s| s.to_str()).unwrap_or(""));
    stem.strip_suffix(".eval").unwrap_or(stem).to_string()
}

/// Return `true` when `name` is a single safe directory component (not empty, `.`, `..`, or path).
pub fn is_usable_spec_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..") && !name.bytes().any(|b| b == b'/' || b == b'\\')
}

fn first_duplicate<'a>(values: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    let mut seen = HashSet::new();
    values.into_iter().find(|&val| !seen.insert(val))
}

fn yaml_kind(value: &serde_yaml::Value) -> &'static str {
    match value {
        serde_yaml::Value::Null => "nothing",
        serde_yaml::Value::String(_) => "a string",
        serde_yaml::Value::Number(_) => "a number",
        serde_yaml::Value::Bool(_) => "a boolean",
        serde_yaml::Value::Sequence(_) => "a list",
        serde_yaml::Value::Mapping(_) => "a mapping",
        serde_yaml::Value::Tagged(tagged) => yaml_kind(&tagged.value),
    }
}

// ---------------------------------------------------------------------------
// Unique-key YAML parser (matching Python `_UniqueKeyLoader`)
// ---------------------------------------------------------------------------

fn format_yaml_key(key: &serde_yaml::Value) -> String {
    match key {
        serde_yaml::Value::String(s) => format!("'{s}'"),
        serde_yaml::Value::Bool(true) => "True".to_string(),
        serde_yaml::Value::Bool(false) => "False".to_string(),
        serde_yaml::Value::Null => "None".to_string(),
        serde_yaml::Value::Number(n) => n.to_string(),
        _ => format!("{key:?}"),
    }
}

fn is_merge_key(key: &serde_yaml::Value) -> bool {
    matches!(key, serde_yaml::Value::String(s) if s == "<<")
}

struct UniqueKeySeed<'a> {
    seen: &'a HashSet<serde_yaml::Value>,
}

impl<'de> DeserializeSeed<'de> for UniqueKeySeed<'_> {
    type Value = serde_yaml::Value;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct KeyVisitor<'a> {
            seen: &'a HashSet<serde_yaml::Value>,
        }

        impl<'a> KeyVisitor<'a> {
            fn finish<E: de::Error>(self, val: serde_yaml::Value) -> Result<serde_yaml::Value, E> {
                if !is_merge_key(&val) && self.seen.contains(&val) {
                    return Err(de::Error::custom(format!(
                        "found duplicate key {}",
                        format_yaml_key(&val)
                    )));
                }
                Ok(val)
            }
        }

        impl<'de> Visitor<'de> for KeyVisitor<'_> {
            type Value = serde_yaml::Value;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a hashable YAML mapping key")
            }

            fn visit_bool<E: de::Error>(self, v: bool) -> Result<Self::Value, E> {
                self.finish(serde_yaml::Value::Bool(v))
            }

            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                self.finish(serde_yaml::Value::Number(v.into()))
            }

            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                self.finish(serde_yaml::Value::Number(v.into()))
            }

            fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
                self.finish(serde_yaml::Value::Number(v.into()))
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                self.finish(serde_yaml::Value::String(v.to_owned()))
            }

            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                self.finish(serde_yaml::Value::String(v))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                self.finish(serde_yaml::Value::Null)
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                self.finish(serde_yaml::Value::Null)
            }

            fn visit_some<D: Deserializer<'de>>(
                self,
                deserializer: D,
            ) -> Result<Self::Value, D::Error> {
                UniqueKeySeed { seen: self.seen }.deserialize(deserializer)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<de::IgnoredAny>()?.is_some() {}
                Err(de::Error::custom("found unhashable key"))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map
                    .next_entry::<de::IgnoredAny, de::IgnoredAny>()?
                    .is_some()
                {}
                Err(de::Error::custom("found unhashable key"))
            }

            fn visit_enum<A: de::EnumAccess<'de>>(self, data: A) -> Result<Self::Value, A::Error> {
                let (_tag, variant) = data.variant::<String>()?;
                variant.newtype_variant_seed(UniqueKeySeed { seen: self.seen })
            }
        }

        deserializer.deserialize_any(KeyVisitor { seen: self.seen })
    }
}

struct UniqueYamlValue(serde_yaml::Value);

impl<'de> Deserialize<'de> for UniqueYamlValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ValueVisitor;

        impl<'de> Visitor<'de> for ValueVisitor {
            type Value = UniqueYamlValue;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("any YAML value")
            }

            fn visit_bool<E: de::Error>(self, v: bool) -> Result<Self::Value, E> {
                Ok(UniqueYamlValue(serde_yaml::Value::Bool(v)))
            }

            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(UniqueYamlValue(serde_yaml::Value::Number(v.into())))
            }

            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(UniqueYamlValue(serde_yaml::Value::Number(v.into())))
            }

            fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
                Ok(UniqueYamlValue(serde_yaml::Value::Number(v.into())))
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(UniqueYamlValue(serde_yaml::Value::String(v.to_owned())))
            }

            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(UniqueYamlValue(serde_yaml::Value::String(v)))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(UniqueYamlValue(serde_yaml::Value::Null))
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(UniqueYamlValue(serde_yaml::Value::Null))
            }

            fn visit_some<D: Deserializer<'de>>(
                self,
                deserializer: D,
            ) -> Result<Self::Value, D::Error> {
                UniqueYamlValue::deserialize(deserializer)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut out = Vec::new();
                while let Some(elem) = seq.next_element::<UniqueYamlValue>()? {
                    out.push(elem.0);
                }
                Ok(UniqueYamlValue(serde_yaml::Value::Sequence(out)))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut seen: HashSet<serde_yaml::Value> = HashSet::new();
                let mut mapping = serde_yaml::Mapping::new();
                let mut merges: Vec<serde_yaml::Value> = Vec::new();
                while let Some(key) = map.next_key_seed(UniqueKeySeed { seen: &seen })? {
                    let val = map.next_value::<UniqueYamlValue>()?.0;
                    if is_merge_key(&key) {
                        merges.push(val);
                    } else {
                        seen.insert(key.clone());
                        mapping.insert(key, val);
                    }
                }
                for merge_val in merges {
                    apply_merge_into::<A::Error>(&mut mapping, merge_val)?;
                }
                Ok(UniqueYamlValue(serde_yaml::Value::Mapping(mapping)))
            }

            fn visit_enum<A: de::EnumAccess<'de>>(self, data: A) -> Result<Self::Value, A::Error> {
                let (tag, variant) = data.variant::<String>()?;
                let inner = variant.newtype_variant::<UniqueYamlValue>()?.0;
                let bare = tag.trim_start_matches('!');
                if matches!(bare, "map" | "tag:yaml.org,2002:map") && !inner.is_mapping() {
                    return Err(de::Error::custom("expected a mapping node"));
                }
                if matches!(bare, "seq" | "tag:yaml.org,2002:seq") && !inner.is_sequence() {
                    return Err(de::Error::custom("expected a sequence node"));
                }
                Ok(UniqueYamlValue(inner))
            }
        }

        deserializer.deserialize_any(ValueVisitor)
    }
}

fn apply_merge_into<E: de::Error>(
    mapping: &mut serde_yaml::Mapping,
    merge_val: serde_yaml::Value,
) -> Result<(), E> {
    match merge_val {
        serde_yaml::Value::Mapping(src) => {
            for (k, v) in src {
                mapping.entry(k).or_insert(v);
            }
            Ok(())
        }
        serde_yaml::Value::Sequence(items) => {
            for item in items {
                match item {
                    serde_yaml::Value::Mapping(src) => {
                        for (k, v) in src {
                            mapping.entry(k).or_insert(v);
                        }
                    }
                    _ => return Err(de::Error::custom("expected a mapping in merge sequence")),
                }
            }
            Ok(())
        }
        _ => Err(de::Error::custom(
            "expected a mapping or list of mappings for merge key",
        )),
    }
}

/// Parse a YAML document, rejecting duplicate mapping keys (except `<<` merge keys) and
/// unhashable mapping keys.
pub fn parse_yaml_unique(text: &str) -> Result<serde_yaml::Value, SpecError> {
    let de = serde_yaml::Deserializer::from_str(text);
    UniqueYamlValue::deserialize(de)
        .map(|v| v.0)
        .map_err(|err| SpecError::Unreadable(err.to_string()))
}

// ---------------------------------------------------------------------------
// Planted history (docs/adr/0036)
// ---------------------------------------------------------------------------

/// One planted shell call and its recorded output inside an assistant turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlantedShellCall {
    pub run: String,
    pub output: String,
}

/// Backend-neutral turn of planted history (docs/adr/0036).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlantedTurn {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant: Option<String>,
    #[serde(default)]
    pub shell: Vec<PlantedShellCall>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPlantedTurn {
    #[serde(default)]
    user: Option<String>,
    #[serde(default)]
    assistant: Option<String>,
    #[serde(default)]
    shell: Vec<PlantedShellCall>,
}

impl<'de> Deserialize<'de> for PlantedTurn {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = RawPlantedTurn::deserialize(deserializer)?;
        let turn = PlantedTurn {
            user: raw.user,
            assistant: raw.assistant,
            shell: raw.shell,
        };
        turn.validate().map_err(de::Error::custom)?;
        Ok(turn)
    }
}

impl PlantedTurn {
    pub fn user(text: impl Into<String>) -> Self {
        Self {
            user: Some(text.into()),
            assistant: None,
            shell: Vec::new(),
        }
    }

    pub fn assistant(text: impl Into<String>, shell: Vec<PlantedShellCall>) -> Self {
        Self {
            user: None,
            assistant: Some(text.into()),
            shell,
        }
    }

    /// Parse `/<skill-name> [args]` if this is a user turn opening with a slash command.
    pub fn slash_command(&self) -> Option<(String, String)> {
        static SLASH_RE: OnceLock<Regex> = OnceLock::new();
        let re = SLASH_RE.get_or_init(|| {
            Regex::new(r"(?s)\A/([A-Za-z0-9_.-]+)(?:\s+(.*))?\z").expect("valid regex")
        });
        let text = self.user.as_deref().unwrap_or("").trim();
        let caps = re.captures(text)?;
        let name = caps.get(1)?.as_str().to_string();
        let args = caps
            .get(2)
            .map(|m| m.as_str().trim().to_string())
            .unwrap_or_default();
        Some((name, args))
    }

    /// Validate turn shape invariants.
    pub fn validate(&self) -> Result<(), String> {
        if self.user.is_some() == self.assistant.is_some() {
            return Err("a turn has exactly one of `user:` or `assistant:`".to_string());
        }
        if self.user.is_some() && !self.shell.is_empty() {
            return Err("only an assistant turn can run `shell:` commands".to_string());
        }
        if let Some(ref asst) = self.assistant {
            if asst.trim().is_empty() && self.shell.is_empty() {
                return Err("an assistant turn needs text or `shell:` commands".to_string());
            }
        }
        Ok(())
    }
}

fn read_utf8_file(path: &Path, prefix: &str) -> Result<String, SpecError> {
    let bytes = std::fs::read(path)
        .map_err(|err| SpecError::Unreadable(format!("{prefix}{}: {err}", path.display())))?;
    String::from_utf8(bytes).map_err(|err| {
        SpecError::Unreadable(format!(
            "{prefix}UTF-8 codec can't decode {}: {err}",
            path.display()
        ))
    })
}

/// Load and validate a planted history YAML file.
pub fn load_history(path: &Path) -> Result<Vec<PlantedTurn>, SpecError> {
    if !path.is_file() {
        return Err(SpecError::Validation(format!(
            "history file not found: {}",
            path.display()
        )));
    }
    let prefix = format!("history {}: ", path.display());
    let text =
        read_utf8_file(path, &prefix).map_err(|err| SpecError::Validation(err.to_string()))?;
    let raw =
        parse_yaml_unique(&text).map_err(|err| SpecError::Validation(format!("{prefix}{err}")))?;

    let is_empty_raw = match &raw {
        serde_yaml::Value::Null => true,
        serde_yaml::Value::Sequence(s) => s.is_empty(),
        serde_yaml::Value::Mapping(m) => m.is_empty(),
        serde_yaml::Value::String(s) => s.is_empty(),
        serde_yaml::Value::Bool(false) => true,
        _ => false,
    };
    if is_empty_raw {
        return Err(SpecError::Validation(format!(
            "history {} needs at least one turn",
            path.display()
        )));
    }
    let serde_yaml::Value::Sequence(items) = raw else {
        return Err(SpecError::Validation(format!(
            "history {} must be a list of turns, not {}",
            path.display(),
            yaml_kind(&raw)
        )));
    };

    let mut turns = Vec::with_capacity(items.len());
    for (idx, item) in items.into_iter().enumerate() {
        turns.push(parse_history_turn(idx + 1, item)?);
    }
    if turns[0].user.is_none() {
        return Err(SpecError::Validation(format!(
            "history {} must start with a user turn",
            path.display()
        )));
    }
    Ok(turns)
}

fn parse_history_turn(label: usize, val: serde_yaml::Value) -> Result<PlantedTurn, SpecError> {
    let serde_yaml::Value::Mapping(map) = val else {
        return Err(SpecError::Validation(format!(
            "history turn {label}: Input should be a valid mapping"
        )));
    };

    for key in map.keys() {
        let key_str = key.as_str().unwrap_or("");
        if !matches!(key_str, "user" | "assistant" | "shell") {
            let shown = key
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| format_yaml_key(key));
            return Err(SpecError::Validation(format!(
                "history turn {label}: unknown key `{shown}`"
            )));
        }
    }

    let user = extract_opt_string(&map, "user", &format!("history turn {label}, user"))?;
    let assistant = extract_opt_string(
        &map,
        "assistant",
        &format!("history turn {label}, assistant"),
    )?;

    let mut shell = Vec::new();
    if let Some(shell_val) = map.get("shell") {
        let serde_yaml::Value::Sequence(calls) = shell_val else {
            return Err(SpecError::Validation(format!(
                "history turn {label}, shell: Input should be a valid list"
            )));
        };
        for (i, call_val) in calls.iter().enumerate() {
            let serde_yaml::Value::Mapping(call_map) = call_val else {
                return Err(SpecError::Validation(format!(
                    "history turn {label}, shell.{i}: Input should be a valid mapping"
                )));
            };
            for key in call_map.keys() {
                let key_str = key.as_str().unwrap_or("");
                if !matches!(key_str, "run" | "output") {
                    let shown = key
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| format_yaml_key(key));
                    return Err(SpecError::Validation(format!(
                        "history turn {label}, shell.{i}: unknown key `{shown}`"
                    )));
                }
            }
            let run = extract_req_string(
                call_map,
                "run",
                &format!("history turn {label}, shell.{i}.run"),
            )?;
            let output = extract_req_string(
                call_map,
                "output",
                &format!("history turn {label}, shell.{i}.output"),
            )?;
            shell.push(PlantedShellCall { run, output });
        }
    }

    let turn = PlantedTurn {
        user,
        assistant,
        shell,
    };
    turn.validate()
        .map_err(|msg| SpecError::Validation(format!("history turn {label}: {msg}")))?;
    Ok(turn)
}

fn extract_opt_string(
    map: &serde_yaml::Mapping,
    key: &str,
    where_label: &str,
) -> Result<Option<String>, SpecError> {
    match map.get(key) {
        None | Some(serde_yaml::Value::Null) => Ok(None),
        Some(serde_yaml::Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(SpecError::Validation(format!(
            "{where_label}: Input should be a valid string"
        ))),
    }
}

fn extract_req_string(
    map: &serde_yaml::Mapping,
    key: &str,
    where_label: &str,
) -> Result<String, SpecError> {
    match map.get(key) {
        None => Err(SpecError::Validation(format!(
            "{where_label}: Field required"
        ))),
        Some(serde_yaml::Value::String(s)) => Ok(s.clone()),
        Some(_) => Err(SpecError::Validation(format!(
            "{where_label}: Input should be a valid string"
        ))),
    }
}

// ---------------------------------------------------------------------------
// GitSkillSource & SkillEntry (docs/adr/0016, docs/adr/0017)
// ---------------------------------------------------------------------------

fn default_skill_path() -> String {
    "SKILL.md".to_string()
}

/// Skill neighbourhood entry fetched from a git repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GitSkillSource {
    pub repo: String,
    #[serde(rename = "ref", default)]
    pub git_ref: Option<String>,
    #[serde(default = "default_skill_path")]
    pub path: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawGitSkillSource {
    repo: String,
    #[serde(rename = "ref", default)]
    git_ref: Option<String>,
    #[serde(default = "default_skill_path")]
    path: String,
}

impl<'de> Deserialize<'de> for GitSkillSource {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = RawGitSkillSource::deserialize(deserializer)?;
        let src = GitSkillSource {
            repo: raw.repo,
            git_ref: raw.git_ref,
            path: raw.path,
        };
        src.validate().map_err(de::Error::custom)?;
        Ok(src)
    }
}

impl GitSkillSource {
    pub fn new(repo: impl Into<String>) -> Self {
        Self {
            repo: repo.into(),
            git_ref: None,
            path: default_skill_path(),
        }
    }

    /// Validate that `path` stays inside the repo checkout on both POSIX and Windows
    /// and points at a `SKILL.md` file.
    pub fn validate(&self) -> Result<(), SpecError> {
        validate_git_skill_path(&self.path)
    }
}

fn validate_git_skill_path(value: &str) -> Result<(), SpecError> {
    let mut chars = value.chars();
    let has_win_drive = chars.next().is_some() && chars.next() == Some(':');
    let has_root = value.starts_with('/');
    let has_backslash = value.contains('\\');
    let posix_parts: Vec<&str> = value
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    let has_parent = posix_parts.contains(&"..");

    if has_backslash || has_win_drive || has_root || has_parent {
        return Err(SpecError::Validation(format!(
            "path '{value}' must stay inside the repo: use relative forward slashes"
        )));
    }
    if posix_parts.last().copied() != Some("SKILL.md") {
        return Err(SpecError::Validation(format!(
            "path '{value}' must point at a SKILL.md file, not a directory"
        )));
    }
    Ok(())
}

/// One entry in `skills:`: either a local path string or a git source mapping.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum SkillEntry {
    Path(String),
    Git(GitSkillSource),
}

impl<'de> Deserialize<'de> for SkillEntry {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct SkillEntryVisitor;

        impl<'de> Visitor<'de> for SkillEntryVisitor {
            type Value = SkillEntry;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a local skill path string or a git skill source mapping")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(SkillEntry::Path(v.to_owned()))
            }

            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(SkillEntry::Path(v))
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                let de = de::value::MapAccessDeserializer::new(map);
                GitSkillSource::deserialize(de).map(SkillEntry::Git)
            }
        }

        deserializer.deserialize_any(SkillEntryVisitor)
    }
}

// ---------------------------------------------------------------------------
// SandboxConfig
// ---------------------------------------------------------------------------

/// Sandbox configuration declared in an eval spec.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct SandboxConfig {
    #[serde(default)]
    pub forbidden_files: Vec<String>,
    #[serde(default)]
    pub extra_path: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSandboxConfig {
    #[serde(default)]
    forbidden_files: Vec<String>,
    #[serde(default)]
    extra_path: Vec<String>,
}

impl<'de> Deserialize<'de> for SandboxConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = RawSandboxConfig::deserialize(deserializer)?;
        let cfg = SandboxConfig {
            forbidden_files: raw.forbidden_files,
            extra_path: raw.extra_path,
        };
        cfg.validate().map_err(de::Error::custom)?;
        Ok(cfg)
    }
}

impl SandboxConfig {
    /// Validate that every `forbidden_files` pattern compiles under `fancy_regex`.
    pub fn validate(&self) -> Result<(), SpecError> {
        for (index, pattern) in self.forbidden_files.iter().enumerate() {
            if let Err(err) = fancy_regex::Regex::new(pattern) {
                return Err(SpecError::Validation(format!(
                    "forbidden_files[{index}] is not a valid regex: '{pattern}' ({err})"
                )));
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// McpServer (docs/adr/0009, docs/adr/0011)
// ---------------------------------------------------------------------------

fn default_mcp_transport() -> String {
    "stdio".to_string()
}

/// Declared MCP server: local `stdio` or remote `http`/`sse`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct McpServer {
    #[serde(rename = "type")]
    pub transport: String,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env: IndexMap<String, String>,
    pub url: Option<String>,
    pub headers: IndexMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawMcpServer {
    #[serde(rename = "type", default = "default_mcp_transport")]
    transport: String,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: IndexMap<String, String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    headers: IndexMap<String, String>,
}

impl<'de> Deserialize<'de> for McpServer {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = RawMcpServer::deserialize(deserializer)?;
        let server = McpServer {
            transport: raw.transport,
            command: raw.command,
            args: raw.args,
            env: raw.env,
            url: raw.url,
            headers: raw.headers,
        };
        server.validate().map_err(de::Error::custom)?;
        Ok(server)
    }
}

impl McpServer {
    /// Construct a `stdio` MCP server with empty `args` and `env`.
    pub fn stdio(command: impl Into<String>) -> Self {
        Self {
            transport: "stdio".to_string(),
            command: Some(command.into()),
            args: Vec::new(),
            env: IndexMap::new(),
            url: None,
            headers: IndexMap::new(),
        }
    }

    /// Construct a remote (`http` or `sse`) MCP server with empty `headers`.
    pub fn remote(transport: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            transport: transport.into(),
            command: None,
            args: Vec::new(),
            env: IndexMap::new(),
            url: Some(url.into()),
            headers: IndexMap::new(),
        }
    }

    pub fn is_remote(&self) -> bool {
        matches!(self.transport.as_str(), "http" | "sse")
    }

    pub fn validate(&self) -> Result<(), SpecError> {
        if !matches!(self.transport.as_str(), "stdio" | "http" | "sse") {
            return Err(SpecError::Validation(format!(
                "invalid MCP server type '{}': must be one of http, sse, stdio",
                self.transport
            )));
        }
        if self.is_remote() {
            let label = format!("remote MCP server (type: {})", self.transport);
            if self.url.as_deref().unwrap_or("").trim().is_empty() {
                return Err(SpecError::Validation(format!(
                    "{label} requires a non-empty url"
                )));
            }
            let mut stray = Vec::new();
            if self.command.is_some() {
                stray.push("command");
            }
            if !self.args.is_empty() {
                stray.push("args");
            }
            if !self.env.is_empty() {
                stray.push("env");
            }
            if !stray.is_empty() {
                return Err(SpecError::Validation(format!(
                    "{label} cannot set {}: those are stdio-only fields",
                    stray.join(", ")
                )));
            }
        } else {
            let label = "stdio MCP server";
            if self.command.as_deref().unwrap_or("").trim().is_empty() {
                return Err(SpecError::Validation(format!(
                    "{label} requires a non-empty command"
                )));
            }
            let mut stray = Vec::new();
            if self.url.is_some() {
                stray.push("url");
            }
            if !self.headers.is_empty() {
                stray.push("headers");
            }
            if !stray.is_empty() {
                return Err(SpecError::Validation(format!(
                    "{label} cannot set {}: those are remote-only (type: http / sse) fields",
                    stray.join(", ")
                )));
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// TaskSpec
// ---------------------------------------------------------------------------

/// One evaluation task inside an `.eval.yaml` spec.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TaskSpec {
    #[serde(default)]
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub history: Option<String>,
    pub prompt: String,
    #[serde(default)]
    pub expect: Option<String>,
    #[serde(rename = "assert", default)]
    pub assert_script: Option<String>,
    #[serde(default)]
    pub activates: Option<Vec<String>>,
    #[serde(default)]
    pub setup: Option<String>,
    #[serde(default)]
    pub cleanup: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTaskSpec {
    #[serde(default)]
    id: String,
    name: String,
    #[serde(default)]
    history: Option<String>,
    prompt: String,
    #[serde(default)]
    expect: Option<String>,
    #[serde(rename = "assert", alias = "assert_script", default)]
    assert_script: Option<String>,
    #[serde(default)]
    activates: Option<Vec<String>>,
    #[serde(default)]
    setup: Option<String>,
    #[serde(default)]
    cleanup: Option<String>,
}

impl<'de> Deserialize<'de> for TaskSpec {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = RawTaskSpec::deserialize(deserializer)?;
        let task = TaskSpec {
            id: raw.id,
            name: raw.name,
            history: raw.history,
            prompt: raw.prompt,
            expect: raw.expect,
            assert_script: raw.assert_script,
            activates: raw.activates,
            setup: raw.setup,
            cleanup: raw.cleanup,
        };
        task.validate(None).map_err(de::Error::custom)?;
        Ok(task)
    }
}

impl TaskSpec {
    /// Load this task's planted history relative to `spec_dir`, if declared.
    pub fn planted_history(&self, spec_dir: &Path) -> Result<Option<Vec<PlantedTurn>>, SpecError> {
        match &self.history {
            Some(path) if !path.is_empty() => Ok(Some(load_history(&spec_dir.join(path.trim()))?)),
            _ => Ok(None),
        }
    }

    /// Validate task invariants and (when `spec_dir` is provided) referenced files.
    pub fn validate(&self, spec_dir: Option<&Path>) -> Result<(), SpecError> {
        for (key, value) in [
            ("expect", self.expect.as_deref()),
            ("assert", self.assert_script.as_deref()),
            ("history", self.history.as_deref()),
        ] {
            if let Some(val) = value {
                if val.trim().is_empty() {
                    return Err(SpecError::Validation(format!("`{key}:` is blank")));
                }
            }
        }
        if let Some(dir) = spec_dir {
            if let Some(ref hist) = self.history {
                if !hist.is_empty() {
                    load_history(&dir.join(hist.trim()))?;
                }
            }
            if let Some(ref script) = self.assert_script {
                if let Some(path) = assert_script_path(script, dir) {
                    if !path.is_file() {
                        return Err(SpecError::Validation(format!(
                            "assert script not found: {}",
                            path.display()
                        )));
                    }
                }
            }
        }
        let has_expect = self.expect.as_deref().is_some_and(|s| !s.is_empty());
        let has_assert = self.assert_script.as_deref().is_some_and(|s| !s.is_empty());
        if !has_expect && !has_assert && self.activates.is_none() {
            return Err(SpecError::Validation(format!(
                "Task '{}' must have at least one of: expect, assert, activates",
                self.name
            )));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// EvalSpec
// ---------------------------------------------------------------------------

/// Top-level `.eval.yaml` evaluation specification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EvalSpec {
    pub skills: Vec<SkillEntry>,
    pub sandbox: SandboxConfig,
    pub mcp: IndexMap<String, McpServer>,
    pub user_customizations: Option<bool>,
    pub tasks: Vec<TaskSpec>,
    /// Whether the `mcp:` key was explicitly present in the spec YAML
    /// (matching Python `"mcp" in spec.model_fields_set`).
    #[serde(skip)]
    pub has_mcp_field: bool,
}

fn deserialize_present_mcp_map<'de, D>(
    deserializer: D,
) -> Result<Option<IndexMap<String, McpServer>>, D::Error>
where
    D: Deserializer<'de>,
{
    struct McpMapVisitor;

    impl<'de> Visitor<'de> for McpMapVisitor {
        type Value = Option<IndexMap<String, McpServer>>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a mapping of MCP server names to server configurations")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut out = IndexMap::new();
            while let Some((k, v)) = map.next_entry::<String, McpServer>()? {
                out.insert(k, v);
            }
            Ok(Some(out))
        }
    }

    deserializer.deserialize_any(McpMapVisitor)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEvalSpec {
    #[serde(default)]
    skills: Vec<SkillEntry>,
    #[serde(default)]
    sandbox: SandboxConfig,
    #[serde(default, deserialize_with = "deserialize_present_mcp_map")]
    mcp: Option<IndexMap<String, McpServer>>,
    #[serde(default)]
    user_customizations: Option<bool>,
    tasks: Vec<TaskSpec>,
}

impl<'de> Deserialize<'de> for EvalSpec {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = RawEvalSpec::deserialize(deserializer)?;
        let (has_mcp_field, mcp) = match raw.mcp {
            Some(map) => (true, map),
            None => (false, IndexMap::new()),
        };
        let mut spec = EvalSpec {
            skills: raw.skills,
            sandbox: raw.sandbox,
            mcp,
            user_customizations: raw.user_customizations,
            tasks: raw.tasks,
            has_mcp_field,
        };
        spec.validate(None).map_err(de::Error::custom)?;
        Ok(spec)
    }
}

fn is_valid_mcp_server_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

impl EvalSpec {
    /// Validate all spec-level invariants, auto-assign missing task IDs, and check file refs
    /// when `spec_dir` is provided.
    pub fn validate(&mut self, spec_dir: Option<&Path>) -> Result<(), SpecError> {
        for entry in &self.skills {
            if let SkillEntry::Git(src) = entry {
                src.validate()?;
            }
        }
        self.sandbox.validate()?;
        for (name, server) in &self.mcp {
            if !is_valid_mcp_server_name(name) {
                return Err(SpecError::Validation(format!(
                    "invalid MCP server name '{name}': must match [A-Za-z0-9_-]+"
                )));
            }
            server.validate()?;
        }
        if self.tasks.is_empty() {
            return Err(SpecError::Validation(
                "a spec needs at least one task".to_string(),
            ));
        }
        if let Some(dup) = first_duplicate(self.tasks.iter().map(|t| t.name.as_str())) {
            return Err(SpecError::Validation(format!(
                "two tasks are named '{dup}': task names must be unique"
            )));
        }
        for (index, task) in self.tasks.iter_mut().enumerate() {
            if task.id.is_empty() {
                task.id = format!("task-{:03}", index + 1);
            }
            task.validate(spec_dir)?;
        }
        if let Some(dup_id) = first_duplicate(self.tasks.iter().map(|t| t.id.as_str())) {
            return Err(SpecError::Validation(format!(
                "two tasks have the id '{dup_id}'"
            )));
        }
        Ok(())
    }
}

/// Parse and validate a spec from raw YAML text, with optional `spec_dir` for file checks.
pub fn parse_spec_str(text: &str, spec_dir: Option<&Path>) -> Result<EvalSpec, SpecError> {
    let mut raw = parse_yaml_unique(text)?;
    if raw.is_null() {
        return Err(SpecError::Unreadable(
            "the spec is empty: it needs at least a `tasks:` list".to_string(),
        ));
    }
    let Some(map) = raw.as_mapping_mut() else {
        return Err(SpecError::Unreadable(format!(
            "the spec must be a mapping with a `tasks:` list, not {}",
            yaml_kind(&raw)
        )));
    };

    let skill_map = map.get("skill").and_then(serde_yaml::Value::as_mapping);
    let mut bad = Vec::new();
    if let Some(sm) = skill_map {
        for key in ["backend", "model"] {
            if sm.contains_key(key) {
                bad.push(format!("  - skill.{key} (use --model)"));
            }
        }
    }
    if map.contains_key("judge") {
        bad.push("  - judge (use --judge-model)".to_string());
    }
    if !bad.is_empty() {
        let mut lines = vec![format!(
            "Engine fields moved to runtime flags (default: {DEFAULT_BACKEND}). Delete:"
        )];
        lines.extend(bad);
        return Err(SpecError::Unreadable(lines.join("\n")));
    }
    if map.contains_key("skill") {
        let hint = skill_map
            .and_then(|sm| sm.get("path"))
            .and_then(serde_yaml::Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("./SKILL.md");
        return Err(SpecError::Unreadable(format!(
            "`skill:` was replaced by `skills:` (a list of skill paths). Replace with:\n\nskills:\n  - {hint}"
        )));
    }

    if let Some(tasks_val) = map.get("tasks") {
        if !tasks_val.is_sequence() {
            return Err(SpecError::Unreadable(format!(
                "`tasks:` must be a list of tasks, not {}",
                yaml_kind(tasks_val)
            )));
        }
    }

    if let Some(serde_yaml::Value::Sequence(tasks)) = map.get_mut("tasks") {
        for (idx, task) in tasks.iter_mut().enumerate() {
            let index = idx + 1;
            if let Some(task_map) = task.as_mapping_mut() {
                task_map.insert(
                    serde_yaml::Value::String("id".to_string()),
                    serde_yaml::Value::String(format!("task-{index:03}")),
                );
            } else {
                return Err(SpecError::Unreadable(format!(
                    "task {index} must be a mapping with `name:` and `prompt:`, not {} ({task:?})",
                    yaml_kind(task)
                )));
            }
        }
    }

    let mut spec: EvalSpec =
        serde_yaml::from_value(raw).map_err(|err| SpecError::Validation(err.to_string()))?;
    spec.validate(spec_dir)?;
    Ok(spec)
}

/// Load and validate an `.eval.yaml` spec file from disk.
pub fn load_spec(path: &Path) -> Result<EvalSpec, SpecError> {
    if !is_usable_spec_name(&spec_name(path)) {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        return Err(SpecError::Unreadable(format!(
            "'{name}' gives no usable spec name; rename to <name>.eval.yaml"
        )));
    }
    let text = read_utf8_file(path, "")?;
    let spec_dir = path.parent().unwrap_or_else(|| Path::new(""));
    parse_spec_str(&text, Some(spec_dir))
}
