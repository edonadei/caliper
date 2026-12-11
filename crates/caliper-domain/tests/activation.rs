use caliper_core::{
    AggregateScore, AttemptRecord, ConversationTurn, Outcome, SkillActivationStats, TaskResult,
};
use caliper_domain::{check_activation, ActivationDetector};
use indexmap::IndexMap;
use serde_json::{json, Map, Value};

fn tool(name: &str, input: Value) -> ConversationTurn {
    let map: Map<String, Value> = match input {
        Value::Object(m) => m,
        _ => panic!("tool_input must be a JSON object"),
    };
    ConversationTurn {
        role: "tool_use".to_string(),
        content: format!("[tool: {name}]"),
        tool_name: Some(name.to_string()),
        tool_input: Some(map),
        tool_output: None,
        duration_seconds: None,
    }
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

// --- dedicated tool shape (claude-code, hermes) -----------------------------

#[test]
fn detects_claude_codes_skill_tool_call() {
    let detector = ActivationDetector::new(["unit-normalizer"], ["Skill"]);
    let turns = [tool(
        "Skill",
        json!({"skill": "unit-normalizer", "args": ""}),
    )];
    assert_eq!(
        detector.detect(&turns, None, None),
        Some(strings(&["unit-normalizer"]))
    );
}

#[test]
fn detects_hermes_skill_view_call() {
    let detector = ActivationDetector::new(["unit-normalizer"], ["skill_view"]);
    let turns = [tool("skill_view", json!({"name": "unit-normalizer"}))];
    assert_eq!(
        detector.detect(&turns, None, None),
        Some(strings(&["unit-normalizer"]))
    );
}

#[test]
fn detects_skill_name_key_and_breaks_on_first_non_empty_string() {
    let detector = ActivationDetector::new(["unit-normalizer", "other"], ["Skill"]);
    let turns = [tool(
        "Skill",
        json!({"skill": "", "name": null, "skill_name": "unit-normalizer"}),
    )];
    assert_eq!(
        detector.detect(&turns, None, None),
        Some(strings(&["unit-normalizer"]))
    );

    // Non-empty undeclared `skill` breaks rather than falling through to `name`.
    let turns_break = [tool(
        "Skill",
        json!({"skill": "undeclared", "name": "unit-normalizer"}),
    )];
    assert_eq!(detector.detect(&turns_break, None, None), Some(vec![]));
}

#[test]
fn dedicated_tool_naming_an_undeclared_skill_is_ignored() {
    let detector = ActivationDetector::new(["mine"], ["Skill"]);
    let turns = [tool("Skill", json!({"skill": "something-else"}))];
    assert_eq!(detector.detect(&turns, None, None), Some(vec![]));
}

#[test]
fn dedicated_tool_call_naming_no_skill_is_ignored() {
    let detector = ActivationDetector::new(["unit-normalizer"], ["Skill"]);
    let turns = [tool("Skill", json!({"args": ""}))];
    assert_eq!(detector.detect(&turns, None, None), Some(vec![]));
}

// --- path shape (codex, pi) -------------------------------------------------

#[test]
fn detects_an_absolute_path_read() {
    let detector = ActivationDetector::new(["unit-normalizer"], Vec::<&str>::new());
    let turns = [tool(
        "read",
        json!({"path": "/tmp/caliper-x/.codex/skills/unit-normalizer/SKILL.md"}),
    )];
    assert_eq!(
        detector.detect(&turns, None, None),
        Some(strings(&["unit-normalizer"]))
    );
}

#[test]
fn detects_the_same_activation_written_as_a_relative_path() {
    let detector = ActivationDetector::new(["unit-normalizer"], Vec::<&str>::new());
    let turns = [tool(
        "shell",
        json!({"command": "sed -n '1,240p' .codex/skills/unit-normalizer/SKILL.md"}),
    )];
    assert_eq!(
        detector.detect(&turns, None, None),
        Some(strings(&["unit-normalizer"]))
    );
}

#[test]
fn detects_a_skill_path_inside_an_argv_list() {
    let detector = ActivationDetector::new(["unit-normalizer"], Vec::<&str>::new());
    let turns = [tool(
        "shell",
        json!({
            "command": ["bash", "-lc", "cat .codex/skills/unit-normalizer/SKILL.md"],
            "timeout_ms": 10000
        }),
    )];
    assert_eq!(
        detector.detect(&turns, None, None),
        Some(strings(&["unit-normalizer"]))
    );
}

#[test]
fn a_path_nested_past_the_depth_limit_is_not_read() {
    let mut nested = json!("skills/unit-normalizer/SKILL.md");
    for _ in 0..7 {
        nested = json!({"arg": nested});
    }
    let detector = ActivationDetector::new(["unit-normalizer"], Vec::<&str>::new());
    let turns = [tool("shell", json!({"input": nested}))];
    assert_eq!(detector.detect(&turns, None, None), Some(vec![]));
}

#[test]
fn a_path_at_exact_depth_5_is_read_and_depth_6_is_not() {
    let detector = ActivationDetector::new(["alpha"], Vec::<&str>::new());
    // depth 0: root -> 1: a -> 2: b -> 3: c -> 4: d -> 5: e (string)
    let depth5 = tool(
        "shell",
        json!({"a": {"b": {"c": {"d": {"e": "skills/alpha/SKILL.md"}}}}}),
    );
    assert_eq!(
        detector.detect(&[depth5], None, None),
        Some(strings(&["alpha"]))
    );

    // depth 6: root -> a -> b -> c -> d -> e -> f (string)
    let depth6 = tool(
        "shell",
        json!({"a": {"b": {"c": {"d": {"e": {"f": "skills/alpha/SKILL.md"}}}}}}),
    );
    assert_eq!(detector.detect(&[depth6], None, None), Some(vec![]));
}

#[test]
fn a_declared_skill_read_is_not_credited_to_a_plugin_skill() {
    let detector = ActivationDetector::new(["alpha"], Vec::<&str>::new());
    let turns = [tool(
        "read",
        json!({"path": "/h/.claude/skills/alpha/SKILL.md"}),
    )];
    let extra_names = strings(&["plug:alpha"]);
    let mut extra_paths = IndexMap::new();
    extra_paths.insert(
        "plug:alpha".to_string(),
        "plugins/plug/skills/alpha/SKILL.md".to_string(),
    );
    let found = detector.detect(&turns, Some(&extra_names), Some(&extra_paths));
    assert_eq!(found, Some(strings(&["alpha"])));
}

#[test]
fn listing_the_skills_root_is_not_activation() {
    let detector = ActivationDetector::new(["unit-normalizer"], Vec::<&str>::new());
    let turns = [tool("shell", json!({"command": "ls .codex/skills/"}))];
    assert_eq!(detector.detect(&turns, None, None), Some(vec![]));
}

#[test]
fn a_similarly_named_skill_does_not_match() {
    let detector = ActivationDetector::new(["normalizer"], Vec::<&str>::new());
    let turns = [tool(
        "read",
        json!({"path": "/x/skills/unit-normalizer/SKILL.md"}),
    )];
    assert_eq!(detector.detect(&turns, None, None), Some(vec![]));
}

#[test]
fn a_path_that_only_starts_with_the_skill_file_does_not_match() {
    let detector = ActivationDetector::new(["alpha"], Vec::<&str>::new());
    for command in [
        "cat skills/alpha/SKILL.md.bak",
        "ls skills/alpha/SKILL.md/x",
        "cat skills/alpha/SKILL.md-old",
    ] {
        let turns = [tool("shell", json!({"command": command}))];
        assert_eq!(
            detector.detect(&turns, None, None),
            Some(vec![]),
            "{command}"
        );
    }
}

#[test]
fn the_skill_file_still_matches_wherever_its_path_ends() {
    let detector = ActivationDetector::new(["alpha"], Vec::<&str>::new());
    for command in [
        "cat skills/alpha/SKILL.md",
        "cat 'skills/alpha/SKILL.md'",
        "cat skills/alpha/SKILL.md; ls",
        "cat skills/alpha/SKILL.md && ls",
        "head -5 skills/alpha/SKILL.md\n",
        r"cat skills\alpha\SKILL.md",
    ] {
        let turns = [tool("shell", json!({"command": command}))];
        assert_eq!(
            detector.detect(&turns, None, None),
            Some(strings(&["alpha"])),
            "{command}"
        );
    }
}

// --- the union rule ---------------------------------------------------------

#[test]
fn a_direct_file_read_counts_even_where_a_dedicated_tool_exists() {
    let detector = ActivationDetector::new(["mine"], ["Skill"]);
    let turns = [tool(
        "Read",
        json!({"file_path": "/h/.claude/skills/mine/SKILL.md"}),
    )];
    assert_eq!(
        detector.detect(&turns, None, None),
        Some(strings(&["mine"]))
    );
}

#[test]
fn result_is_a_deduplicated_sorted_set() {
    let detector = ActivationDetector::new(["b-skill", "a-skill"], ["Skill"]);
    let turns = [
        tool("Skill", json!({"skill": "b-skill"})),
        tool("Read", json!({"file_path": "/h/skills/b-skill/SKILL.md"})),
        tool("Skill", json!({"skill": "a-skill"})),
    ];
    assert_eq!(
        detector.detect(&turns, None, None),
        Some(strings(&["a-skill", "b-skill"]))
    );
}

#[test]
fn no_tool_calls_means_nothing_activated() {
    let detector = ActivationDetector::new(["mine"], ["Skill"]);
    let turns = [ConversationTurn::new(
        "assistant",
        "I'll just do it myself.",
    )];
    assert_eq!(detector.detect(&turns, None, None), Some(vec![]));
}

#[test]
fn detection_is_unavailable_when_no_skills_are_declared() {
    let detector = ActivationDetector::new(Vec::<&str>::new(), ["Skill"]);
    assert_eq!(detector.detect(&[], None, None), None);
}

#[test]
fn detect_builtin_returns_none_when_names_none_and_empty_when_names_empty() {
    let detector = ActivationDetector::new(["mine"], ["Skill"]);
    assert_eq!(detector.detect_builtin(&[], None, None), None);
    let empty: Vec<String> = vec![];
    assert_eq!(
        detector.detect_builtin(&[], Some(&empty), None),
        Some(vec![])
    );
}

// --- check_activation (exact set match) -------------------------------------

#[test]
fn check_activation_rules() {
    assert_eq!(
        check_activation(Some(&strings(&["a"])), Some(&strings(&["a"]))),
        Some(true)
    );
    assert_eq!(
        check_activation(Some(&strings(&[])), Some(&strings(&["a"]))),
        Some(false)
    );
    assert_eq!(
        check_activation(Some(&strings(&["a", "b"])), Some(&strings(&["a"]))),
        Some(false)
    );
    assert_eq!(
        check_activation(Some(&strings(&["b", "a"])), Some(&strings(&["a", "b"]))),
        Some(true)
    );
    assert_eq!(
        check_activation(Some(&strings(&[])), Some(&strings(&[]))),
        Some(true)
    );
    assert_eq!(
        check_activation(Some(&strings(&["a"])), Some(&strings(&[]))),
        Some(false)
    );
    assert_eq!(check_activation(Some(&strings(&["a"])), None), None);
    assert_eq!(check_activation(None, Some(&strings(&["a"]))), None);
}

// --- activation scoring parity (test_activation_scoring.py) -----------------

fn attempt(
    n: usize,
    outcome: Outcome,
    activated: Option<&[&str]>,
    activation_passed: Option<bool>,
) -> AttemptRecord {
    AttemptRecord {
        attempt: n,
        output: String::new(),
        duration_seconds: 1.0,
        outcome,
        hook_failures: vec![],
        usage: None,
        transcript: None,
        cheat_evidence: vec![],
        activated: activated.map(strings),
        activation_passed,
        builtin_activated: None,
        assert_passed: None,
        assert_evidence: None,
        autorater_passed: None,
        autorater_reasoning: None,
        autorater_script: None,
        judge_seconds: None,
        tool_seconds: None,
        retries: 0,
    }
}

fn task(name: &str, attempts: Vec<AttemptRecord>, expected: Option<&[&str]>) -> TaskResult {
    TaskResult {
        task_id: "task-001".to_string(),
        task_name: name.to_string(),
        attempts,
        activation_expected: expected.map(strings),
        expect: None,
        prompt: None,
    }
}

#[test]
fn activation_scoring_recall_precision_overfiring_and_spec_order() {
    let unasserted = task(
        "t",
        vec![
            attempt(1, Outcome::Pass, None, None),
            attempt(2, Outcome::Pass, None, None),
        ],
        None,
    );
    assert_eq!(unasserted.activation_score(), None);
    let agg_u = AggregateScore::from_task_results(&[unasserted], 1, None);
    assert_eq!(agg_u.avg_activation_score, None);
    assert_eq!(agg_u.activation_tasks, 0);

    // Judge error counts toward activation; timeout and infra_error do not.
    let mixed = task(
        "t",
        vec![
            attempt(1, Outcome::JudgeError, Some(&["mine"]), Some(true)),
            attempt(2, Outcome::Timeout, Some(&[]), Some(false)),
            attempt(3, Outcome::InfraError, Some(&[]), Some(false)),
            attempt(4, Outcome::Pass, Some(&["mine"]), Some(true)),
        ],
        Some(&["mine"]),
    );
    assert_eq!(mixed.usable(), 1);
    assert_eq!(mixed.activation_usable(), 2);
    assert_eq!(mixed.activation_score(), Some(1.0));

    // Over-firing rate divides by opportunities, not firings.
    let stats = SkillActivationStats {
        skill: "mine".to_string(),
        total: 11,
        expected: 1,
        fired: 2,
        hits: 1,
    };
    assert_eq!(stats.precision(), Some(0.5));
    assert_eq!(stats.unwanted(), 1);
    assert!((stats.unwanted_rate().unwrap() - 0.1).abs() < 1e-12);

    // Dormant declared skill gets a row in spec order, plus undeclared observed after.
    let t = task(
        "t",
        vec![attempt(
            1,
            Outcome::Pass,
            Some(&["zebra", "ghost"]),
            Some(false),
        )],
        Some(&["zebra"]),
    );
    let declared = strings(&["zebra", "alpha"]);
    let agg = AggregateScore::from_task_results(&[t], 1, Some(&declared));
    let names: Vec<&str> = agg
        .activation_per_skill
        .iter()
        .map(|s| s.skill.as_str())
        .collect();
    assert_eq!(names, vec!["zebra", "alpha", "ghost"]);
    let alpha = &agg.activation_per_skill[1];
    assert_eq!(alpha.recall(), None);
    assert_eq!(alpha.unwanted_rate(), Some(0.0));
}
