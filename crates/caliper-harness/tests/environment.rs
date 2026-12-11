mod common;

use std::fs;
use std::sync::Mutex;

use caliper_core::{load_spec, McpServer, VALID_BACKENDS};
use caliper_harness::{
    choose_user_customizations, get_harness, resolve_environment, EnvironmentError, HarnessError,
    UserCustomizationsSource,
};
use caliper_runtime::AttemptWorkdir;
use regex::Regex;
use tempfile::TempDir;

use common::{simple_spec, simple_task, skill_entry, write_skill, ScriptedHarness};

#[test]
fn user_customizations_precedence_and_ignored_warnings() {
    let tmp = TempDir::new().unwrap();
    let spec_path = tmp.path().join("s.eval.yaml");
    fs::write(&spec_path, "tasks: []\n").unwrap();

    let cases = [
        (None, None, true, UserCustomizationsSource::Default),
        (None, Some(false), false, UserCustomizationsSource::Spec),
        (
            Some(true),
            Some(false),
            true,
            UserCustomizationsSource::Flag,
        ),
        (
            Some(false),
            Some(true),
            false,
            UserCustomizationsSource::Flag,
        ),
    ];

    let mut mcp_harness = ScriptedHarness::new();
    mcp_harness.supports_mcp = true;

    for (flag, spec_val, want_load, want_src) in cases {
        let mut spec = simple_spec(vec![simple_task("task-001", "t")]);
        spec.user_customizations = spec_val;
        let choice = choose_user_customizations(flag, &spec, &mcp_harness);
        assert_eq!(choice.load, want_load);
        assert_eq!(choice.source, want_src);
        assert!(!choice.ignored);
    }

    // Backend without MCP ignores explicit request and warns once
    let no_mcp = ScriptedHarness::new();
    let spec = simple_spec(vec![simple_task("task-001", "t")]);
    let choice = choose_user_customizations(Some(true), &spec, &no_mcp);
    assert!(!choice.load);
    assert!(choice.ignored);
    assert!(choice.explicit());

    let warnings = Mutex::new(Vec::<String>::new());
    let warn_cb = |msg: &str| warnings.lock().unwrap().push(msg.to_string());
    let env = resolve_environment(
        &spec,
        &spec_path,
        &no_mcp,
        &[],
        Some(true),
        30,
        None,
        Some(&warn_cb),
    )
    .unwrap();
    assert!(!env.user_customizations());
    assert_eq!(warnings.lock().unwrap().len(), 1);
    assert!(warnings.lock().unwrap()[0].contains("no effect"));

    // Ignored default does not warn
    warnings.lock().unwrap().clear();
    resolve_environment(
        &spec,
        &spec_path,
        &no_mcp,
        &[],
        None,
        30,
        None,
        Some(&warn_cb),
    )
    .unwrap();
    assert!(warnings.lock().unwrap().is_empty());
}

#[test]
fn mcp_field_presence_ablation_and_capability_guards() {
    let tmp = TempDir::new().unwrap();
    let spec_path = tmp.path().join("s.eval.yaml");
    fs::write(&spec_path, "tasks: []\n").unwrap();
    let task = simple_task("task-001", "t");

    let mut mcp_harness = ScriptedHarness::new();
    mcp_harness.supports_mcp = true;

    // Omitted mcp -> None
    let spec_none = simple_spec(vec![task.clone()]);
    let env_none = resolve_environment(
        &spec_none,
        &spec_path,
        &mcp_harness,
        &[],
        None,
        30,
        None,
        None,
    )
    .unwrap();
    let wd = AttemptWorkdir::new(tmp.path());
    let ctx = env_none.context(&task, 1, &wd);
    assert!(ctx.mcp_servers.is_none());
    assert!(ctx.spec_mcp_names.is_empty());

    // Explicitly empty mcp: {} -> Some({})
    let mut spec_empty = simple_spec(vec![task.clone()]);
    spec_empty.has_mcp_field = true;
    let env_empty = resolve_environment(
        &spec_empty,
        &spec_path,
        &mcp_harness,
        &[],
        None,
        30,
        None,
        None,
    )
    .unwrap();
    let ctx_empty = env_empty.context(&task, 1, &wd);
    assert_eq!(ctx_empty.mcp_servers.as_ref().unwrap().len(), 0);

    // Ablated server stays in spec_mcp_names
    let mut spec_mcp = simple_spec(vec![task.clone()]);
    spec_mcp.has_mcp_field = true;
    spec_mcp
        .mcp
        .insert("kept".to_string(), McpServer::stdio("k"));
    spec_mcp
        .mcp
        .insert("cut".to_string(), McpServer::stdio("c"));
    let env_abl = resolve_environment(
        &spec_mcp,
        &spec_path,
        &mcp_harness,
        &["cut".to_string()],
        None,
        30,
        None,
        None,
    )
    .unwrap();
    let ctx_abl = env_abl.context(&task, 1, &wd);
    assert_eq!(
        ctx_abl
            .mcp_servers
            .as_ref()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        vec!["kept"]
    );
    assert!(ctx_abl.spec_mcp_names.contains("cut"));
    assert_eq!(env_abl.ablated, vec!["mcp:cut"]);

    // Unsupported backend refuses MCP with generic or custom hint
    let no_mcp = ScriptedHarness::new();
    let err =
        resolve_environment(&spec_mcp, &spec_path, &no_mcp, &[], None, 30, None, None).unwrap_err();
    assert!(err.to_string().contains("does not support MCP yet"));

    let mut hinted = ScriptedHarness::new();
    hinted.mcp_unsupported_hint = Some("Use a CLI tool instead.".to_string());
    let err2 =
        resolve_environment(&spec_mcp, &spec_path, &hinted, &[], None, 30, None, None).unwrap_err();
    assert!(err2.to_string().contains("Use a CLI tool instead."));
    assert!(!err2.to_string().contains("does not support MCP yet"));

    // Ablating every server allows running on a backend without MCP
    let env_all_cut = resolve_environment(
        &spec_mcp,
        &spec_path,
        &no_mcp,
        &["kept".to_string(), "cut".to_string()],
        None,
        30,
        None,
        None,
    )
    .unwrap();
    assert_eq!(env_all_cut.base.mcp_servers.as_ref().unwrap().len(), 0);
}

