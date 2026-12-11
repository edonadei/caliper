use std::fs;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};

use caliper_core::{
    AggregateScore, AttemptRecord, Outcome, RunMeta, RunResults, TaskResult, TokenUsage,
    TranscriptTurn,
};
use caliper_runtime::runstore::{RunStore, RunStoreError, UnreadableRun, UnusableResultsRoot};
use chrono::{DateTime, TimeZone, Utc};
use proptest::prelude::*;
use serde_json::{json, Value};
use tempfile::TempDir;

static CWD_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

fn make_meta(spec: &str, at: DateTime<Utc>) -> RunMeta {
    RunMeta {
        spec: spec.to_string(),
        timestamp: at,
        k: 3,
        backend: "claude-code".to_string(),
        model: None,
        effort: None,
        effort_source: None,
        era: None,
        ablated: Vec::new(),
        mcp_servers: None,
        user_customizations: false,
        loaded_user_customizations: None,
        judge_backend: None,
        judge_model: None,
        judge_effort: None,
        judge_prompt_version: None,
        cli_version: None,
        judge_cli_version: None,
        interrupted: false,
        hook_failures: Vec::new(),
    }
}

fn make_attempt(attempt: usize, output: &str, outcome: Outcome) -> AttemptRecord {
    AttemptRecord {
        attempt,
        output: output.to_string(),
        duration_seconds: 1.0,
        outcome,
        hook_failures: Vec::new(),
        usage: None,
        transcript: None,
        cheat_evidence: Vec::new(),
        activated: None,
        activation_passed: None,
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

fn sample_results(spec: &str, at: Option<DateTime<Utc>>) -> RunResults {
    let ts = at.unwrap_or_else(|| Utc.with_ymd_and_hms(2026, 8, 29, 10, 30, 0).unwrap());
    RunResults {
        run: make_meta(spec, ts),
        skill_snapshots: Vec::new(),
        task_results: Vec::new(),
        aggregate: AggregateScore::from_task_results(&[], 3, None),
    }
}

// --- saving ------------------------------------------------------------------

#[test]
fn save_round_trips_through_load() {
    let tmp = TempDir::new().unwrap();
    let store = RunStore::new(tmp.path());
    let mut results = sample_results("my-skill", None);
    results.run.model = Some("claude-sonnet-5".to_string());
    results.run.interrupted = true;
    results.run.mcp_servers = Some(vec!["wiki".to_string()]);

    let mut att = make_attempt(2, "Found intro", Outcome::TaskFail);
    att.duration_seconds = 3.25;
    att.assert_evidence = Some("missing usage section".to_string());
    att.activated = Some(vec!["research".to_string()]);
    att.activation_passed = Some(true);
    att.usage = Some(TokenUsage {
        input_tokens: Some(17),
        output_tokens: Some(5),
        cache_read_tokens: None,
        cache_creation_tokens: None,
    });
    let mut tool_input = serde_json::Map::new();
    tool_input.insert("repo".to_string(), Value::String("caliper".to_string()));
    att.transcript = Some(vec![
        TranscriptTurn {
            role: "tool_use".to_string(),
            content: "read wiki".to_string(),
            tool_name: Some("mcp__wiki__read".to_string()),
            tool_input: Some(tool_input),
            tool_output: None,
            duration_seconds: None,
        },
        TranscriptTurn {
            role: "tool_result".to_string(),
            content: "intro".to_string(),
            tool_name: Some("mcp__wiki__read".to_string()),
            tool_input: None,
            tool_output: Some("intro".to_string()),
            duration_seconds: None,
        },
    ]);

    results.task_results = vec![TaskResult {
        task_id: "task-007".to_string(),
        task_name: "Read the wiki".to_string(),
        attempts: vec![att],
        activation_expected: Some(vec!["research".to_string()]),
        expect: Some("names the sections".to_string()),
        prompt: None,
    }];
    results.aggregate = AggregateScore::from_task_results(&results.task_results, 3, None);

    let saved = store.save(&results).unwrap();
    assert_eq!(RunStore::load(&saved).unwrap(), results);
}

#[test]
fn save_refuses_spec_name_that_is_not_one_directory() {
    for spec in ["", ".", "..", "../outside", "a/b"] {
        let tmp = TempDir::new().unwrap();
        let err = RunStore::new(tmp.path())
            .save(&sample_results(spec, None))
            .unwrap_err();
        assert!(matches!(err, RunStoreError::InvalidSpecName(_)));
        assert!(err.to_string().contains("spec name"));
        assert!(!tmp.path().join(".caliper").exists());
    }
}

#[test]
fn save_files_run_under_its_spec_and_timestamp() {
    let tmp = TempDir::new().unwrap();
    let store = RunStore::new(tmp.path());
    let at = Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).unwrap();
    let saved = store.save(&sample_results("my-skill", Some(at))).unwrap();

    assert_eq!(
        saved.parent().unwrap(),
        tmp.path().join(".caliper").join("results").join("my-skill")
    );
    assert_eq!(
        saved.file_stem().unwrap().to_str().unwrap(),
        "2026-01-02T03-04-05Z"
    );
    assert!(store.has_spec("my-skill"));
    assert!(!store.has_spec("other"));
}

#[test]
fn two_runs_of_one_spec_sit_side_by_side() {
    let tmp = TempDir::new().unwrap();
    let store = RunStore::new(tmp.path());
    let first = store
        .save(&sample_results(
            "my-skill",
            Some(Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap()),
        ))
        .unwrap();
    let second = store
        .save(&sample_results(
            "my-skill",
            Some(Utc.with_ymd_and_hms(2026, 1, 2, 0, 0, 0).unwrap()),
        ))
        .unwrap();
    assert_eq!(store.runs("my-skill"), vec![first, second]);
}

#[test]
fn two_runs_in_the_same_second_both_survive() {
    let tmp = TempDir::new().unwrap();
    let store = RunStore::new(tmp.path());

    let mut first_results = sample_results("my-skill", None);
    first_results.run.model = Some("first-model".to_string());
    first_results.task_results = vec![TaskResult {
        task_id: "task-001".to_string(),
        task_name: "One".to_string(),
        attempts: vec![make_attempt(1, "first output", Outcome::Pass)],
        activation_expected: None,
        expect: None,
        prompt: None,
    }];
    first_results.aggregate =
        AggregateScore::from_task_results(&first_results.task_results, 3, None);

    let mut second_results = sample_results("my-skill", None);
    second_results.run.model = Some("second-model".to_string());
    second_results.task_results = vec![TaskResult {
        task_id: "task-001".to_string(),
        task_name: "One".to_string(),
        attempts: vec![make_attempt(1, "second output", Outcome::Pass)],
        activation_expected: None,
        expect: None,
        prompt: None,
    }];
    second_results.aggregate =
        AggregateScore::from_task_results(&second_results.task_results, 3, None);

    let first = store.save(&first_results).unwrap();
    let second = store.save(&second_results).unwrap();

    assert_ne!(first, second);
    assert!(first.exists());
    assert!(second.exists());
    assert_eq!(
        second.file_stem().unwrap().to_str().unwrap(),
        format!("{}-2", first.file_stem().unwrap().to_str().unwrap())
    );
    assert_eq!(
        RunStore::load(&first).unwrap().run.model.as_deref(),
        Some("first-model")
    );
    assert_eq!(
        RunStore::load(&second).unwrap().run.model.as_deref(),
        Some("second-model")
    );
    assert_eq!(
        RunStore::load(&first).unwrap().task_results[0].attempts[0].output,
        "first output"
    );
    assert_eq!(
        RunStore::load(&second).unwrap().task_results[0].attempts[0].output,
        "second output"
    );
}

#[test]
fn same_second_runs_are_listed_in_the_order_they_were_saved() {
    let tmp = TempDir::new().unwrap();
    let store = RunStore::new(tmp.path());
    let mut expected: Vec<PathBuf> = (0..11)
        .map(|_| store.save(&sample_results("my-skill", None)).unwrap())
        .collect();
    let later = store
        .save(&sample_results(
            "my-skill",
            Some(Utc.with_ymd_and_hms(2026, 8, 29, 10, 30, 1).unwrap()),
        ))
        .unwrap();
    expected.push(later);

    assert_eq!(store.runs("my-skill"), expected);
}

#[test]
fn latest_and_disambiguated_runs_resolve_correctly() {
    let tmp = TempDir::new().unwrap();
    let store = RunStore::new(tmp.path());
    let _first = store.save(&sample_results("my-skill", None)).unwrap();
    let second = store.save(&sample_results("my-skill", None)).unwrap();

    assert_eq!(store.resolve("my-skill", None), Some(second.clone()));
    let stem = second.file_stem().unwrap().to_str().unwrap();
    assert_eq!(store.resolve("my-skill", Some(stem)), Some(second));
}

// --- resolving & enumerating -------------------------------------------------

#[test]
fn resolve_handles_json_paths_bare_specs_named_runs_and_missing_entries() {
    let tmp = TempDir::new().unwrap();
    let store = RunStore::new(tmp.path());

    let r1 = store
        .save(&sample_results(
            "my-skill",
            Some(Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap()),
        ))
        .unwrap();
    let r3 = store
        .save(&sample_results(
            "my-skill",
            Some(Utc.with_ymd_and_hms(2026, 3, 1, 0, 0, 0).unwrap()),
        ))
        .unwrap();
    let _r2 = store
        .save(&sample_results(
            "my-skill",
            Some(Utc.with_ymd_and_hms(2026, 2, 1, 0, 0, 0).unwrap()),
        ))
        .unwrap();

    assert_eq!(store.resolve(r1.to_str().unwrap(), None), Some(r1.clone()));
    assert_eq!(
        store.resolve(tmp.path().join("gone.json").to_str().unwrap(), None),
        None
    );
    assert_eq!(store.resolve("my-skill", None), Some(r3.clone()));
    assert_eq!(
        store.resolve("my-skill", Some("2026-01-01T00-00-00Z")),
        Some(r1)
    );
    assert_eq!(
        store.resolve("my-skill", Some("2025-01-01T00-00-00Z")),
        None
    );
    assert_eq!(store.resolve("never-run", None), None);
    assert_eq!(store.resolve("evals/my-skill.eval.yaml", None), Some(r3));

    fs::create_dir_all(store.spec_dir("empty")).unwrap();
    assert_eq!(store.resolve("empty", None), None);
}

#[test]
fn specs_lists_only_directories_holding_runs() {
    let tmp = TempDir::new().unwrap();
    let store = RunStore::new(tmp.path());
    assert_eq!(store.specs().unwrap(), Vec::<String>::new());
    assert_eq!(store.runs("never-run"), Vec::<PathBuf>::new());

    store.save(&sample_results("beta", None)).unwrap();
    store.save(&sample_results("alpha", None)).unwrap();
    fs::create_dir_all(store.spec_dir("empty")).unwrap();
    fs::write(store.results_dir().join("stray.json"), "{}").unwrap();

    assert_eq!(store.specs().unwrap(), vec!["alpha", "beta"]);
}

#[test]
fn check_rejects_unusable_results_root() {
    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join(".caliper"), "not a dir").unwrap();
    let store = RunStore::new(tmp.path());
    assert!(matches!(store.check(), Err(UnusableResultsRoot(_))));
    assert!(matches!(
        store.save(&sample_results("demo", None)),
        Err(RunStoreError::UnusableRoot(_))
    ));
}

