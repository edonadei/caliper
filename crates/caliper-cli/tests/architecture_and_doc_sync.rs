//! Workspace architecture boundaries (ADR 0044) and doc-sync invariants.
//!
//! Ports the structural guarantees of Python's `tests/test_architecture.py` and
//! `tests/test_doc_sync.py` to the 5-crate Rust workspace:
//! - Cargo dependency DAG boundaries and harness seam encapsulation
//! - History refusal hints synced with `supports_history()` across all backends
//! - CLI subcommands, `caliper run` flags, `VALID_BACKENDS`, `Outcome`, `ExitCode`,
//!   `.eval.yaml` keys, and `RunResults`/`UsageTotals`/`RunComparison` JSON fields
//!   synced across `docs/spec-reference.md`, `docs/results.md`, `docs/backends.md`,
//!   `docs/feature-map.md`, `skills/*/REFERENCE.md`, and (when present) `README.md`
//! - ADR numbering/headers/links and `docs/CONTEXT.md` wiki-link integrity.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use caliper_cli::commands::diagnosis::ExitCode;
use caliper_cli::Cli;
use caliper_core::{
    AggregateScore, AttemptRecord, EffortSource, FileSnapshot, HookFailure, HookPhase, Outcome,
    RunComparison, RunMeta, RunResults, SkillDriftRecord, SkillSnapshot, TaskComparison,
    TaskResult, TokenUsage, TranscriptTurn, ERA_INSTALL_AND_DISCOVER, VALID_BACKENDS,
};
use caliper_harness::{get_harness, GENERIC_HISTORY_HINT};
use chrono::{TimeZone, Utc};
use clap::CommandFactory;
use indexmap::IndexMap;
use serde_json::{json, Map, Value};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root must exist")
}

fn read_repo_file(rel: &str) -> String {
    let path = repo_root().join(rel);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()))
}

fn markdown_section(rel: &str, heading: &str) -> String {
    let text = read_repo_file(rel);
    let (_, after) = text
        .split_once(heading)
        .unwrap_or_else(|| panic!("missing heading {heading:?} in {rel}"));
    after
        .split_once("\n#")
        .map(|(sec, _)| sec)
        .unwrap_or(after)
        .to_string()
}

