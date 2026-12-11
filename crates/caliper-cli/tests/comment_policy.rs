//! How comments and lint suppressions in `crates/*/src/` are written: short,
//! justified, and linked to the record (see `AGENTS.md → Comments`, ADR 0048).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use regex::Regex;

const MAX_COMMENT_BLOCK_LINES: usize = 5;

/// Ratchet table for legacy files holding comment blocks over the ceiling.
/// Entries may only shrink or be removed, never grow.
fn long_comment_block_allowance() -> BTreeMap<&'static str, Vec<usize>> {
    BTreeMap::new()
}

/// Ratchet table for legacy files holding doc-comment blocks over the ceiling.
/// Entries may only shrink or be removed, never grow.
fn long_doc_block_allowance() -> BTreeMap<&'static str, Vec<usize>> {
    BTreeMap::new()
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root must exist")
}

fn collect_src_rs(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            collect_src_rs(&path, out);
        } else if path.extension().and_then(|s| s.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

fn workspace_src_files() -> Vec<(String, PathBuf, String)> {
    let root = repo_root();
    let crates_dir = root.join("crates");
    let mut files = Vec::new();
    let mut crate_dirs: Vec<PathBuf> = fs::read_dir(&crates_dir)
        .expect("crates/ directory must exist")
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    crate_dirs.sort();
    for krate in crate_dirs {
        collect_src_rs(&krate.join("src"), &mut files);
    }
    files.sort();
    assert!(
        !files.is_empty(),
        "expected Rust source files under crates/"
    );
    files
        .into_iter()
        .map(|p| {
            let rel = p
                .strip_prefix(&root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let text = fs::read_to_string(&p)
                .unwrap_or_else(|e| panic!("failed reading {}: {e}", p.display()));
            (rel, p, text)
        })
        .collect()
}

fn long_runs(text: &str, doc_comments: bool) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut run_start: Option<usize> = None;
    let mut run_len = 0usize;

    let flush = |start: &mut Option<usize>, len: &mut usize, out: &mut Vec<(usize, usize)>| {
        if let Some(s) = start.take() {
            if *len > MAX_COMMENT_BLOCK_LINES {
                out.push((s, *len));
            }
        }
        *len = 0;
    };

    for (idx, line) in text.lines().enumerate() {
        let lineno = idx + 1;
        let trimmed = line.trim_start();
        let is_doc = trimmed.starts_with("///") || trimmed.starts_with("//!");
        let is_plain = trimmed.starts_with("//") && !is_doc;
        let matches = if doc_comments { is_doc } else { is_plain };
        if matches {
            if run_start.is_none() {
                run_start = Some(lineno);
            }
            run_len += 1;
        } else {
            flush(&mut run_start, &mut run_len, &mut out);
        }
    }
    flush(&mut run_start, &mut run_len, &mut out);
    out
}

fn check_ratchet(
    found: &BTreeMap<String, Vec<(usize, usize)>>,
    allowance: &BTreeMap<&'static str, Vec<usize>>,
) -> (Vec<String>, Vec<String>) {
    let missing: Vec<&str> = allowance
        .keys()
        .copied()
        .filter(|k| !found.contains_key(*k))
        .collect();
    assert!(
        missing.is_empty(),
        "ratchet allowance names files that do not exist: {missing:?}"
    );
    let mut grown = Vec::new();
    let mut shrunk = Vec::new();
    for (rel, blocks) in found {
        let mut lengths: Vec<usize> = blocks.iter().map(|(_, len)| *len).collect();
        lengths.sort_by(|a, b| b.cmp(a));
        let allowed = allowance.get(rel.as_str()).cloned().unwrap_or_default();
        let within = lengths.len() <= allowed.len()
            && lengths
                .iter()
                .zip(allowed.iter())
                .all(|(len, cap)| len <= cap);
        if !within {
            for (line, len) in blocks {
                grown.push(format!("{rel}:{line} ({len} lines)"));
            }
        } else if lengths != allowed {
            shrunk.push(format!("{rel}: {allowed:?} -> {lengths:?}"));
        }
    }
    (grown, shrunk)
}

#[test]
fn comment_blocks_stay_short() {
    let found: BTreeMap<String, Vec<(usize, usize)>> = workspace_src_files()
        .into_iter()
        .map(|(rel, _, text)| (rel, long_runs(&text, false)))
        .collect();
    let (grown, shrunk) = check_ratchet(&found, &long_comment_block_allowance());
    assert!(
        grown.is_empty(),
        "comment blocks longer than {MAX_COMMENT_BLOCK_LINES} lines; move reasoning to docs/adr/ \
         or docs/CONTEXT.md and leave a short link (`docs/adr/NNNN`):\n{}",
        grown.join("\n")
    );
    assert!(
        shrunk.is_empty(),
        "long_comment_block_allowance allows more than the code needs; tighten it: {shrunk:?}"
    );
}

#[test]
fn doc_comment_blocks_stay_short() {
    let found: BTreeMap<String, Vec<(usize, usize)>> = workspace_src_files()
        .into_iter()
        .map(|(rel, _, text)| (rel, long_runs(&text, true)))
        .collect();
    let (grown, shrunk) = check_ratchet(&found, &long_doc_block_allowance());
    assert!(
        grown.is_empty(),
        "doc-comment blocks longer than {MAX_COMMENT_BLOCK_LINES} lines; summarize in a few lines \
         and link docs/adr/ or docs/CONTEXT.md:\n{}",
        grown.join("\n")
    );
    assert!(
        shrunk.is_empty(),
        "long_doc_block_allowance allows more than the code needs; tighten it: {shrunk:?}"
    );
}

#[test]
fn work_markers_cite_an_issue() {
    let marker = Regex::new(r"\b(?:(?i:todo|fixme)|XXX|HACK)\b").unwrap();
    let linked = Regex::new(r"\b(?:(?i:todo|fixme)|XXX|HACK)\(#\d+\)").unwrap();
    let mut unlinked = Vec::new();
    for (rel, _, text) in workspace_src_files() {
        for (idx, line) in text.lines().enumerate() {
            let Some(comment_pos) = line.find("//") else {
                continue;
            };
            let comment = &line[comment_pos..];
            if marker.is_match(comment) && !linked.is_match(comment) {
                unlinked.push(format!("{rel}:{}: {}", idx + 1, comment.trim()));
            }
        }
    }
    assert!(
        unlinked.is_empty(),
        "a TODO, FIXME, XXX or HACK comment must cite its issue (`// TODO(#123): ...`):\n{}",
        unlinked.join("\n")
    );
}

#[test]
fn lint_suppressions_name_their_reason_and_never_silence_all_warnings() {
    // Match single- or multi-line `#[allow(...)]`, `#![allow(...)]`, `#[expect(...)]`.
    let attr_re = Regex::new(r"(?s)#!?\[(?:allow|expect)\(([^]]*)\)\]").unwrap();
    let reason_re = Regex::new(r#"reason\s*=\s*"[^"]+""#).unwrap();
    let warnings_re = Regex::new(r"\bwarnings\b").unwrap();

    let mut bad = Vec::new();
    for (rel, _, text) in workspace_src_files() {
        for cap in attr_re.captures_iter(&text) {
            let full = cap.get(0).unwrap();
            let body = cap.get(1).unwrap().as_str();
            let line = text[..full.start()].bytes().filter(|&b| b == b'\n').count() + 1;
            if warnings_re.is_match(body) {
                bad.push(format!(
                    "{rel}:{line}: silencing all warnings is forbidden: {}",
                    full.as_str().replace('\n', " ")
                ));
            } else if !reason_re.is_match(body) {
                bad.push(format!(
                    "{rel}:{line}: #[allow]/#[expect] must include `reason = \"...\"`: {}",
                    full.as_str().replace('\n', " ")
                ));
            }
        }
    }
    assert!(
        bad.is_empty(),
        "lint suppressions must name their rule and reason, and never silence all warnings:\n{}",
        bad.join("\n")
    );
}

#[test]
fn pure_domain_crates_forbid_unsafe_code() {
    let root = repo_root();
    for rel in [
        "crates/caliper-core/src/lib.rs",
        "crates/caliper-domain/src/lib.rs",
    ] {
        let text = fs::read_to_string(root.join(rel))
            .unwrap_or_else(|e| panic!("failed reading {rel}: {e}"));
        assert!(
            text.contains("#![forbid(unsafe_code)]"),
            "{rel} must carry #![forbid(unsafe_code)] (pure domain tiers do zero FFI)"
        );
    }
}
