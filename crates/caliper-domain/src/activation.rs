//! Observe which skills an agent activated in a transcript (docs/adr/0014).

use std::collections::BTreeSet;

use caliper_core::ConversationTurn;
use fancy_regex::{NoExpand, Regex};
use indexmap::IndexMap;
use serde_json::{Map, Value};

const MAX_WALK_DEPTH: usize = 5;
const DEDICATED_SKILL_KEYS: [&str; 3] = ["skill", "name", "skill_name"];

fn path_pattern(suffix: &str) -> Regex {
    let body = suffix
        .trim_matches('/')
        .split('/')
        .map(fancy_regex::escape)
        .collect::<Vec<_>>()
        .join(r"[/\\]");
    let raw = format!(r#"(?:^|[/\\\s"']){body}(?!\.?[\w/\\-])"#);
    Regex::new(&raw).expect("escaped path pattern must compile")
}

fn skill_patterns<'a>(names: impl IntoIterator<Item = &'a str>) -> IndexMap<String, Regex> {
    let mut out = IndexMap::new();
    for name in names {
        out.insert(name.to_string(), path_pattern(&format!("{name}/SKILL.md")));
    }
    out
}

fn collect_strings_from_map(map: &Map<String, Value>, out: &mut Vec<String>) {
    // Top-level tool_input map is depth 0; its values begin at depth 1.
    for val in map.values() {
        collect_strings(val, 1, out);
    }
}

fn collect_strings(val: &Value, depth: usize, out: &mut Vec<String>) {
    if depth > MAX_WALK_DEPTH {
        return;
    }
    match val {
        Value::String(s) => out.push(s.clone()),
        Value::Object(map) => {
            for v in map.values() {
                collect_strings(v, depth + 1, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_strings(item, depth + 1, out);
            }
        }
        _ => {}
    }
}

/// Detects declared, user, plugin, and built-in skill activations from a transcript.
#[derive(Debug, Clone)]
pub struct ActivationDetector {
    tool_names: BTreeSet<String>,
    patterns: IndexMap<String, Regex>,
}

impl ActivationDetector {
    pub fn new<N, T>(names: N, tool_names: T) -> Self
    where
        N: IntoIterator,
        N::Item: AsRef<str>,
        T: IntoIterator,
        T::Item: AsRef<str>,
    {
        let mut patterns = IndexMap::new();
        for name in names {
            let s = name.as_ref();
            patterns.insert(s.to_string(), path_pattern(&format!("{s}/SKILL.md")));
        }
        let tool_names = tool_names
            .into_iter()
            .map(|t| t.as_ref().to_string())
            .collect();
        Self {
            tool_names,
            patterns,
        }
    }

    /// Detect activated skills among declared skills plus optional `additional_names`/`additional_paths`.
    ///
    /// Returns `None` when no skills are in scope (neither declared nor additional).
    pub fn detect(
        &self,
        transcript: &[ConversationTurn],
        additional_names: Option<&[String]>,
        additional_paths: Option<&IndexMap<String, String>>,
    ) -> Option<Vec<String>> {
        let mut patterns = self.patterns.clone();
        if let Some(extra_names) = additional_names {
            for name in extra_names {
                patterns.insert(name.clone(), path_pattern(&format!("{name}/SKILL.md")));
            }
        }
        if patterns.is_empty() {
            return None;
        }
        Some(self.scan(transcript, &patterns, additional_paths, true))
    }

    /// Detect built-in skill activations while stripping plugin paths so same-basename
    /// plugin reads are not credited to a built-in namesake.
    pub fn detect_builtin(
        &self,
        transcript: &[ConversationTurn],
        names: Option<&[String]>,
        plugin_paths: Option<&IndexMap<String, String>>,
    ) -> Option<Vec<String>> {
        let names = names?;
        let patterns = skill_patterns(names.iter().map(String::as_str));
        Some(self.scan(transcript, &patterns, plugin_paths, false))
    }

    fn scan(
        &self,
        transcript: &[ConversationTurn],
        patterns: &IndexMap<String, Regex>,
        paths: Option<&IndexMap<String, String>>,
        record_extra: bool,
    ) -> Vec<String> {
        let extra: Vec<(&str, Regex)> = paths
            .map(|map| {
                map.iter()
                    .map(|(name, path)| (name.as_str(), path_pattern(path)))
                    .collect()
            })
            .unwrap_or_default();

        let mut found: BTreeSet<String> = BTreeSet::new();
        let mut strings = Vec::new();

        for turn in transcript {
            let Some(data) = turn.tool_input.as_ref().filter(|m| !m.is_empty()) else {
                continue;
            };
            if let Some(tool_name) = turn.tool_name.as_deref() {
                if self.tool_names.contains(tool_name) {
                    for key in DEDICATED_SKILL_KEYS {
                        if let Some(val) = data
                            .get(key)
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            if patterns.contains_key(val) {
                                found.insert(val.to_string());
                            }
                            break;
                        }
                    }
                }
            }

            strings.clear();
            collect_strings_from_map(data, &mut strings);
            for value in &strings {
                let mut text = value.clone();
                // Strip plugin paths first so same-basename skills are not credited.
                for (name, pat) in &extra {
                    if pat.is_match(&text).unwrap_or(false) {
                        text = pat.replace_all(&text, NoExpand("")).into_owned();
                        if record_extra {
                            found.insert((*name).to_string());
                        }
                    }
                }
                for (name, pat) in patterns {
                    if pat.is_match(&text).unwrap_or(false) {
                        found.insert(name.clone());
                    }
                }
            }
        }

        found.into_iter().collect()
    }
}

/// Exact set comparison between observed and expected skill activations.
///
/// Returns `None` when either side is unobserved or unasserted.
pub fn check_activation(observed: Option<&[String]>, expected: Option<&[String]>) -> Option<bool> {
    let (obs, exp) = (observed?, expected?);
    let obs_in_exp = obs.iter().all(|o| exp.iter().any(|e| e == o));
    let exp_in_obs = exp.iter().all(|e| obs.iter().any(|o| o == e));
    Some(obs_in_exp && exp_in_obs)
}