fn is_ident_or_hyphen(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn mentions_flag(text: &str, flag: &str) -> bool {
    let bytes = text.as_bytes();
    let mut start = 0;
    while let Some(pos) = text[start..].find(flag) {
        let abs = start + pos;
        let end = abs + flag.len();
        let before_ok = abs == 0 || !is_ident_or_hyphen(bytes[abs - 1]);
        let after_ok = end == bytes.len() || !is_ident_or_hyphen(bytes[end]);
        if before_ok && after_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn extract_long_flags(text: &str) -> BTreeSet<String> {
    let bytes = text.as_bytes();
    let mut out = BTreeSet::new();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == b'-'
            && bytes[i + 1] == b'-'
            && bytes[i + 2].is_ascii_lowercase()
            && (i == 0 || !is_ident_or_hyphen(bytes[i - 1]))
        {
            let start = i;
            i += 3;
            while i < bytes.len() && is_ident_or_hyphen(bytes[i]) {
                i += 1;
            }
            out.insert(text[start..i].to_string());
        } else {
            i += 1;
        }
    }
    out
}

fn walk_files(dir: &Path, exts: &[&str], out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut sorted: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    sorted.sort();
    for path in sorted {
        if path.is_dir() {
            if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                if matches!(name, "target" | ".git" | "__pycache__" | ".caliper") {
                    continue;
                }
            }
            walk_files(&path, exts, out);
        } else if path.is_file() {
            let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
            if exts.contains(&ext) {
                out.push(path);
            }
        }
    }
}

/// Extract CLI surface from clap: `command_path -> set of --long-flags`.
fn cli_surface() -> BTreeMap<String, BTreeSet<String>> {
    fn walk(cmd: &clap::Command, path: &[String], out: &mut BTreeMap<String, BTreeSet<String>>) {
        let subs: Vec<&clap::Command> = cmd
            .get_subcommands()
            .filter(|sub| sub.get_name() != "help")
            .collect();
        if !subs.is_empty() {
            for sub in subs {
                let mut next = path.to_vec();
                next.push(sub.get_name().to_string());
                walk(sub, &next, out);
            }
        } else if !path.is_empty() {
            let flags: BTreeSet<String> = cmd
                .get_arguments()
                .filter_map(|arg| arg.get_long().map(|l| format!("--{l}")))
                .filter(|f| f != "--help" && f != "--version")
                .collect();
            out.insert(path.join(" "), flags);
        }
    }

    let root = Cli::command();
    let mut surface = BTreeMap::new();
    walk(&root, &[], &mut surface);
    assert!(
        !surface.is_empty(),
        "clap Cli::command() returned no subcommands"
    );
    surface
}

/// Return registered `caliper run` option groups (primary flag -> all flag spellings).
///
/// Mirrors Python Typer's paired boolean flag (`--user-customizations` / `--no-user-customizations`).
fn run_flag_groups() -> BTreeMap<String, BTreeSet<String>> {
    let root = Cli::command();
    let run = root
        .get_subcommands()
        .find(|c| c.get_name() == "run")
        .expect("caliper must register `run` subcommand");
    let raw: BTreeSet<String> = run
        .get_arguments()
        .filter_map(|arg| arg.get_long().map(|l| format!("--{l}")))
        .filter(|f| f != "--help" && f != "--version")
        .collect();
    assert!(!raw.is_empty(), "caliper run has no long flags");

    let mut groups: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for flag in &raw {
        if flag == "--no-user-customizations" && raw.contains("--user-customizations") {
            groups
                .entry("--user-customizations".to_string())
                .or_default()
                .insert(flag.clone());
        } else {
            groups.entry(flag.clone()).or_default().insert(flag.clone());
        }
    }
    groups
}

// ---------------------------------------------------------------------------
// 1. Cargo Workspace DAG Boundaries (ADR 0044)
// ---------------------------------------------------------------------------

#[test]
fn workspace_cargo_dag_enforces_adr_0044_boundaries() {
    let manifest = repo_root().join("Cargo.toml");
    let out = Command::new("cargo")
        .args([
            "metadata",
            "--no-deps",
            "--format-version",
            "1",
            "--manifest-path",
            manifest.to_str().unwrap(),
        ])
        .output()
        .expect("cargo metadata must execute");
    assert!(
        out.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let meta: Value = serde_json::from_slice(&out.stdout).expect("valid cargo metadata JSON");
    let packages = meta["packages"].as_array().expect("packages array");

    let workspace_names: BTreeSet<String> = packages
        .iter()
        .map(|p| p["name"].as_str().unwrap().to_string())
        .collect();
    let expected_crates: BTreeSet<String> = [
        "caliper-core",
        "caliper-domain",
        "caliper-runtime",
        "caliper-harness",
        "caliper-cli",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    assert_eq!(
        workspace_names, expected_crates,
        "workspace crate set changed; update ADR 0044 boundary rules"
    );

    let mut normal_deps: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut ws_deps: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for pkg in packages {
        let name = pkg["name"].as_str().unwrap().to_string();
        let deps = pkg["dependencies"].as_array().unwrap();
        let mut all_normal = BTreeSet::new();
        let mut ws_normal = BTreeSet::new();
        for dep in deps {
            // `kind == null` means normal runtime dependency (excludes dev/build deps).
            if !dep["kind"].is_null() {
                continue;
            }
            let dep_name = dep["name"].as_str().unwrap().to_string();
            if workspace_names.contains(&dep_name) {
                ws_normal.insert(dep_name.clone());
            }
            all_normal.insert(dep_name);
        }
        normal_deps.insert(name.clone(), all_normal);
        ws_deps.insert(name, ws_normal);
    }

    // 1. caliper-core: depends on NO workspace crates; zero CLI/network/process deps.
    assert!(
        ws_deps["caliper-core"].is_empty(),
        "caliper-core must depend on zero workspace crates, found: {:?}",
        ws_deps["caliper-core"]
    );
    for banned in [
        "clap",
        "ureq",
        "tiny_http",
        "ctrlc",
        "indicatif",
        "owo-colors",
        "webbrowser",
        "which",
        "sysinfo",
        "fs2",
        "walkdir",
    ] {
        assert!(
            !normal_deps["caliper-core"].contains(banned),
            "caliper-core must not depend on `{banned}` (ADR 0044)"
        );
    }

    // 2. caliper-domain: depends ONLY on caliper-core; zero subprocess/network/CLI/OS-runtime deps.
    assert_eq!(
        ws_deps["caliper-domain"],
        BTreeSet::from(["caliper-core".to_string()]),
        "caliper-domain may depend ONLY on caliper-core among workspace crates"
    );
    for banned in [
        "clap",
        "ureq",
        "tiny_http",
        "ctrlc",
        "indicatif",
        "owo-colors",
        "webbrowser",
        "which",
        "sysinfo",
        "fs2",
        "walkdir",
        "dirs",
        "tempfile",
        "libc",
    ] {
        assert!(
            !normal_deps["caliper-domain"].contains(banned),
            "caliper-domain must stay pure and not depend on `{banned}` (ADR 0044)"
        );
    }

    // Also verify caliper-domain/src/**/*.rs has zero std::process or std::net usage.
    let mut domain_files = Vec::new();
    walk_files(
        &repo_root().join("crates/caliper-domain/src"),
        &["rs"],
        &mut domain_files,
    );
    assert!(!domain_files.is_empty());
    for file in domain_files {
        let src = fs::read_to_string(&file).unwrap();
        for forbidden in ["std::process", "std::net", "Command::new"] {
            assert!(
                !src.contains(forbidden),
                "{} must stay subprocess/network-free (found `{forbidden}`)",
                file.display()
            );
        }
    }

    // 3. caliper-runtime: depends ONLY on caliper-core; zero CLI/UI deps.
    assert_eq!(
        ws_deps["caliper-runtime"],
        BTreeSet::from(["caliper-core".to_string()]),
        "caliper-runtime may depend ONLY on caliper-core among workspace crates"
    );
    for banned in ["clap", "indicatif", "owo-colors", "webbrowser"] {
        assert!(
            !normal_deps["caliper-runtime"].contains(banned),
            "caliper-runtime must not depend on CLI/UI crate `{banned}`"
        );
    }

    // 4. caliper-harness: never depends on caliper-cli; zero CLI/UI deps.
    assert!(
        !ws_deps["caliper-harness"].contains("caliper-cli"),
        "caliper-harness must never depend on caliper-cli"
    );
    for banned in ["clap", "indicatif", "owo-colors", "webbrowser"] {
        assert!(
            !normal_deps["caliper-harness"].contains(banned),
            "caliper-harness must not depend on CLI/UI crate `{banned}`"
        );
    }

    // 5. caliper-cli is the ONLY workspace crate depending on `clap`.
    let clap_users: Vec<String> = normal_deps
        .iter()
        .filter_map(|(k, deps)| deps.contains("clap").then_some(k.clone()))
        .collect();
    assert_eq!(
        clap_users,
        vec!["caliper-cli".to_string()],
        "caliper-cli must be the ONLY workspace crate depending on `clap`"
    );
}

#[test]
fn harness_backends_stay_private_behind_get_harness_and_never_cross_import() {
    let harness_lib = read_repo_file("crates/caliper-harness/src/lib.rs");
    assert!(
        harness_lib.contains("mod backends;") && !harness_lib.contains("pub mod backends"),
        "crates/caliper-harness/src/lib.rs must keep `mod backends;` private (ADR 0044)"
    );
    assert!(
        harness_lib.contains("pub use backends::get_harness;"),
        "crates/caliper-harness/src/lib.rs must expose `get_harness`"
    );

    let backends_mod = read_repo_file("crates/caliper-harness/src/backends/mod.rs");
    let backend_mod_names: Vec<String> =
        VALID_BACKENDS.iter().map(|b| b.replace('-', "_")).collect();

    for mod_name in &backend_mod_names {
        let file = repo_root().join(format!("crates/caliper-harness/src/backends/{mod_name}.rs"));
        assert!(file.is_file(), "missing backend module {}", file.display());
        assert!(
            backends_mod.contains(&format!("mod {mod_name};")),
            "backends/mod.rs missing private `mod {mod_name};`"
        );
        assert!(
            !backends_mod.contains(&format!("pub mod {mod_name}")),
            "backends/mod.rs must NOT make `mod {mod_name}` public"
        );
        assert!(
            !harness_lib.contains(&format!("backends::{mod_name}")),
            "lib.rs must not re-export concrete backend `{mod_name}`"
        );
    }

    // Peer backend modules must never import one another.
    for mod_name in &backend_mod_names {
        let src = read_repo_file(&format!(
            "crates/caliper-harness/src/backends/{mod_name}.rs"
        ));
        for other in &backend_mod_names {
            if other == mod_name {
                continue;
            }
            for leak in [
                format!("super::{other}"),
                format!("crate::backends::{other}"),
            ] {
                assert!(
                    !src.contains(&leak),
                    "backend `{mod_name}` must not import peer backend `{other}` (`{leak}`)"
                );
            }
        }
    }

    // Non-backend modules in caliper-harness must never reference concrete backend modules.
    let mut harness_files = Vec::new();
    walk_files(
        &repo_root().join("crates/caliper-harness/src"),
        &["rs"],
        &mut harness_files,
    );
    for file in harness_files {
        let rel = file
            .strip_prefix(repo_root())
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        if rel.starts_with("crates/caliper-harness/src/backends/") {
            continue;
        }
        let src = fs::read_to_string(&file).unwrap();
        for mod_name in &backend_mod_names {
            assert!(
                !src.contains(&format!("backends::{mod_name}")),
                "{rel} reaches past get_harness() into backends::{mod_name}"
            );
        }
    }

    // Reporter stays decoupled from commands, clap, and caliper_harness.
    let reporter = read_repo_file("crates/caliper-cli/src/reporter.rs");
    for banned in ["crate::commands", "clap::", "caliper_harness::"] {
        assert!(
            !reporter.contains(banned),
            "crates/caliper-cli/src/reporter.rs must stay decoupled from `{banned}`"
        );
    }
}

#[test]
fn history_refusal_hints_list_every_history_capable_backend() {
    let history_capable: BTreeSet<String> = VALID_BACKENDS
        .iter()
        .filter(|b| get_harness(b, None, None).unwrap().supports_history())
        .map(|b| (*b).to_string())
        .collect();
    assert!(!history_capable.is_empty());

    let extract_model_flags = |text: &str| -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        let needle = "--model ";
        let mut start = 0;
        while let Some(pos) = text[start..].find(needle) {
            let from = start + pos + needle.len();
            let rest = &text[from..];
            let len = rest
                .bytes()
                .take_while(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'_'
                })
                .count();
            if len > 0 {
                out.insert(rest[..len].to_string());
            }
            start = from;
        }
        out
    };

    assert_eq!(
        extract_model_flags(GENERIC_HISTORY_HINT),
        history_capable,
        "GENERIC_HISTORY_HINT is out of sync with history-capable backends"
    );

    let non_history: Vec<&str> = VALID_BACKENDS
        .iter()
        .copied()
        .filter(|b| !get_harness(b, None, None).unwrap().supports_history())
        .collect();
    assert!(non_history.contains(&"antigravity"));
    for backend in non_history {
        let h = get_harness(backend, None, None).unwrap();
        let hint = h.history_unsupported_hint().unwrap_or_else(|| {
            panic!("non-history backend {backend} missing history_unsupported_hint")
        });
        assert_eq!(
            extract_model_flags(hint),
            history_capable,
            "history_unsupported_hint for `{backend}` is out of sync with history-capable backends: {hint}"
        );
    }
}

// ---------------------------------------------------------------------------
// 2. CLI Surface, Backends, Outcomes, Exit Codes, & Feature Map Doc Sync
// ---------------------------------------------------------------------------

#[test]
fn backends_commands_and_run_flags_match_docs_and_skill_references() {
    assert!(!VALID_BACKENDS.is_empty());

    // 1. Every backend in VALID_BACKENDS is documented across required docs.
    let mut backend_docs = vec![
        "docs/backends.md",
        "docs/feature-map.md",
        "skills/evaluate-skill/REFERENCE.md",
        "skills/grill-skill/REFERENCE.md",
    ];
    if repo_root().join("README.md").is_file() {
        backend_docs.push("README.md");
    }
    for rel in backend_docs {
        let text = read_repo_file(rel);
        for backend in VALID_BACKENDS {
            assert!(
                text.contains(&format!("`{backend}`")),
                "{rel} must document registered backend `{backend}`"
            );
        }
    }

    // 2. Every `caliper run` option group is documented in skill references.
    let rflag_groups = run_flag_groups();
    let all_run_spellings: BTreeSet<String> = rflag_groups
        .values()
        .flat_map(|s| s.iter().cloned())
        .collect();
    for rel in [
        "skills/evaluate-skill/REFERENCE.md",
        "skills/grill-skill/REFERENCE.md",
    ] {
        let text = read_repo_file(rel);
        for (primary, spellings) in &rflag_groups {
            assert!(
                spellings.iter().any(|s| mentions_flag(&text, s)),
                "{rel} missing `caliper run` flag `{primary}` (spellings: {spellings:?})"
            );
        }
    }

    // 3. If README.md exists, check its CLI reference table, run flags table, and exit codes table.
    if repo_root().join("README.md").is_file() {
        let cli_sec = markdown_section("README.md", "## CLI reference");
        let root_cmd = Cli::command();
        let top_cmds: BTreeSet<String> = root_cmd
            .get_subcommands()
            .filter(|c| c.get_name() != "help")
            .map(|c| c.get_name().to_string())
            .collect();
        for cmd in &top_cmds {
            assert!(
                cli_sec.contains(&format!("`caliper {cmd}")),
                "README.md `## CLI reference` missing subcommand `caliper {cmd}`"
            );
        }

        let flags_sec = markdown_section("README.md", "### `caliper run` flags");
        for (primary, spellings) in &rflag_groups {
            assert!(
                spellings.iter().any(|s| mentions_flag(&flags_sec, s)),
                "README.md `### caliper run flags` missing `{primary}`"
            );
        }
        let doc_flags = extract_long_flags(&flags_sec);
        let stale: Vec<&String> = doc_flags.difference(&all_run_spellings).collect();
        assert!(
            stale.is_empty(),
            "README.md `### caliper run flags` lists stale flags: {stale:?}"
        );

        let exit_sec = markdown_section("README.md", "### Exit codes");
        let expected_codes: BTreeSet<i32> = [
            ExitCode::Ok,
            ExitCode::BadInput,
            ExitCode::CannotRun,
            ExitCode::BarNotMet,
            ExitCode::Interrupted,
        ]
        .into_iter()
        .map(ExitCode::code)
        .collect();
        let mut documented_codes = BTreeSet::new();
        for line in exit_sec.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("| `") {
                if let Some((num_s, _)) = rest.split_once("` |") {
                    if let Ok(code) = num_s.parse::<i32>() {
                        documented_codes.insert(code);
                    }
                }
            }
        }
        assert_eq!(
            documented_codes, expected_codes,
            "README.md `### Exit codes` mismatch"
        );
    }

    // 4. `docs/feature-map.md` has a row for every command, every flag, and every backend.
    let fmap = read_repo_file("docs/feature-map.md");
    let feature_cells: Vec<String> = fmap
        .lines()
        .filter_map(|line| {
            if !line.starts_with("| ") {
                return None;
            }
            let cells: Vec<&str> = line.trim().trim_matches('|').split(" | ").collect();
            if cells.len() == 3
                && !cells[0].trim_matches(['-', ':', ' ']).is_empty()
                && cells[0].trim() != "Feature"
            {
                Some(cells[0].trim().to_string())
            } else {
                None
            }
        })
        .collect();
    assert!(!feature_cells.is_empty(), "docs/feature-map.md has no rows");

    for (cmd, flags) in cli_surface() {
        let prefix = format!("`caliper {cmd}");
        let matching: Vec<&String> = feature_cells
            .iter()
            .filter(|cell| {
                cell.match_indices(&prefix).any(|(idx, _)| {
                    let after = idx + prefix.len();
                    matches!(cell.as_bytes().get(after), Some(b' ' | b'`'))
                })
            })
            .collect();
        assert!(
            !matching.is_empty(),
            "docs/feature-map.md missing row for `caliper {cmd}`"
        );
        for flag in flags {
            // `--no-user-customizations` is paired with `--user-customizations` in the feature map.
            if flag == "--no-user-customizations" {
                assert!(
                    matching
                        .iter()
                        .any(|c| mentions_flag(c, "--user-customizations")
                            || mentions_flag(c, &flag)),
                    "docs/feature-map.md missing flag `{flag}` on `caliper {cmd}`"
                );
                continue;
            }
            assert!(
                matching.iter().any(|c| mentions_flag(c, &flag)),
                "docs/feature-map.md missing flag `{flag}` on `caliper {cmd}`"
            );
        }
    }
    for backend in VALID_BACKENDS {
        assert!(
            feature_cells
                .iter()
                .any(|c| c.contains(&format!("`{backend}`"))),
            "docs/feature-map.md missing backend row for `{backend}`"
        );
    }

    // 5. Skill docs pass ONLY real flags that their `caliper <command>` accepts.
    let surface = cli_surface();
    let mut skill_mds = Vec::new();
    walk_files(&repo_root().join("skills"), &["md"], &mut skill_mds);
    assert!(!skill_mds.is_empty());
    let mut checked_cmds = 0usize;
    let mut bad_flags = Vec::new();
    for path in skill_mds {
        let text = fs::read_to_string(&path).unwrap();
        let rel = path
            .strip_prefix(repo_root())
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let lines: Vec<&str> = text.lines().collect();
        let mut idx = 0;
        while idx < lines.len() {
            // Reconstruct backslash-continued shell lines.
            let start_line = idx + 1;
            let mut joined = lines[idx].to_string();
            while joined.ends_with('\\') && idx + 1 < lines.len() {
                idx += 1;
                joined.push(' ');
                joined.push_str(lines[idx]);
            }
            idx += 1;

            let mut search_from = 0;
            while let Some(pos) = joined[search_from..].find("caliper ") {
                let abs = search_from + pos;
                let before_ok = abs == 0 || !is_ident_or_hyphen(joined.as_bytes()[abs - 1]);
                search_from = abs + "caliper ".len();
                if !before_ok {
                    continue;
                }
                let rest = &joined[search_from..];
                // Truncate at command terminator (`|`, `;`, `&&`, closing backtick, redirect).
                let end = rest.find(['`', '|', ';']).unwrap_or(rest.len());
                let seg = &rest[..end];
                let words: Vec<&str> = seg.split_whitespace().collect();
                if words.is_empty() {
                    continue;
                }
                // Match longest command path (e.g. `telemetry status` vs `run`).
                let matched_cmd = if words.len() >= 2
                    && surface.contains_key(&format!("{} {}", words[0], words[1]))
                {
                    Some(format!("{} {}", words[0], words[1]))
                } else if surface.contains_key(words[0]) {
                    Some(words[0].to_string())
                } else {
                    None
                };
                let Some(cmd_name) = matched_cmd else {
                    continue;
                };
                checked_cmds += 1;
                let allowed = &surface[&cmd_name];
                for flag in extract_long_flags(seg) {
                    if flag != "--help" && !allowed.contains(&flag) {
                        bad_flags.push(format!("{rel}:{start_line}: caliper {cmd_name} {flag}"));
                    }
                }
            }
        }
    }
    assert!(
        checked_cmds > 0,
        "found no `caliper <cmd>` invocations in skills/"
    );
    assert!(
        bad_flags.is_empty(),
        "skill docs pass unknown flags:\n  {}",
        bad_flags.join("\n  ")
    );
}