#[test]
fn no_results_diagnostics_cover_all_branches() {
    let tmp = TempDir::new().unwrap();
    let store = RunStore::new(tmp.path());
    assert!(store.no_results("demo").contains("No evaluation results"));

    let other = tmp.path().join("hosts");
    fs::write(&other, "127.0.0.1 localhost\n").unwrap();
    store.save(&sample_results("my-skill", None)).unwrap();

    assert_eq!(store.resolve(other.to_str().unwrap(), None), None);
    assert!(store
        .no_results(other.to_str().unwrap())
        .contains("is not a results file"));
    assert!(store
        .no_results("missing")
        .contains("No results found for 'missing'"));
}

// --- unreadable runs ---------------------------------------------------------

#[test]
fn load_names_unreadable_files_and_rejects_invalid_json_or_impossible_numbers() {
    let tmp = TempDir::new().unwrap();
    let store = RunStore::new(tmp.path());

    let bad = store.spec_dir("my-skill").join("2026-01-01T00-00-00Z.json");
    fs::create_dir_all(bad.parent().unwrap()).unwrap();
    fs::write(&bad, "not json at all").unwrap();
    let err: UnreadableRun = RunStore::load(&bad).unwrap_err();
    assert!(err.to_string().contains(&bad.display().to_string()));

    let other = tmp.path().join("other.json");
    fs::write(&other, r#"{"hello": "world"}"#).unwrap();
    assert!(RunStore::load(&other).is_err());

    // Impossible numbers.
    let cases: &[(&str, &str, Value)] = &[
        ("aggregate", "avg_score", json!(2.5)),
        ("aggregate", "avg_score", json!(-0.1)),
        ("aggregate", "scored_tasks", json!(-1)),
        ("run", "k", json!(0)),
    ];
    for &(section, key, ref val) in cases {
        let saved = store.save(&sample_results("my-skill", None)).unwrap();
        let mut doc: Value = serde_json::from_str(&fs::read_to_string(&saved).unwrap()).unwrap();
        doc[section][key] = val.clone();
        fs::write(&saved, serde_json::to_string(&doc).unwrap()).unwrap();
        assert!(
            RunStore::load(&saved).is_err(),
            "accepted impossible {section}.{key}={val}"
        );
    }

    // Raw NaN token.
    let saved = store.save(&sample_results("my-skill", None)).unwrap();
    let raw = fs::read_to_string(&saved)
        .unwrap()
        .replace("\"avg_score\": 0.0", "\"avg_score\": NaN");
    fs::write(&saved, raw).unwrap();
    assert!(RunStore::load(&saved).is_err());
}

// --- discovery ---------------------------------------------------------------

fn canon(path: &std::path::Path) -> PathBuf {
    let p = fs::canonicalize(path).unwrap();
    #[cfg(windows)]
    if let Some(raw) = p.to_str() {
        if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = raw.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    p
}

#[test]
fn discover_finds_nearest_root_repo_boundary_and_fallback() {
    let _g = CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let orig = std::env::current_dir().unwrap();

    // 1. Nearest .caliper wins over parent .caliper and .git.
    let tmp = TempDir::new().unwrap();
    let root = canon(tmp.path());
    fs::create_dir(root.join(".git")).unwrap();
    let package = root.join("packages").join("foo");
    fs::create_dir_all(package.join(".caliper")).unwrap();
    fs::create_dir(root.join(".caliper")).unwrap();
    std::env::set_current_dir(&package).unwrap();
    assert_eq!(RunStore::discover(None).root(), package.as_path());

    // 2. Walks up to existing .caliper root.
    let deep = root.join("evals").join("nested");
    fs::create_dir_all(&deep).unwrap();
    std::env::set_current_dir(&deep).unwrap();
    assert_eq!(RunStore::discover(None).root(), root.as_path());

    // 3. Explicit start path.
    assert_eq!(RunStore::discover(Some(&deep)).root(), root.as_path());

    // 4. Names repo root when no .caliper exists, without creating .caliper.
    let tmp2 = TempDir::new().unwrap();
    let root2 = canon(tmp2.path());
    fs::create_dir(root2.join(".git")).unwrap();
    let spec_dir = root2.join("evals");
    fs::create_dir(&spec_dir).unwrap();
    std::env::set_current_dir(&spec_dir).unwrap();
    let store = RunStore::discover(None);
    assert_eq!(store.root(), root2.as_path());
    assert!(!store.caliper_dir().exists());

    // 5. Does not reach past .git boundary (including .git worktree file).
    let tmp3 = TempDir::new().unwrap();
    let root3 = canon(tmp3.path());
    fs::create_dir(root3.join(".caliper")).unwrap();
    let repo = root3.join("repo");
    fs::create_dir(&repo).unwrap();
    fs::write(repo.join(".git"), "gitdir: /some/worktree\n").unwrap();
    assert_eq!(RunStore::discover(Some(&repo)).root(), repo.as_path());

    // 6. Falls back to start directory outside any repo or .caliper.
    let tmp4 = TempDir::new().unwrap();
    let work = canon(tmp4.path()).join("work");
    fs::create_dir(&work).unwrap();
    assert_eq!(RunStore::discover(Some(&work)).root(), work.as_path());

    std::env::set_current_dir(&orig).unwrap();
}

proptest! {
    #[test]
    fn prop_same_second_save_preserves_insertion_order(count in 1usize..15) {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path());
        let saved: Vec<PathBuf> = (0..count)
            .map(|_| store.save(&sample_results("prop-spec", None)).unwrap())
            .collect();
        prop_assert_eq!(store.runs("prop-spec"), saved);
    }
}
