use std::fs;
use std::path::{Path, PathBuf};

use caliper_core::{
    assert_script_path, is_usable_spec_name, load_history, load_spec, parse_spec_str,
    parse_yaml_unique, spec_name, EvalSpec, GitSkillSource, McpServer, PlantedShellCall,
    PlantedTurn, SkillEntry, TaskSpec, DEFAULT_USER_CUSTOMIZATIONS,
};
use tempfile::TempDir;

const TASK: &str = "tasks:\n  - name: t\n    prompt: p\n    assert: assert True\n";

fn write_spec(dir: &Path, text: &str) -> PathBuf {
    let p = dir.join("s.eval.yaml");
    fs::write(&p, text).unwrap();
    p
}

#[test]
fn load_spec_accepts_skill_neighbourhood_and_bare_agent() {
    const { assert!(DEFAULT_USER_CUSTOMIZATIONS) };
    let tmp = TempDir::new().unwrap();
    let spec = load_spec(&write_spec(
        tmp.path(),
        &format!("skills:\n  - ./SKILL.md\n  - ../evaluate-skill/SKILL.md\n{TASK}"),
    ))
    .unwrap();
    assert_eq!(
        spec.skills,
        vec![
            SkillEntry::Path("./SKILL.md".to_string()),
            SkillEntry::Path("../evaluate-skill/SKILL.md".to_string()),
        ]
    );
    assert_eq!(spec.tasks[0].id, "task-001");
    assert!(!spec.has_mcp_field);

    let bare = load_spec(&write_spec(tmp.path(), TASK)).unwrap();
    assert!(bare.skills.is_empty());
    assert!(bare.user_customizations.is_none());
}

#[test]
fn load_spec_rejects_old_singular_skill_and_removed_engine_keys() {
    let tmp = TempDir::new().unwrap();

    let err = load_spec(&write_spec(
        tmp.path(),
        &format!("skill:\n  path: ./SKILL.md\n{TASK}"),
    ))
    .unwrap_err();
    assert!(err.is_unreadable());
    let msg = err.to_string();
    assert!(msg.contains("skills:"), "msg={msg}");
    assert!(msg.contains("- ./SKILL.md"), "msg={msg}");

    for (removed, needle, flag) in [
        (
            "skill:\n  path: ./SKILL.md\n  backend: codex\n",
            "skill.backend",
            "--model",
        ),
        (
            "skill:\n  path: ./SKILL.md\n  model: claude-sonnet-4-6\n",
            "skill.model",
            "--model",
        ),
        (
            "skills:\n  - ./SKILL.md\njudge:\n  backend: codex\n",
            "judge",
            "--judge-model",
        ),
    ] {
        let err = load_spec(&write_spec(tmp.path(), &format!("{removed}{TASK}"))).unwrap_err();
        assert!(err.is_unreadable());
        let msg = err.to_string();
        assert!(msg.contains(needle), "expected {needle} in {msg}");
        assert!(msg.contains(flag), "expected {flag} in {msg}");
    }
}

#[test]
fn activates_check_rules() {
    let tmp = TempDir::new().unwrap();

    let s1 = load_spec(&write_spec(
        tmp.path(),
        "skills:\n  - ./SKILL.md\ntasks:\n  - name: t\n    prompt: p\n    activates: [my-skill]\n",
    ))
    .unwrap();
    assert_eq!(s1.tasks[0].activates, Some(vec!["my-skill".to_string()]));

    // Empty activates: [] asserts silence and satisfies the at-least-one-check rule.
    let s2 = load_spec(&write_spec(
        tmp.path(),
        "skills:\n  - ./SKILL.md\ntasks:\n  - name: t\n    prompt: p\n    activates: []\n",
    ))
    .unwrap();
    assert_eq!(s2.tasks[0].activates, Some(vec![]));

    // Neither expect, assert, nor activates -> rejected.
    let err = load_spec(&write_spec(
        tmp.path(),
        "tasks:\n  - name: t\n    prompt: p\n",
    ))
    .unwrap_err();
    assert!(err.is_validation());
    assert!(err.to_string().contains("activates"));

    // Both expect and activates allowed.
    let s3 = load_spec(&write_spec(
        tmp.path(),
        "skills:\n  - ./SKILL.md\ntasks:\n  - name: t\n    prompt: p\n    expect: It works.\n    activates: [my-skill]\n",
    ))
    .unwrap();
    assert_eq!(s3.tasks[0].expect.as_deref(), Some("It works."));
    assert_eq!(s3.tasks[0].activates, Some(vec!["my-skill".to_string()]));

    // Omitted activates defaults to None.
    let s4 = load_spec(&write_spec(
        tmp.path(),
        &format!("skills:\n  - ./SKILL.md\n{TASK}"),
    ))
    .unwrap();
    assert!(s4.tasks[0].activates.is_none());
}