#[test]
fn results_doc_matches_outcomes_exit_codes_and_all_serialized_schema_fields() {
    // 1. Outcome enum matches `docs/results.md` `## Scoring` table.
    let scoring = markdown_section("docs/results.md", "## Scoring");
    let mut doc_outcomes = BTreeSet::new();
    for line in scoring.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("| `") {
            if let Some((name, _)) = rest.split_once("` |") {
                if !name.is_empty() && name.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') {
                    doc_outcomes.insert(name.to_string());
                }
            }
        }
    }
    let expected_outcomes: BTreeSet<String> = Outcome::ALL
        .iter()
        .map(|o| o.as_str().to_string())
        .collect();
    assert_eq!(
        doc_outcomes, expected_outcomes,
        "docs/results.md `## Scoring` Outcome table != Outcome::ALL"
    );

    // 2. Exit codes cited in `docs/results.md` `## Exit codes in detail` are valid ExitCodes.
    let exit_detail = markdown_section("docs/results.md", "## Exit codes in detail");
    assert!(
        exit_detail.contains("README.md#exit-codes"),
        "docs/results.md `## Exit codes in detail` must link to README.md#exit-codes"
    );
    let known_codes: BTreeSet<i32> = [
        ExitCode::Ok,
        ExitCode::BadInput,
        ExitCode::CannotRun,
        ExitCode::BarNotMet,
        ExitCode::Interrupted,
    ]
    .into_iter()
    .map(ExitCode::code)
    .collect();
    let mut cited = BTreeSet::new();
    let bytes = exit_detail.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            if let Some(close) = exit_detail[i + 1..].find('`') {
                let inner = &exit_detail[i + 1..i + 1 + close];
                if !inner.is_empty() && inner.bytes().all(|b| b.is_ascii_digit()) {
                    cited.insert(inner.parse::<i32>().unwrap());
                }
                i = i + 2 + close;
                continue;
            }
        }
        i += 1;
    }
    assert!(!cited.is_empty());
    assert!(
        cited.is_subset(&known_codes),
        "docs/results.md cites unknown exit codes: {:?}",
        cited.difference(&known_codes).collect::<Vec<_>>()
    );

    // 3. Serialize populated RunResults, UsageTotals, and RunComparison and verify EVERY
    //    JSON field key is documented in backticks inside `docs/results.md`.
    let mut files = IndexMap::new();
    files.insert(
        "SKILL.md".to_string(),
        FileSnapshot {
            content: Some("body".to_string()),
            hash: "abc".to_string(),
        },
    );
    let snap = SkillSnapshot {
        name: "alpha".to_string(),
        path: "/x/SKILL.md".to_string(),
        source_kind: "path".to_string(),
        git_repo: None,
        git_sha: None,
        files,
    };
    let hook = HookFailure {
        task_id: "task-001".to_string(),
        attempt: 1,
        phase: HookPhase::Setup,
        exit_code: 1,
        output: "err".to_string(),
    };
    let att = AttemptRecord {
        attempt: 1,
        output: "ok".to_string(),
        duration_seconds: 1.0,
        outcome: Outcome::Pass,
        hook_failures: vec![hook.clone()],
        usage: Some(TokenUsage {
            input_tokens: Some(10),
            output_tokens: Some(5),
            cache_read_tokens: Some(2),
            cache_creation_tokens: Some(1),
        }),
        transcript: Some(vec![TranscriptTurn {
            role: "tool_use".to_string(),
            content: String::new(),
            tool_name: Some("bash".to_string()),
            tool_input: Some(Map::from_iter([("cmd".into(), json!("ls"))])),
            tool_output: Some("out".to_string()),
            duration_seconds: Some(0.5),
        }]),
        cheat_evidence: Vec::new(),
        activated: Some(vec!["alpha".to_string()]),
        activation_passed: Some(true),
        builtin_activated: Some(vec![]),
        assert_passed: Some(true),
        assert_evidence: Some("ok".to_string()),
        autorater_passed: Some(true),
        autorater_reasoning: Some("good".to_string()),
        autorater_script: Some("assert True".to_string()),
        judge_seconds: Some(1.0),
        tool_seconds: Some(0.5),
        retries: 0,
    };
    let task = TaskResult {
        task_id: "task-001".to_string(),
        task_name: "t1".to_string(),
        attempts: vec![att],
        activation_expected: Some(vec!["alpha".to_string()]),
        expect: Some("ok".to_string()),
        prompt: Some("p".to_string()),
    };
    let meta = RunMeta {
        spec: "demo".to_string(),
        timestamp: Utc.with_ymd_and_hms(2026, 8, 4, 10, 0, 0).unwrap(),
        k: 1,
        backend: "claude-code".to_string(),
        model: Some("sonnet".to_string()),
        effort: Some("low".to_string()),
        effort_source: Some(EffortSource::Named),
        era: Some(ERA_INSTALL_AND_DISCOVER.to_string()),
        ablated: Vec::new(),
        mcp_servers: Some(vec![]),
        user_customizations: false,
        loaded_user_customizations: None,
        judge_backend: Some("claude-code".to_string()),
        judge_model: None,
        judge_effort: None,
        judge_prompt_version: Some("v1".to_string()),
        cli_version: Some("1.0".to_string()),
        judge_cli_version: Some("1.0".to_string()),
        interrupted: false,
        hook_failures: vec![hook],
    };
    let agg =
        AggregateScore::from_task_results(std::slice::from_ref(&task), 1, Some(&["alpha".into()]));
    let results = RunResults {
        run: meta.clone(),
        skill_snapshots: vec![snap],
        task_results: vec![task],
        aggregate: agg,
    };
    let usage = results.usage();
    let comp = RunComparison {
        a: meta.clone(),
        b: meta,
        a_label: None,
        b_label: None,
        a_skills: vec!["alpha".to_string()],
        b_skills: vec!["alpha".to_string()],
        matched: vec![TaskComparison {
            task_name: "t1".to_string(),
            a_score: Some(1.0),
            b_score: Some(1.0),
            delta: Some(0.0),
            regression: false,
            a_outcomes: vec![Outcome::Pass],
            b_outcomes: vec![Outcome::Pass],
            a_activation: Some(1.0),
            b_activation: Some(1.0),
            activation_delta: Some(0.0),
            activation_regression: false,
        }],
        unmatched_a: Vec::new(),
        unmatched_b: Vec::new(),
        k_mismatch: false,
        spec_mismatch: false,
        neighbourhood_mismatch: false,
        mcp_mismatch: false,
        user_customizations_mismatch: false,
        cross_backend_user_customizations: false,
        judge_mismatch: false,
        unknown_model: false,
        skill_drift: vec![SkillDriftRecord {
            name: "alpha".to_string(),
            source_kind: "path".to_string(),
            a_ref: "1111111".to_string(),
            b_ref: "2222222".to_string(),
        }],
        warnings: Vec::new(),
        a_usage: usage.clone(),
        b_usage: usage.clone(),
    };

    // Collect every field key from RunResults (excluding dynamic map keys under `files` / `tool_input`).
    fn collect_schema_keys(val: &Value, parent_key: Option<&str>, keys: &mut BTreeSet<String>) {
        match val {
            Value::Object(map) => {
                if matches!(parent_key, Some("tool_input")) {
                    return;
                }
                for (k, v) in map {
                    if parent_key == Some("files") {
                        // `files` maps filename -> FileSnapshot; inspect the FileSnapshot value, not filename.
                        collect_schema_keys(v, None, keys);
                    } else {
                        keys.insert(k.clone());
                        collect_schema_keys(v, Some(k.as_str()), keys);
                    }
                }
            }
            Value::Array(arr) => {
                for item in arr {
                    collect_schema_keys(item, None, keys);
                }
            }
            _ => {}
        }
    }

    let mut run_results_keys = BTreeSet::new();
    collect_schema_keys(
        &serde_json::to_value(&results).unwrap(),
        None,
        &mut run_results_keys,
    );
    assert!(
        run_results_keys.len() > 50,
        "expected full RunResults key set"
    );

    let results_doc = read_repo_file("docs/results.md");
    let has_backtick_word = |doc: &str, key: &str| -> bool {
        let mut pos = 0;
        while let Some(open) = doc[pos..].find('`') {
            let start = pos + open + 1;
            let Some(rel_close) = doc[start..].find('`') else {
                break;
            };
            let span = &doc[start..start + rel_close];
            if !span.contains('\n') {
                // Check word boundary for `key` inside backtick span.
                let mut s = 0;
                while let Some(hit) = span[s..].find(key) {
                    let a = s + hit;
                    let b = a + key.len();
                    let left_ok = a == 0
                        || !(span.as_bytes()[a - 1].is_ascii_alphanumeric()
                            || span.as_bytes()[a - 1] == b'_');
                    let right_ok = b == span.len()
                        || !(span.as_bytes()[b].is_ascii_alphanumeric()
                            || span.as_bytes()[b] == b'_');
                    if left_ok && right_ok {
                        return true;
                    }
                    s = a + 1;
                }
            }
            pos = start + rel_close + 1;
        }
        false
    };

    let missing_run_keys: Vec<&String> = run_results_keys
        .iter()
        .filter(|k| !has_backtick_word(&results_doc, k))
        .collect();
    assert!(
        missing_run_keys.is_empty(),
        "RunResults fields missing from docs/results.md: {missing_run_keys:?}"
    );

    // Also verify UsageTotals and RunComparison key sets serialize cleanly and have expected fields.
    let usage_val = serde_json::to_value(&usage).unwrap();
    let usage_obj = usage_val.as_object().unwrap();
    for expected in [
        "tool_seconds",
        "unusable_tool_seconds",
        "tool_timed_attempts",
        "usable_tool_timed_attempts",
        "tool_timed_wall_seconds",
        "usable_tool_seconds",
        "tool_per_attempt",
        "tool_share",
        "tokens_per_attempt",
        "wall_per_attempt",
        "judge_per_attempt",
    ] {
        assert!(
            usage_obj.contains_key(expected),
            "UsageTotals missing {expected}"
        );
        assert!(
            has_backtick_word(&results_doc, expected),
            "docs/results.md missing UsageTotals field `{expected}`"
        );
    }

    let cmp_val = serde_json::to_value(&comp).unwrap();
    let cmp_obj = cmp_val.as_object().unwrap();
    for expected in [
        "a_skills",
        "b_skills",
        "skill_drift",
        "mcp_mismatch",
        "user_customizations_mismatch",
        "cross_backend_user_customizations",
        "judge_mismatch",
        "unknown_model",
        "a_matched_activation_avg",
        "b_matched_activation_avg",
        "aggregate_activation_delta",
        "regressions",
        "has_regression",
        "activation_regressions",
        "has_activation_regression",
        "unmeasured",
        "token_delta",
        "wall_delta",
        "tool_delta",
    ] {
        assert!(
            cmp_obj.contains_key(expected),
            "RunComparison missing {expected}"
        );
        assert!(
            has_backtick_word(&results_doc, expected),
            "docs/results.md missing RunComparison field `{expected}`"
        );
    }
}

