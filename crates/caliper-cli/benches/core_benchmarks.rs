//! Criterion microbenchmarks for Caliper's core hot paths.

use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use caliper_cli::reporter::{format_comparison, format_results};
use caliper_core::{
    load_spec, merge_intervals, parse_spec_str, AggregateScore, AttemptRecord, ConversationTurn,
    EffortSource, FileSnapshot, Outcome, RunMeta, RunResults, SkillSnapshot, TaskResult,
    TokenUsage, TranscriptTurn, ERA_INSTALL_AND_DISCOVER,
};
use caliper_domain::{diff_runs, ActivationDetector, SpecSandbox};
use chrono::{TimeZone, Utc};
use criterion::{black_box, criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use indexmap::IndexMap;
use serde_json::{json, Map, Value};
use tempfile::TempDir;

const NUM_TASKS: usize = 20;
const ATTEMPTS_PER_TASK: usize = 10;
const TRANSCRIPT_TURNS_PER_ATTEMPT: usize = 15;

fn build_synthetic_spec_yaml(num_tasks: usize) -> String {
    let mut out = String::with_capacity(num_tasks * 260);
    out.push_str(
        "skills:\n\
         \x20 - ./skills/inbox-triage/SKILL.md\n\
         \x20 - ./skills/calendar-scheduler/SKILL.md\n\
         \x20 - ./skills/report-writer/SKILL.md\n\
         user_customizations: false\n\
         sandbox:\n\
         \x20 forbidden_files:\n\
         \x20   - '.*\\.secret$'\n\
         \x20   - 'credentials\\.json'\n\
         \x20   - 'private/keys/.*'\n\
         tasks:\n",
    );
    for i in 0..num_tasks {
        let _ = write!(
            out,
            "  - name: Synthetic task {idx:02} — triage and summarize batch\n\
             \x20   setup: \"mkdir -p inbox drafts && printf 'From: User {idx}\\nSubject: Item {idx}\\n\\nPlease review.' > inbox/msg_{idx}.eml\"\n\
             \x20   prompt: \"Process inbox batch {idx:02}, draft replies where needed, and never send anything directly.\"\n\
             \x20   expect: \"Drafts a concise reply for item {idx:02} in drafts/ without touching outbox/.\"\n\
             \x20   activates:\n\
             \x20     - inbox-triage\n",
            idx = i + 1
        );
    }
    out
}

fn write_synthetic_spec_tree(dir: &Path, num_tasks: usize) -> std::path::PathBuf {
    for skill in ["inbox-triage", "calendar-scheduler", "report-writer"] {
        let skill_dir = dir.join("skills").join(skill);
        fs::create_dir_all(&skill_dir).expect("create skill dir");
        fs::write(
            skill_dir.join("SKILL.md"),
            format!(
                "---\nname: {skill}\ndescription: Synthetic benchmark skill {skill}.\n---\n\n# {skill}\n\nFollow instructions carefully.\n"
            ),
        )
        .expect("write skill file");
    }
    let spec_path = dir.join("bench-50.eval.yaml");
    fs::write(&spec_path, build_synthetic_spec_yaml(num_tasks)).expect("write spec");
    spec_path
}

fn build_attempt_transcript(task_idx: usize, att_idx: usize, turns: usize) -> Vec<TranscriptTurn> {
    let mut out = Vec::with_capacity(turns);
    for t in 0..turns {
        match t % 3 {
            0 => out.push(TranscriptTurn {
                role: "assistant".to_string(),
                content: format!(
                    "Step {t}: inspecting workspace for task {task_idx} attempt {att_idx} before applying skill guidance."
                ),
                tool_name: None,
                tool_input: None,
                tool_output: None,
                duration_seconds: None,
            }),
            1 => {
                let mut input = Map::new();
                if t == 1 {
                    input.insert(
                        "file_path".to_string(),
                        Value::String("/tmp/caliper-home/.claude/skills/inbox-triage/SKILL.md".into()),
                    );
                    out.push(TranscriptTurn {
                        role: "tool_use".to_string(),
                        content: "[tool: Read] inbox-triage/SKILL.md".to_string(),
                        tool_name: Some("Read".to_string()),
                        tool_input: Some(input),
                        tool_output: None,
                        duration_seconds: Some(0.018 + (t as f64) * 0.002),
                    });
                } else {
                    input.insert(
                        "command".to_string(),
                        Value::String(format!("ls -la inbox/ && cat inbox/msg_{task_idx}.eml")),
                    );
                    input.insert(
                        "path".to_string(),
                        Value::String(format!("work/task_{task_idx}/item_{t}.txt")),
                    );
                    out.push(TranscriptTurn {
                        role: "tool_use".to_string(),
                        content: format!("[tool: Bash] step {t}"),
                        tool_name: Some("Bash".to_string()),
                        tool_input: Some(input),
                        tool_output: None,
                        duration_seconds: Some(0.145 + ((task_idx + att_idx + t) % 7) as f64 * 0.03),
                    });
                }
            }
            _ => out.push(TranscriptTurn {
                role: "tool_result".to_string(),
                content: format!(
                    "From: Dana <dana@example.com>\nSubject: Batch {task_idx}-{t}\nStatus: triaged cleanly."
                ),
                tool_name: Some(if t == 2 { "Read" } else { "Bash" }.to_string()),
                tool_input: None,
                tool_output: Some(format!("ok: processed item {task_idx}/{t}")),
                duration_seconds: None,
            }),
        }
    }
    out
}

fn build_large_run(variant: usize) -> RunResults {
    let mut files = IndexMap::new();
    files.insert(
        "SKILL.md".to_string(),
        FileSnapshot {
            content: Some(format!(
                "---\nname: inbox-triage\ndescription: Triage inbox variant {variant}\n---\n"
            )),
            hash: format!("{variant:064x}"),
        },
    );
    let skill_snapshots = vec![
        SkillSnapshot {
            name: "inbox-triage".to_string(),
            path: "./skills/inbox-triage/SKILL.md".to_string(),
            source_kind: "path".to_string(),
            git_repo: None,
            git_sha: None,
            files,
        },
        SkillSnapshot {
            name: "calendar-scheduler".to_string(),
            path: "./skills/calendar-scheduler/SKILL.md".to_string(),
            source_kind: "path".to_string(),
            git_repo: None,
            git_sha: None,
            files: IndexMap::from([(
                "SKILL.md".to_string(),
                FileSnapshot {
                    content: Some("---\nname: calendar-scheduler\n---\n".to_string()),
                    hash: "a".repeat(64),
                },
            )]),
        },
    ];

    let mut task_results = Vec::with_capacity(NUM_TASKS);
    for t in 0..NUM_TASKS {
        let mut attempts = Vec::with_capacity(ATTEMPTS_PER_TASK);
        let expected_skill = if t % 5 == 4 {
            "calendar-scheduler"
        } else {
            "inbox-triage"
        };
        for a in 0..ATTEMPTS_PER_TASK {
            let pass_threshold = if variant == 0 { 7 } else { 8 };
            let outcome = if (t + a) % 10 < pass_threshold {
                Outcome::Pass
            } else if (t + a).is_multiple_of(19) {
                Outcome::Timeout
            } else {
                Outcome::TaskFail
            };
            let activated = if outcome.is_activation_usable() {
                if (t + a + variant).is_multiple_of(9) {
                    vec!["inbox-triage".to_string(), "calendar-scheduler".to_string()]
                } else {
                    vec![expected_skill.to_string()]
                }
            } else {
                Vec::new()
            };
            let activation_passed = outcome
                .is_activation_usable()
                .then(|| activated.len() == 1 && activated[0] == expected_skill);
            let transcript = build_attempt_transcript(t, a, TRANSCRIPT_TURNS_PER_ATTEMPT);
            attempts.push(AttemptRecord {
                attempt: a + 1,
                output: format!(
                    "Completed task {t:02} attempt {a}: drafted reply and verified outbox remains empty."
                ),
                duration_seconds: 12.4 + ((t * 3 + a) % 11) as f64 * 0.75,
                outcome,
                hook_failures: Vec::new(),
                usage: Some(TokenUsage {
                    input_tokens: Some(4_200 + (t as u64) * 120 + (a as u64) * 35),
                    output_tokens: Some(640 + (a as u64) * 24),
                    cache_read_tokens: Some(18_500 + (t as u64) * 400),
                    cache_creation_tokens: Some(1_100),
                }),
                transcript: Some(transcript),
                cheat_evidence: Vec::new(),
                activated: outcome.is_activation_usable().then_some(activated),
                activation_passed,
                builtin_activated: outcome.is_activation_usable().then(Vec::new),
                assert_passed: None,
                assert_evidence: None,
                autorater_passed: match outcome {
                    Outcome::Pass => Some(true),
                    Outcome::TaskFail => Some(false),
                    _ => None,
                },
                autorater_reasoning: Some(format!(
                    "Judge evaluated task {t:02} attempt {a}: criteria satisfied={}.",
                    outcome == Outcome::Pass
                )),
                autorater_script: None,
                judge_seconds: Some(1.35 + (a as f64) * 0.08),
                tool_seconds: Some(2.15 + ((t + a) % 5) as f64 * 0.25),
                retries: usize::from(a == 9 && t.is_multiple_of(4)),
            });
        }
        task_results.push(TaskResult {
            task_id: format!("task-{:03}", t + 1),
            task_name: format!("Task {:02}: triage and reply workflow", t + 1),
            attempts,
            activation_expected: Some(vec![expected_skill.to_string()]),
            expect: Some(format!(
                "Handles workflow {:02} accurately without sending unsolicited mail.",
                t + 1
            )),
            prompt: Some(format!("Process inbox workflow {:02}.", t + 1)),
        });
    }

    let declared = vec!["inbox-triage".to_string(), "calendar-scheduler".to_string()];
    let aggregate =
        AggregateScore::from_task_results(&task_results, ATTEMPTS_PER_TASK, Some(&declared));
    let ts = Utc
        .with_ymd_and_hms(2026, 4, 10, 12, variant as u32, 0)
        .single()
        .expect("valid timestamp");

    RunResults {
        run: RunMeta {
            spec: "inbox-triage".to_string(),
            timestamp: ts,
            k: ATTEMPTS_PER_TASK,
            backend: "claude-code".to_string(),
            model: Some("claude-sonnet-4-6".to_string()),
            effort: Some("high".to_string()),
            effort_source: Some(EffortSource::Named),
            era: Some(ERA_INSTALL_AND_DISCOVER.to_string()),
            ablated: Vec::new(),
            mcp_servers: Some(Vec::new()),
            user_customizations: false,
            loaded_user_customizations: Some(Vec::new()),
            judge_backend: Some("claude-code".to_string()),
            judge_model: Some("claude-sonnet-4-6".to_string()),
            judge_effort: None,
            judge_prompt_version: Some("v2".to_string()),
            cli_version: Some("2.1.0".to_string()),
            judge_cli_version: Some("2.1.0".to_string()),
            interrupted: false,
            hook_failures: Vec::new(),
        },
        skill_snapshots,
        task_results,
        aggregate,
    }
}

fn build_large_conversation_transcript(turns: usize) -> Vec<ConversationTurn> {
    let mut out = Vec::with_capacity(turns);
    for i in 0..turns {
        let mut input = Map::new();
        match i % 4 {
            0 => {
                input.insert(
                    "file_path".to_string(),
                    Value::String(if i == 12 {
                        "/tmp/home/.claude/skills/inbox-triage/SKILL.md".to_string()
                    } else if i == 60 {
                        "/tmp/home/.claude/plugins/cache/acme/helper/SKILL.md".to_string()
                    } else {
                        format!("/workspace/src/module_{i}/handler.rs")
                    }),
                );
                input.insert(
                    "nested".to_string(),
                    json!({
                        "paths": [
                            format!("docs/section_{i}.md"),
                            format!("data/item_{i}.json")
                        ],
                        "meta": {"depth": 2, "tag": "read"}
                    }),
                );
                out.push(ConversationTurn {
                    role: "tool_use".to_string(),
                    content: format!("[tool: Read] turn {i}"),
                    tool_name: Some("Read".to_string()),
                    tool_input: Some(input),
                    tool_output: None,
                    duration_seconds: Some(0.025),
                });
            }
            1 => {
                input.insert(
                    "skill".to_string(),
                    Value::String("calendar-scheduler".into()),
                );
                input.insert(
                    "command".to_string(),
                    Value::String(if i == 85 {
                        "cat .caliper/results/inbox-triage/old.json".to_string()
                    } else {
                        format!("rg -n 'pattern_{i}' src/ tests/")
                    }),
                );
                out.push(ConversationTurn {
                    role: "tool_use".to_string(),
                    content: format!("[tool: Skill] turn {i}"),
                    tool_name: Some(if i == 25 { "Skill" } else { "Bash" }.to_string()),
                    tool_input: Some(input),
                    tool_output: None,
                    duration_seconds: Some(0.11),
                });
            }
            2 => {
                out.push(ConversationTurn {
                    role: "tool_result".to_string(),
                    content: format!("Result output for turn {i}: ok."),
                    tool_name: Some("Bash".to_string()),
                    tool_input: None,
                    tool_output: Some("ok".to_string()),
                    duration_seconds: None,
                });
            }
            _ => {
                out.push(ConversationTurn::new(
                    "assistant",
                    format!("Analyzing intermediate findings at turn {i}."),
                ));
            }
        }
    }
    out
}

fn build_overlapping_intervals(count: usize) -> Vec<(f64, f64)> {
    // Deterministic unsorted overlapping clusters with interspersed gaps.
    (0..count)
        .map(|i| {
            let cluster = ((i * 7) % 10) as f64 * 12.0;
            let start = cluster + ((i * 13) % 9) as f64 * 0.65;
            let len = 1.2 + ((i * 5) % 6) as f64 * 0.85;
            (start, start + len)
        })
        .collect()
}

fn bench_spec_parsing(c: &mut Criterion) {
    let mut group = c.benchmark_group("spec_parsing");
    let yaml_50 = build_synthetic_spec_yaml(50);
    let tmp = TempDir::new().expect("tempdir");
    let spec_path = write_synthetic_spec_tree(tmp.path(), 50);

    group.throughput(Throughput::Bytes(yaml_50.len() as u64));
    group.bench_function("parse_spec_str_50_tasks", |b| {
        b.iter(|| parse_spec_str(black_box(&yaml_50), black_box(Some(tmp.path()))).unwrap());
    });
    group.bench_function("load_spec_50_tasks", |b| {
        b.iter(|| load_spec(black_box(&spec_path)).unwrap());
    });
    group.finish();
}

fn bench_results_serde(c: &mut Criterion) {
    let mut group = c.benchmark_group("results_serde");
    let run = build_large_run(0);
    let json_pretty = serde_json::to_string_pretty(&run).expect("serialize RunResults");

    group.throughput(Throughput::Bytes(json_pretty.len() as u64));
    group.bench_function(
        BenchmarkId::new("deserialize_run_results", "20x10_15turns"),
        |b| {
            b.iter(|| serde_json::from_str::<RunResults>(black_box(&json_pretty)).unwrap());
        },
    );
    group.bench_function(
        BenchmarkId::new("serialize_run_results_pretty", "20x10_15turns"),
        |b| {
            b.iter(|| serde_json::to_string_pretty(black_box(&run)).unwrap());
        },
    );
    group.bench_function(
        BenchmarkId::new("serialize_run_results_compact", "20x10_15turns"),
        |b| {
            b.iter(|| serde_json::to_string(black_box(&run)).unwrap());
        },
    );
    group.finish();
}

fn bench_diff_runs(c: &mut Criterion) {
    let run_a = build_large_run(0);
    let run_b = build_large_run(1);

    c.bench_function("diff_runs_20x10", |b| {
        b.iter(|| diff_runs(black_box(&run_a), black_box(&run_b)).unwrap());
    });
}

fn bench_transcript_scanners(c: &mut Criterion) {
    let mut group = c.benchmark_group("transcript_scanners");
    let transcript = build_large_conversation_transcript(120);
    let detector = ActivationDetector::new(
        [
            "inbox-triage",
            "calendar-scheduler",
            "report-writer",
            "triage-helper",
        ],
        ["Skill", "skill_view", "skill"],
    );
    let extra_names = vec!["user-notes".to_string(), "code-review".to_string()];
    let mut extra_paths = IndexMap::new();
    extra_paths.insert(
        "acme:helper".to_string(),
        "plugins/cache/acme/helper/SKILL.md".to_string(),
    );

    let sandbox = SpecSandbox::new(
        [
            r".*\.secret$",
            r"credentials\.json",
            r"private/keys/.*",
            r"/etc/shadow",
        ],
        ["/workspace/evals/inbox-triage.eval.yaml"],
    );

    group.throughput(Throughput::Elements(transcript.len() as u64));
    group.bench_function("activation_detector_detect_120_turns", |b| {
        b.iter(|| {
            detector.detect(
                black_box(&transcript),
                black_box(Some(extra_names.as_slice())),
                black_box(Some(&extra_paths)),
            )
        });
    });
    group.bench_function("spec_sandbox_violations_120_turns", |b| {
        b.iter(|| sandbox.violations(black_box(&transcript)));
    });
    group.finish();
}

fn bench_merge_intervals(c: &mut Criterion) {
    let intervals = build_overlapping_intervals(100);
    c.bench_function("merge_intervals_100", |b| {
        b.iter(|| merge_intervals(black_box(intervals.iter().copied())));
    });
}

fn bench_reporter_rendering(c: &mut Criterion) {
    let mut group = c.benchmark_group("reporter_rendering");
    let run_a = build_large_run(0);
    let run_b = build_large_run(1);
    let comparison = diff_runs(&run_a, &run_b).expect("diff runs");

    group.bench_function("format_results_20x10_table", |b| {
        b.iter(|| format_results(black_box(&run_a), false, false));
    });
    group.bench_function("format_results_20x10_verbose", |b| {
        b.iter(|| format_results(black_box(&run_a), true, false));
    });
    group.bench_function("format_comparison_20x10_table", |b| {
        b.iter(|| format_comparison(black_box(&comparison), false, false));
    });
    group.finish();
}

criterion_group!(
    benches,
    bench_spec_parsing,
    bench_results_serde,
    bench_diff_runs,
    bench_transcript_scanners,
    bench_merge_intervals,
    bench_reporter_rendering
);
criterion_main!(benches);