#[test]
fn forbidden_files_supports_lookarounds_and_rejects_invalid_regex_with_index() {
    let tmp = TempDir::new().unwrap();
    // Lookaround pattern (Python `re` feature requiring `fancy_regex`).
    let ok = load_spec(&write_spec(
        tmp.path(),
        &format!("sandbox:\n  forbidden_files:\n    - '(?!allow)\\.secret$'\n{TASK}"),
    ))
    .unwrap();
    assert_eq!(ok.sandbox.forbidden_files.len(), 1);

    let err = load_spec(&write_spec(
        tmp.path(),
        &format!("sandbox:\n  forbidden_files:\n    - ok\\.txt\n    - '[unclosed'\n{TASK}"),
    ))
    .unwrap_err();
    assert!(err.is_validation());
    let msg = err.to_string();
    assert!(msg.contains("forbidden_files"), "msg={msg}");
    assert!(msg.contains("[1]"), "msg={msg}");
    assert!(msg.contains("[unclosed"), "msg={msg}");
}

#[test]
fn assert_script_resolution_and_inline_code() {
    let tmp = TempDir::new().unwrap();
    assert_eq!(
        assert_script_path(" ./check.py ", tmp.path()),
        Some(tmp.path().join("./check.py"))
    );
    assert_eq!(assert_script_path("assert True", tmp.path()), None);
    assert_eq!(assert_script_path("import os\n# x.py", tmp.path()), None);

    let err = load_spec(&write_spec(
        tmp.path(),
        "tasks:\n  - name: t\n    prompt: p\n    assert: ./nope.py\n",
    ))
    .unwrap_err();
    assert!(err.is_validation());
    assert!(err.to_string().contains("assert script not found"));
    assert!(err.to_string().contains("nope.py"));

    fs::write(tmp.path().join("check.py"), "assert True\n").unwrap();
    let ok = load_spec(&write_spec(
        tmp.path(),
        "tasks:\n  - name: t\n    prompt: p\n    assert: ./check.py\n",
    ))
    .unwrap();
    assert_eq!(ok.tasks[0].assert_script.as_deref(), Some("./check.py"));

    let inline = load_spec(&write_spec(
        tmp.path(),
        "tasks:\n  - name: t\n    prompt: p\n    assert: |\n      import os\n      assert os.path.exists('x.py')\n",
    ))
    .unwrap();
    assert_eq!(
        inline.tasks[0].assert_script.as_deref(),
        Some("import os\nassert os.path.exists('x.py')\n")
    );
}