#[test]
fn spec_reference_documents_every_eval_yaml_key() {
    let spec_ref = read_repo_file("docs/spec-reference.md");
    // Every user-authored key across EvalSpec, SandboxConfig, McpServer,
    // GitSkillSource, TaskSpec (excluding loader-assigned `id`), PlantedTurn, PlantedShellCall.
    let spec_keys = [
        // EvalSpec
        "skills",
        "sandbox",
        "mcp",
        "user_customizations",
        "tasks",
        // SandboxConfig
        "forbidden_files",
        "extra_path",
        // GitSkillSource
        "repo",
        "ref",
        "path",
        // McpServer
        "type",
        "command",
        "args",
        "env",
        "url",
        "headers",
        // TaskSpec
        "name",
        "history",
        "prompt",
        "expect",
        "assert",
        "activates",
        "setup",
        "cleanup",
        // PlantedTurn & PlantedShellCall
        "user",
        "assistant",
        "shell",
        "run",
        "output",
    ];
    let missing: Vec<&str> = spec_keys
        .into_iter()
        .filter(|key| {
            let backtick = format!("`{key}`");
            let colon = format!("{key}:");
            if spec_ref.contains(&backtick) {
                return false;
            }
            // Match `key:` not preceded by word/hyphen char.
            let bytes = spec_ref.as_bytes();
            let mut pos = 0;
            while let Some(hit) = spec_ref[pos..].find(&colon) {
                let abs = pos + hit;
                if abs == 0 || !is_ident_or_hyphen(bytes[abs - 1]) {
                    return false;
                }
                pos = abs + 1;
            }
            true
        })
        .collect();
    assert!(
        missing.is_empty(),
        "docs/spec-reference.md missing .eval.yaml keys: {missing:?}"
    );
}

