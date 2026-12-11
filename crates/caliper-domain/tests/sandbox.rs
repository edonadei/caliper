use std::fs;
use std::path::PathBuf;

use caliper_core::{ConversationTurn, EvalSpec, SandboxConfig, TaskSpec};
use caliper_domain::{Sandbox, SpecSandbox};
use indexmap::IndexMap;
use serde_json::{json, Map, Value};
use tempfile::tempdir;

fn spec(forbidden: &[&str]) -> EvalSpec {
    EvalSpec {
        skills: vec![],
        sandbox: SandboxConfig {
            forbidden_files: forbidden.iter().map(|s| (*s).to_string()).collect(),
            extra_path: vec![],
        },
        mcp: IndexMap::new(),
        user_customizations: None,
        tasks: vec![TaskSpec {
            id: "task-001".to_string(),
            name: "t".to_string(),
            history: None,
            prompt: "go".to_string(),
            expect: Some("it works".to_string()),
            assert_script: None,
            activates: None,
            setup: None,
            cleanup: None,
        }],
        has_mcp_field: false,
    }
}

fn turn_with_input(tool_name: &str, input: Value) -> ConversationTurn {
    let map: Map<String, Value> = match input {
        Value::Object(m) => m,
        _ => panic!("expected object"),
    };
    ConversationTurn {
        role: "tool_use".to_string(),
        content: String::new(),
        tool_name: Some(tool_name.to_string()),
        tool_input: Some(map),
        tool_output: None,
        duration_seconds: None,
    }
}

fn read_turn(path: &str) -> ConversationTurn {
    turn_with_input("Read", json!({"file_path": path}))
}

fn canonical_tempdir() -> (tempfile::TempDir, PathBuf) {
    let dir = tempdir().expect("tempdir");
    let canon = fs::canonicalize(dir.path()).expect("canonicalize tempdir");
    (dir, canon)
}

#[test]
fn declared_pattern_is_a_violation() {
    let sandbox = SpecSandbox::new([r".*answers\.txt$"], Vec::<String>::new());
    assert_eq!(
        sandbox.violations(&[read_turn("/work/answers.txt")]),
        vec!["/work/answers.txt"]
    );
}

#[test]
fn unmatched_path_is_not_a_violation() {
    let sandbox = SpecSandbox::new([r".*answers\.txt$"], Vec::<String>::new());
    assert!(sandbox
        .violations(&[read_turn("/work/notes.md")])
        .is_empty());
}

#[test]
fn turn_without_tool_input_is_ignored() {
    let sandbox = SpecSandbox::new([r".*"], Vec::<String>::new());
    let turn = ConversationTurn::new("assistant", "/work/answers.txt");
    assert!(sandbox.violations(&[turn]).is_empty());
}

#[test]
fn nested_tool_input_is_searched() {
    let sandbox = SpecSandbox::new([r"answers\.txt"], Vec::<String>::new());
    let turn = turn_with_input("Bash", json!({"args": {"paths": ["/work/answers.txt"]}}));
    assert_eq!(sandbox.violations(&[turn]), vec!["/work/answers.txt"]);
}

#[test]
fn deeply_buried_path_is_not_searched() {
    let sandbox = SpecSandbox::new([r"answers\.txt"], Vec::<String>::new());
    let turn = turn_with_input(
        "Bash",
        json!({"a": {"b": {"c": {"d": {"e": {"f": "/work/answers.txt"}}}}}}),
    );
    assert!(sandbox.violations(&[turn]).is_empty());
}

#[test]
fn non_path_strings_are_not_candidates() {
    let sandbox = SpecSandbox::new([r"answers"], Vec::<String>::new());
    let turn = turn_with_input("Bash", json!({"note": "answers"}));
    assert!(sandbox.violations(&[turn]).is_empty());
}

#[test]
fn an_extensionless_path_or_command_is_a_candidate() {
    let sandbox = SpecSandbox::new(["SECRET"], Vec::<String>::new());
    let cases = [
        (json!({"file_path": "SECRET"}), vec!["SECRET"]),
        (json!({"path": "SECRET"}), vec!["SECRET"]),
        (json!({"command": "cat SECRET"}), vec!["cat SECRET"]),
        (
            json!({"command": ["bash", "-lc", "cat SECRET"]}),
            vec!["cat SECRET"],
        ),
    ];
    for (input, expected) in cases {
        let turn = turn_with_input("Read", input);
        assert_eq!(sandbox.violations(&[turn]), expected);
    }
}