#[test]
fn unknown_keys_duplicate_keys_merge_keys_and_blank_checks() {
    let tmp = TempDir::new().unwrap();

    for typo in ["asert: assert True", "activate: [my-skill]", "a[/b]: x"] {
        let key = typo.split(':').next().unwrap();
        let err = load_spec(&write_spec(
            tmp.path(),
            &format!("tasks:\n  - name: t\n    prompt: p\n    expect: ok\n    {typo}\n"),
        ))
        .unwrap_err();
        assert!(err.is_validation());
        assert!(err.to_string().contains(key), "err={err}");
    }

    let err = load_spec(&write_spec(
        tmp.path(),
        &format!("sandbox:\n  forbiden_files: ['x']\n{TASK}"),
    ))
    .unwrap_err();
    assert!(err.is_validation());
    assert!(err.to_string().contains("forbiden_files"));

    // Duplicate keys report the offending key name and exact line number.
    let dup_assert =
        "tasks:\n  - name: t\n    prompt: p\n    assert: assert False\n    assert: assert True\n";
    let err = load_spec(&write_spec(tmp.path(), dup_assert)).unwrap_err();
    assert!(err.is_unreadable());
    let msg = err.to_string();
    assert!(msg.contains("duplicate key 'assert'"), "msg={msg}");
    assert!(msg.contains("line 5"), "msg={msg}");

    let dup_tasks = format!("{TASK}{TASK}");
    let err = load_spec(&write_spec(tmp.path(), &dup_tasks)).unwrap_err();
    assert!(err.is_unreadable());
    let msg = err.to_string();
    assert!(msg.contains("duplicate key 'tasks'"), "msg={msg}");
    assert!(msg.contains("line 5"), "msg={msg}");

    // YAML merge key `<<: *base` works and allows overriding merged fields.
    let merged = load_spec(&write_spec(
        tmp.path(),
        "tasks:\n  - &base {name: a, prompt: base, assert: assert True}\n  - <<: *base\n    name: b\n",
    ))
    .unwrap();
    assert_eq!(merged.tasks.len(), 2);
    assert_eq!(merged.tasks[1].name, "b");
    assert_eq!(merged.tasks[1].prompt, "base");

    // Blank check rejected even beside a real check.
    for key in ["assert", "expect"] {
        let other = if key == "assert" {
            "expect: ok"
        } else {
            "assert: assert True"
        };
        let err = load_spec(&write_spec(
            tmp.path(),
            &format!("tasks:\n  - name: t\n    prompt: p\n    {other}\n    {key}: '  '\n"),
        ))
        .unwrap_err();
        assert!(err.is_validation());
        assert!(err.to_string().contains(&format!("`{key}:` is blank")));
    }
}

#[test]
fn unreadable_spec_edge_cases() {
    let tmp = TempDir::new().unwrap();

    // Unusable spec filenames.
    for filename in [".eval.yaml", "..eval.yaml", "...eval.yaml"] {
        let p = tmp.path().join(filename);
        fs::write(&p, TASK).unwrap();
        let err = load_spec(&p).unwrap_err();
        assert!(err.is_unreadable());
        assert!(err.to_string().contains("no usable spec name"));
    }
    assert_eq!(spec_name(Path::new("demo.eval.yaml")), "demo");
    assert_eq!(spec_name(Path::new("demo.yaml")), "demo");
    assert!(is_usable_spec_name("demo"));
    for bad in ["", ".", "..", "../outside", "a/b", "a\\b"] {
        assert!(!is_usable_spec_name(bad), "expected unusable: {bad:?}");
    }

    // Empty / non-mapping / malformed tasks.
    for (text, needle) in [
        ("", "the spec is empty"),
        ("- a\n", "must be a mapping with a `tasks:` list"),
        ("tasks:\n", "`tasks:` must be a list of tasks, not nothing"),
        (
            "tasks: go\n",
            "`tasks:` must be a list of tasks, not a string",
        ),
        (
            "tasks: [foo]\n",
            "task 1 must be a mapping with `name:` and `prompt:`",
        ),
        ("{[a, b]: 1}\n", "unhashable key"),
        ("!!map [1, 2]\n", "must be a mapping"),
    ] {
        let err = load_spec(&write_spec(tmp.path(), text)).unwrap_err();
        assert!(
            err.is_unreadable(),
            "expected unreadable for {text:?}, got {err}"
        );
        assert!(
            err.to_string().contains(needle),
            "expected {needle:?} in {err}"
        );
    }

    // Malformed YAML.
    assert!(
        load_spec(&write_spec(tmp.path(), "\ttasks:\n  - [unclosed\n"))
            .unwrap_err()
            .is_unreadable()
    );

    // Non-UTF-8 bytes.
    let bad_utf8 = tmp.path().join("bad.eval.yaml");
    fs::write(&bad_utf8, [0xff, 0xfe, 0x00, 0x00]).unwrap();
    let err = load_spec(&bad_utf8).unwrap_err();
    assert!(err.is_unreadable());
    assert!(err.to_string().contains("codec can't decode"));

    // Directory path.
    let dir = tmp.path().join("dir.eval.yaml");
    fs::create_dir(&dir).unwrap();
    let err = load_spec(&dir).unwrap_err();
    assert!(err.is_unreadable());
    assert!(err.to_string().contains("dir.eval.yaml"));
}