#[test]
fn adrs_and_context_glossary_links_resolve() {
    let adr_dir = repo_root().join("docs/adr");
    let mut adr_names = BTreeSet::new();
    let mut by_number: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for entry in fs::read_dir(&adr_dir)
        .expect("docs/adr must exist")
        .flatten()
    {
        let path = entry.path();
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        assert!(path.is_file(), "non-file entry in docs/adr: {name}");
        let valid_name = name.len() > 8
            && name[..4].bytes().all(|b| b.is_ascii_digit())
            && name.as_bytes()[4] == b'-'
            && name.ends_with(".md")
            && name[5..name.len() - 3]
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        assert!(valid_name, "ADR filename must match NNNN-slug.md: {name}");

        let text = fs::read_to_string(&path).unwrap();
        let first_line = text.lines().next().unwrap_or("");
        assert!(
            first_line.starts_with("# ")
                && !first_line.starts_with("# #")
                && !first_line.starts_with("# ADR")
                && !first_line[2..].starts_with(|c: char| c.is_ascii_digit()),
            "ADR {name} line 1 must be `# <Decision title>` without number prefix, got: {first_line:?}"
        );

        let num = name[..4].to_string();
        by_number.entry(num).or_default().push(name.clone());
        adr_names.insert(name);
    }
    assert!(!adr_names.is_empty());
    let dups: Vec<(&String, &Vec<String>)> =
        by_number.iter().filter(|(_, v)| v.len() > 1).collect();
    assert!(dups.is_empty(), "duplicate ADR numbers: {dups:?}");

    // Every `docs/adr/NNNN...` reference across crates/, docs/, skills/ resolves.
    let mut scan = Vec::new();
    walk_files(&repo_root().join("crates"), &["rs"], &mut scan);
    walk_files(&repo_root().join("docs"), &["md"], &mut scan);
    walk_files(
        &repo_root().join("skills"),
        &["md", "py", "yaml"],
        &mut scan,
    );
    let mut checked = 0usize;
    let mut broken = Vec::new();
    for path in scan {
        let text = fs::read_to_string(&path).unwrap();
        let rel = path
            .strip_prefix(repo_root())
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let needle = "docs/adr/";
        let mut pos = 0;
        while let Some(hit) = text[pos..].find(needle) {
            let start = pos + hit + needle.len();
            let rest = &text[start..];
            let len = rest
                .bytes()
                .take_while(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'.'
                })
                .count();
            pos = start;
            if len < 4 || !rest.as_bytes()[..4].iter().all(u8::is_ascii_digit) {
                continue;
            }
            let r = rest[..len].trim_end_matches('.');
            checked += 1;
            let ok = if r.len() == 4 {
                by_number.get(r).is_some_and(|v| v.len() == 1)
            } else {
                let target = if r.ends_with(".md") {
                    r.to_string()
                } else {
                    format!("{r}.md")
                };
                adr_names.contains(&target)
            };
            if !ok {
                let line_no = text[..start].matches('\n').count() + 1;
                broken.push(format!("{rel}:{line_no} -> docs/adr/{r}"));
            }
        }
    }
    assert!(checked > 0, "expected ADR references across codebase");
    assert!(broken.is_empty(), "broken ADR references: {broken:?}");

    // Every `[[wiki]]` link in `docs/CONTEXT.md` is single-line and matches a `## ` heading.
    let ctx = read_repo_file("docs/CONTEXT.md");
    let norm_heading = |s: &str| -> String {
        s.replace('`', "")
            .to_ascii_lowercase()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    let headings: BTreeSet<String> = ctx
        .lines()
        .filter_map(|l| l.strip_prefix("## ").map(norm_heading))
        .collect();
    assert!(!headings.is_empty(), "no ## headings in docs/CONTEXT.md");

    let mut wiki_count = 0usize;
    let mut pos = 0;
    while let Some(open) = ctx[pos..].find("[[") {
        let start = pos + open + 2;
        let Some(rel_close) = ctx[start..].find("]]") else {
            break;
        };
        let inner = &ctx[start..start + rel_close];
        assert!(
            !inner.contains('\n'),
            "multi-line [[wiki]] link in docs/CONTEXT.md: {inner:?}"
        );
        let target = inner.split('|').next().unwrap();
        let key = norm_heading(target);
        assert!(
            headings.contains(&key),
            "unresolved [[{inner}]] link in docs/CONTEXT.md (normalized {key:?})"
        );
        wiki_count += 1;
        pos = start + rel_close + 2;
    }
    assert!(wiki_count > 0, "expected [[wiki]] links in docs/CONTEXT.md");
}