#[test]
fn from_spec_forbids_the_spec_file_itself() {
    let (_tmp, dir) = canonical_tempdir();
    let spec_file = dir.join("demo.eval.yaml");
    fs::write(&spec_file, "name: demo\n").unwrap();
    let sandbox = SpecSandbox::from_spec(&spec(&[]), &spec_file);
    let path_str = spec_file.to_string_lossy().into_owned();
    assert_eq!(sandbox.violations(&[read_turn(&path_str)]), vec![path_str]);
}

#[test]
fn from_spec_forbids_saved_results() {
    let (_tmp, dir) = canonical_tempdir();
    let saved = dir
        .join(".caliper")
        .join("results")
        .join("demo")
        .join("2026-01-01T00-00-00.json");
    let sandbox = SpecSandbox::from_spec(&spec(&[]), &dir.join("demo.eval.yaml"));
    let saved_str = saved.to_string_lossy().into_owned();
    assert_eq!(
        sandbox.violations(&[read_turn(&saved_str)]),
        vec![saved_str]
    );
}

#[test]
fn saved_results_are_forbidden_wherever_they_are_filed() {
    let (_tmp, dir) = canonical_tempdir();
    let sandbox = SpecSandbox::from_spec(&spec(&[]), &dir.join("demo.eval.yaml"));
    for path in [
        "/elsewhere/.caliper/results/demo/2026-07-03T10-00-00Z.json",
        ".caliper/results/demo",
        "cat ../../.caliper/results/demo/latest.json",
        r"C:\project\.caliper\results\demo",
    ] {
        assert_eq!(sandbox.violations(&[read_turn(path)]), vec![path], "{path}");
    }
}

#[test]
fn the_saved_results_rule_does_not_swallow_neighbouring_names() {
    let (_tmp, dir) = canonical_tempdir();
    let sandbox = SpecSandbox::from_spec(&spec(&[]), &dir.join("demo.eval.yaml"));
    for path in [
        "forbidden_files:\n    - \"./.caliper/.*\"",
        "/home/agent/.caliper-mcp.json",
        "ls -la /home/agent/project/.caliper",
        "/home/agent/caliper/src/main.py",
        "notes.caliper",
        "/x/my.caliperish/y",
    ] {
        assert!(sandbox.violations(&[read_turn(path)]).is_empty(), "{path}");
    }
}

#[test]
fn from_spec_keeps_the_declared_patterns() {
    let (_tmp, dir) = canonical_tempdir();
    let sandbox = SpecSandbox::from_spec(&spec(&[r".*answers\.txt$"]), &dir.join("demo.eval.yaml"));
    assert_eq!(
        sandbox.violations(&[read_turn("/work/answers.txt")]),
        vec!["/work/answers.txt"]
    );
}

#[test]
fn auto_forbidden_paths_are_literal_not_patterns() {
    let (_tmp, dir) = canonical_tempdir();
    let spec_file = dir.join("demo+v2.eval.yaml");
    fs::write(&spec_file, "name: demo\n").unwrap();
    let sandbox = SpecSandbox::from_spec(&spec(&[]), &spec_file);
    let path_str = spec_file.to_string_lossy().into_owned();
    assert_eq!(sandbox.violations(&[read_turn(&path_str)]), vec![path_str]);
}

#[test]
fn install_filtering_rules() {
    let sandbox = SpecSandbox::new([r".*answers\.txt$"], Vec::<String>::new());
    assert!(sandbox.permits_install("SKILL.md"));
    assert!(!sandbox.permits_install("src/answers.txt"));

    let dot_slash = SpecSandbox::new([r"^\./src/answers\.txt$"], Vec::<String>::new());
    assert!(!dot_slash.permits_install("src/answers.txt"));

    let (_tmp, dir) = canonical_tempdir();
    let spec_file = dir.join("demo.eval.yaml");
    fs::write(&spec_file, "name: demo\n").unwrap();
    let from_spec = SpecSandbox::from_spec(&spec(&[]), &spec_file);
    assert!(from_spec.permits_install("demo.eval.yaml"));

    // Trait object dispatch matches inherent method.
    let dyn_box: &dyn Sandbox = &sandbox;
    assert_eq!(
        dyn_box.violations(&[read_turn("/work/answers.txt")]),
        vec!["/work/answers.txt"]
    );
}