#[test]
fn task_uniqueness_and_id_numbering() {
    let err = parse_spec_str("tasks: []\n", None).unwrap_err();
    assert!(err.is_validation());
    assert!(err.to_string().contains("at least one task"));

    let dup_names = "tasks:\n  - {name: a, prompt: x, assert: assert True}\n  - {name: a, prompt: y, assert: assert True}\n";
    let err = parse_spec_str(dup_names, None).unwrap_err();
    assert!(err.is_validation());
    assert!(err.to_string().contains("two tasks are named 'a'"));

    let mut spec = EvalSpec {
        skills: vec![],
        sandbox: Default::default(),
        mcp: Default::default(),
        user_customizations: None,
        has_mcp_field: false,
        tasks: vec![
            TaskSpec {
                id: String::new(),
                name: "a".into(),
                history: None,
                prompt: "p".into(),
                expect: None,
                assert_script: Some("assert True".into()),
                activates: None,
                setup: None,
                cleanup: None,
            },
            TaskSpec {
                id: "mine".into(),
                name: "b".into(),
                history: None,
                prompt: "p".into(),
                expect: None,
                assert_script: Some("assert True".into()),
                activates: None,
                setup: None,
                cleanup: None,
            },
        ],
    };
    spec.validate(None).unwrap();
    assert_eq!(
        spec.tasks.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
        vec!["task-001", "mine"]
    );

    spec.tasks[0].id = "x".into();
    spec.tasks[1].id = "x".into();
    let err = spec.validate(None).unwrap_err();
    assert!(err.to_string().contains("two tasks have the id 'x'"));
}