#[test]
fn feature_map_named_tests_exist_and_drop_legacy_python_refs() {
    let fmap = read_repo_file("docs/feature-map.md");
    assert!(
        !fmap.contains("tests/test_"),
        "docs/feature-map.md still cites removed Python tests (`tests/test_*.py`)"
    );

    let root = repo_root();
    let mut checked = 0usize;
    let mut missing = Vec::new();
    let mut rest = fmap.as_str();
    while let Some(start) = rest.find('`') {
        rest = &rest[start + 1..];
        let Some(end) = rest.find('`') else {
            break;
        };
        let token = &rest[..end];
        rest = &rest[end + 1..];
        if let Some((rel, test_fn)) = token.split_once("::") {
            if !rel.starts_with("crates/") || !rel.ends_with(".rs") {
                continue;
            }
            checked += 1;
            let path = root.join(rel);
            let Ok(src) = fs::read_to_string(&path) else {
                missing.push(format!("{token} (file missing)"));
                continue;
            };
            let needle = format!("fn {test_fn}(");
            if !src.contains(&needle) {
                missing.push(format!("{token} (`{needle}` not found)"));
            }
        }
    }
    assert!(
        checked >= 20,
        "expected at least 20 Rust test citations in docs/feature-map.md, found {checked}"
    );
    assert!(
        missing.is_empty(),
        "docs/feature-map.md cites missing tests:\n{}",
        missing.join("\n")
    );
}