#[test]
fn ablated_skills_stay_in_spec_names_and_drop_activation_expectations() {
    let tmp = TempDir::new().unwrap();
    write_skill(tmp.path(), "a", "body a");
    write_skill(tmp.path(), "b", "body b");
    let spec_path = tmp.path().join("s.eval.yaml");
    fs::write(&spec_path, "tasks: []\n").unwrap();

    let mut task = simple_task("task-001", "t");
    task.activates = Some(vec!["a".to_string()]);
    let mut spec = simple_spec(vec![task.clone()]);
    spec.skills = vec![skill_entry("./a/SKILL.md"), skill_entry("./b/SKILL.md")];

    let mut harness = ScriptedHarness::new();
    harness.supports_mcp = true;

    let full = resolve_environment(&spec, &spec_path, &harness, &[], None, 45, None, None).unwrap();
    assert_eq!(full.expected_activation(&task), Some(vec!["a".to_string()]));

    let ablated = resolve_environment(
        &spec,
        &spec_path,
        &harness,
        &["b".to_string()],
        None,
        45,
        None,
        None,
    )
    .unwrap();
    assert!(ablated.expected_activation(&task).is_none());
    assert_eq!(
        ablated
            .base
            .skill_refs
            .iter()
            .map(|r| r.name.as_str())
            .collect::<Vec<_>>(),
        vec!["a"]
    );
    assert!(ablated.base.spec_skill_names.contains("a"));
    assert!(ablated.base.spec_skill_names.contains("b"));
}

#[test]
fn history_refusal_hints_list_all_four_history_capable_backends() {
    let tmp = TempDir::new().unwrap();
    fs::write(
        tmp.path().join("h.history.yaml"),
        "- user: hi\n- assistant: hello\n",
    )
    .unwrap();
    let spec_path = tmp.path().join("s.eval.yaml");
    fs::write(
        &spec_path,
        "tasks:\n  - name: t\n    history: ./h.history.yaml\n    prompt: p\n    expect: x\n",
    )
    .unwrap();
    let spec = load_spec(&spec_path).unwrap();

    let history_capable: std::collections::BTreeSet<&str> = VALID_BACKENDS
        .iter()
        .copied()
        .filter(|b| get_harness(b, None, None).unwrap().supports_history())
        .collect();
    assert_eq!(
        history_capable,
        ["claude-code", "codex", "opencode", "pi"]
            .into_iter()
            .collect()
    );

    let flag_re = Regex::new(r"--model\s+([a-z0-9_-]+)").unwrap();
    let quoted_re = Regex::new(r"'([a-z0-9_-]+)'").unwrap();

    // Generic hint from environment.rs
    let stub = ScriptedHarness::new();
    let err = resolve_environment(&spec, &spec_path, &stub, &[], None, 30, None, None).unwrap_err();
    assert!(matches!(
        err,
        EnvironmentError::Harness(HarnessError::Configuration(_))
    ));
    let msg = err.to_string();
    let hint = msg.split_once("\n\n").unwrap().1;
    let generic_flags: std::collections::BTreeSet<&str> = flag_re
        .captures_iter(hint)
        .map(|c| c.get(1).unwrap().as_str())
        .collect();
    let generic_quoted: std::collections::BTreeSet<&str> = quoted_re
        .captures_iter(hint)
        .map(|c| c.get(1).unwrap().as_str())
        .collect();
    assert_eq!(generic_flags, history_capable);
    assert_eq!(generic_quoted, history_capable);

    // Per-backend hints for hermes and antigravity
    for unsupported in ["hermes", "antigravity"] {
        let h = get_harness(unsupported, None, None).unwrap();
        assert!(!h.supports_history());
        let berr = resolve_environment(&spec, &spec_path, h.as_ref(), &[], None, 30, None, None)
            .unwrap_err();
        let bmsg = berr.to_string();
        let bhint = bmsg.split_once("\n\n").unwrap().1;
        let bflags: std::collections::BTreeSet<&str> = flag_re
            .captures_iter(bhint)
            .map(|c| c.get(1).unwrap().as_str())
            .collect();
        assert_eq!(bflags, history_capable, "hint mismatch for {unsupported}");
    }
}

#[test]
fn get_harness_seam_resolves_all_backends_and_aliases() {
    for &name in VALID_BACKENDS {
        let h = get_harness(name, Some("m"), Some("high")).unwrap();
        assert_eq!(h.name(), name);
        assert_eq!(h.model(), Some("m"));
        assert_eq!(h.effort(), Some("high"));
        assert!(h.supports_mcp());
    }
    assert_eq!(
        get_harness("claude", None, None).unwrap().name(),
        "claude-code"
    );
    assert_eq!(
        get_harness("claude_code", None, None).unwrap().name(),
        "claude-code"
    );
    assert_eq!(
        get_harness("agy", None, None).unwrap().name(),
        "antigravity"
    );
    let err = get_harness("unknown-agent", None, None)
        .err()
        .expect("unknown backend must fail");
    assert!(err.to_string().contains("Unknown backend"));
}