#[test]
fn mcp_server_schema_validation_and_has_mcp_field() {
    let no_mcp = parse_spec_str(TASK, None).unwrap();
    assert!(!no_mcp.has_mcp_field);
    assert!(no_mcp.mcp.is_empty());

    let empty_mcp = parse_spec_str(&format!("mcp: {{}}\n{TASK}"), None).unwrap();
    assert!(empty_mcp.has_mcp_field);
    assert!(empty_mcp.mcp.is_empty());

    // Explicit `mcp: null` rejected.
    assert!(parse_spec_str(&format!("mcp:\n{TASK}"), None).is_err());

    let stdio_yaml = "\
mcp:
  weather:
    command: python3
    args: [server.py]
    env:
      API_TOKEN: '${MCP_API_TOKEN}'
tasks:
  - name: t
    prompt: p
    expect: e
";
    let spec = parse_spec_str(stdio_yaml, None).unwrap();
    assert!(spec.has_mcp_field);
    let srv = &spec.mcp["weather"];
    assert_eq!(srv.transport, "stdio");
    assert!(!srv.is_remote());
    assert_eq!(srv.command.as_deref(), Some("python3"));
    assert_eq!(srv.args, vec!["server.py"]);
    assert_eq!(srv.env["API_TOKEN"], "${MCP_API_TOKEN}");

    for transport in ["http", "sse"] {
        let remote_yaml = format!(
            "mcp:\n  gdrive:\n    type: {transport}\n    url: https://mcp.example.com/gdrive\n    headers:\n      Authorization: 'Bearer ${{GDRIVE_TOKEN}}'\n{TASK}"
        );
        let spec = parse_spec_str(&remote_yaml, None).unwrap();
        let srv = &spec.mcp["gdrive"];
        assert!(srv.is_remote());
        assert_eq!(srv.transport, transport);
        assert_eq!(srv.url.as_deref(), Some("https://mcp.example.com/gdrive"));
        assert_eq!(srv.headers["Authorization"], "Bearer ${GDRIVE_TOKEN}");
    }

    for bad_name in ["wea ther", "we/ather", "wea.ther", "", "good\n"] {
        let mut spec = parse_spec_str(TASK, None).unwrap();
        spec.mcp
            .insert(bad_name.to_string(), McpServer::stdio("python3"));
        let err = spec.validate(None).unwrap_err();
        assert!(err.to_string().contains("invalid MCP server name"));
    }

    // Mutual exclusion and transport errors.
    assert!(serde_json::from_str::<McpServer>(r#"{"command":"python3","bogus":"x"}"#).is_err());
    let err = serde_json::from_str::<McpServer>(r#"{"type":"http"}"#).unwrap_err();
    assert!(err.to_string().contains("requires a non-empty url"));
    let err = serde_json::from_str::<McpServer>(
        r#"{"type":"http","url":"https://x/mcp","command":"python3"}"#,
    )
    .unwrap_err();
    assert!(err.to_string().contains("stdio-only fields"));
    let err = serde_json::from_str::<McpServer>(r#"{"command":"python3","url":"https://x/mcp"}"#)
        .unwrap_err();
    assert!(err.to_string().contains("remote-only"));
    let err =
        serde_json::from_str::<McpServer>(r#"{"type":"grpc","url":"https://x/mcp"}"#).unwrap_err();
    assert!(err.to_string().contains("invalid MCP server type"));
    let err = serde_json::from_str::<McpServer>(r#"{"command":"   "}"#).unwrap_err();
    assert!(err.to_string().contains("non-empty"));
    assert!(serde_json::from_str::<McpServer>(r#"{"args":["x"]}"#).is_err());
}

#[test]
fn git_skill_source_validation() {
    let spec = parse_spec_str(
        &format!(
            "skills:\n  - ./SKILL.md\n  - repo: owner/name\n    ref: a1b2c3d\n    path: s/SKILL.md\n  - repo: owner/other\n{TASK}"
        ),
        None,
    )
    .unwrap();
    assert_eq!(spec.skills[0], SkillEntry::Path("./SKILL.md".into()));
    assert_eq!(
        spec.skills[1],
        SkillEntry::Git(GitSkillSource {
            repo: "owner/name".into(),
            git_ref: Some("a1b2c3d".into()),
            path: "s/SKILL.md".into(),
        })
    );
    assert_eq!(
        spec.skills[2],
        SkillEntry::Git(GitSkillSource {
            repo: "owner/other".into(),
            git_ref: None,
            path: "SKILL.md".into(),
        })
    );

    let err = parse_spec_str(
        &format!("skills:\n  - repo: owner/name\n    path: skills/tdd\n{TASK}"),
        None,
    )
    .unwrap_err();
    assert!(err.to_string().contains("SKILL.md"), "err={err}");

    for bad_path in [
        "../../etc/SKILL.md",
        "/etc/SKILL.md",
        "..\\../SKILL.md",
        "C:\\outside/SKILL.md",
        "C:/outside/SKILL.md",
        "C:SKILL.md",
        "\\\\server\\share\\SKILL.md",
        "skills\\tdd\\SKILL.md",
    ] {
        let err = parse_spec_str(
            &format!("skills:\n  - repo: owner/name\n    path: {bad_path:?}\n{TASK}"),
            None,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("inside the repo"),
            "path={bad_path:?} err={err}"
        );
    }

    assert!(parse_spec_str(&format!("skills:\n  - ref: main\n{TASK}"), None).is_err());
    assert!(parse_spec_str(
        &format!("skills:\n  - repo: owner/name\n    branch: main\n{TASK}"),
        None,
    )
    .is_err());
}

#[test]
fn planted_history_loads_and_validates_every_malformed_case() {
    let tmp = TempDir::new().unwrap();
    let hist_text = "\
- user: Migrate billing to the ledger API. Start by finding the call sites.
- assistant: Searching for the old client.
  shell:
    - run: grep -rn \"BillingClient(\" src
      output: |
        src/invoice.py:12: client = BillingClient()
- assistant: One call site, in invoice.py.
";
    fs::write(tmp.path().join("h.history.yaml"), hist_text).unwrap();
    let spec_path = write_spec(
        tmp.path(),
        "tasks:\n  - name: t\n    history: ./h.history.yaml\n    prompt: p\n    expect: x\n",
    );
    let task = &load_spec(&spec_path).unwrap().tasks[0];
    assert_eq!(task.history.as_deref(), Some("./h.history.yaml"));
    let turns = task.planted_history(tmp.path()).unwrap().unwrap();
    assert_eq!(
        turns,
        vec![
            PlantedTurn::user(
                "Migrate billing to the ledger API. Start by finding the call sites."
            ),
            PlantedTurn::assistant(
                "Searching for the old client.",
                vec![PlantedShellCall {
                    run: "grep -rn \"BillingClient(\" src".into(),
                    output: "src/invoice.py:12: client = BillingClient()\n".into(),
                }],
            ),
            PlantedTurn::assistant("One call site, in invoice.py.", vec![]),
        ]
    );

    // Missing history file.
    let err = load_history(&tmp.path().join("missing.yaml")).unwrap_err();
    assert!(err.to_string().contains("history file not found"));

    // All 12 malformed history cases from tests/test_history.py.
    let cases = [
        ("", "at least one turn"),
        ("user: hi\n", "a list of turns"),
        ("- hi\n", "turn 1: Input should be"),
        ("- user: hi\n  said: x\n", "turn 1: unknown key `said`"),
        (
            "- user: hi\n  assistant: yo\n",
            "turn 1: a turn has exactly one of",
        ),
        ("- shell: []\n", "turn 1: a turn has exactly one of"),
        (
            "- user: hi\n  shell:\n    - run: ls\n      output: x\n",
            "turn 1: only an assistant",
        ),
        (
            "- user: hi\n- assistant: ok\n  shell:\n    - run: ls\n",
            "turn 2, shell.0.output: Field required",
        ),
        (
            "- user: hi\n- assistant: ''\n",
            "turn 2: an assistant turn needs text",
        ),
        ("- assistant: hi\n", "must start with a user turn"),
        ("- [unclosed\n", "flow sequence"),
        ("- user: a\n  user: b\n", "duplicate key 'user'"),
    ];
    for (idx, (content, needle)) in cases.iter().enumerate() {
        let hpath = tmp.path().join(format!("bad-{idx}.yaml"));
        fs::write(&hpath, content).unwrap();
        let err = load_history(&hpath).unwrap_err();
        assert!(
            err.to_string().contains(needle),
            "case {idx} ({content:?}): expected {needle:?} in {err}"
        );
    }

    // Slash command parsing.
    for (text, expected) in [
        (
            "/repro-first the double dash",
            Some(("repro-first", "the double dash")),
        ),
        ("/repro-first", Some(("repro-first", ""))),
        (
            "/repro-first\nline one\nline two",
            Some(("repro-first", "line one\nline two")),
        ),
        ("/tmp/out.log is full", None),
        ("Run /repro-first please", None),
    ] {
        let got = PlantedTurn::user(text).slash_command();
        assert_eq!(
            got,
            expected.map(|(a, b)| (a.to_string(), b.to_string())),
            "text={text:?}"
        );
    }
}

#[test]
fn parse_yaml_unique_handles_nested_and_flow_duplicates() {
    let err = parse_yaml_unique("- {a: 1, b: 2, a: 3}\n").unwrap_err();
    assert!(err.to_string().contains("duplicate key 'a'"));
    assert!(parse_yaml_unique("a: 1\nb: 2\n").is_ok());

    // Non-string duplicate YAML keys and scalar kind labels.
    for (yaml, needle) in [
        ("true: 1\ntrue: 2\n", "duplicate key True"),
        ("false: 1\nfalse: 2\n", "duplicate key False"),
        ("null: 1\nnull: 2\n", "duplicate key None"),
        ("1: a\n1: b\n", "duplicate key 1"),
        ("-1: a\n-1: b\n", "duplicate key -1"),
        ("1.5: a\n1.5: b\n", "duplicate key 1.5"),
    ] {
        let err = parse_yaml_unique(yaml).unwrap_err();
        assert!(
            err.to_string().contains(needle),
            "yaml={yaml:?}: expected {needle:?} in {err}"
        );
    }

    let tmp = TempDir::new().unwrap();
    for (content, needle) in [
        ("123\n", "a number"),
        ("true\n", "a boolean"),
        ("!custom 123\n", "a number"),
    ] {
        let p = tmp.path().join("scalar.eval.yaml");
        fs::write(&p, content).unwrap();
        let err = load_spec(&p).unwrap_err();
        assert!(
            err.to_string().contains(needle),
            "content={content:?}: expected {needle:?} in {err}"
        );
    }
}