#[test]
fn toolchain_pin_stays_in_lockstep_across_docs() {
    let tc = read_repo_file("rust-toolchain.toml");
    let channel = tc
        .lines()
        .find_map(|line| {
            let trimmed = line.trim();
            trimmed
                .strip_prefix("channel")
                .and_then(|r| r.split_once('='))
                .map(|(_, v)| v.trim().trim_matches('"').to_string())
        })
        .expect("rust-toolchain.toml must pin `channel = \"...\"`");
    assert!(
        !channel.is_empty(),
        "rust-toolchain.toml channel must not be empty"
    );

    for rel in ["AGENTS.md", ".github/CONTRIBUTING.md"] {
        let text = read_repo_file(rel);
        assert!(
            text.contains(&channel),
            "{rel} must document the pinned Rust toolchain version `{channel}` from rust-toolchain.toml"
        );
    }
}

#[test]
fn workspace_and_pyproject_versions_stay_in_sync() {
    let extract_version = |rel: &str, section: &str| -> String {
        let mut in_section = false;
        for raw in read_repo_file(rel).lines() {
            let line = raw.trim();
            if line.starts_with('[') && line.ends_with(']') {
                in_section = line == section;
                continue;
            }
            if in_section {
                if let Some(rest) = line.strip_prefix("version") {
                    if let Some((_, val)) = rest.split_once('=') {
                        return val.trim().trim_matches('"').to_string();
                    }
                }
            }
        }
        panic!("{rel} must define `version = \"...\"` under {section}");
    };

    let cargo_ver = extract_version("Cargo.toml", "[workspace.package]");
    let py_ver = extract_version("pyproject.toml", "[project]");

    assert_eq!(
        cargo_ver, py_ver,
        "Cargo.toml [workspace.package].version ({cargo_ver}) and pyproject.toml [project].version ({py_ver}) must match"
    );
}

#[test]
fn release_packager_script_tests_pass() {
    let root = repo_root();
    let py =
        caliper_runtime::find_python().expect("Python 3 must be available in test environment");
    let out = Command::new(&py)
        .args(["-m", "unittest", "scripts/test_package_release.py"])
        .current_dir(&root)
        .output()
        .expect("failed to execute release packager unittest suite");
    assert!(
        out.status.success(),
        "scripts/test_package_release.py failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
