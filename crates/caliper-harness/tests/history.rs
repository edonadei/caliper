mod common;

use std::fs;
use std::path::Path;

use caliper_core::{PlantedShellCall, PlantedTurn, SkillRef};
use caliper_harness::history::{
    expand_slash_command, plant_session, ClaudeSessionFormat, CodexRolloutFormat,
    OpenCodeSessionFormat, PiSessionFormat, SessionFormat,
};
use serde_json::Value;
use tempfile::TempDir;

use common::run_context;

const REPRO_FIRST: &str =
    "---\nname: repro-first\ndescription: d\ndisable-model-invocation: true\n---\n\n\
     Write the failing test first.\n";

fn installed_md() -> String {
    REPRO_FIRST.replace("Write the failing test first.", "Installed copy.")
}

fn collect_strings(val: &Value, out: &mut Vec<String>) {
    match val {
        Value::String(s) => out.push(s.clone()),
        Value::Array(items) => {
            for item in items {
                collect_strings(item, out);
            }
        }
        Value::Object(map) => {
            for v in map.values() {
                collect_strings(v, out);
            }
        }
        _ => {}
    }
}

fn all_strings(lines: &[Value]) -> Vec<String> {
    let mut out = Vec::new();
    for v in lines {
        collect_strings(v, &mut out);
    }
    out
}

fn sample_history() -> Vec<PlantedTurn> {
    vec![
        PlantedTurn::user("Migrate billing to the ledger API. Start by finding the call sites."),
        PlantedTurn::assistant(
            "Searching for the old client.",
            vec![PlantedShellCall {
                run: r#"grep -rn "BillingClient(" src"#.to_string(),
                output: "src/invoice.py:12: client = BillingClient()\n".to_string(),
            }],
        ),
        PlantedTurn::assistant("One call site, in invoice.py.", Vec::new()),
    ]
}

fn install_skill_copy(tmp: &Path, skills_root: &Path, names: &[&str]) -> Vec<SkillRef> {
    let src = tmp.join("skill");
    fs::create_dir_all(&src).unwrap();
    let src_md = src.join("SKILL.md");
    fs::write(&src_md, REPRO_FIRST).unwrap();
    for name in names {
        let dir = skills_root.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SKILL.md"), installed_md()).unwrap();
    }
    vec![SkillRef::from_path("repro-first", src_md)]
}

fn plant_and_parse(
    tmp: &Path,
    config_rel: &str,
    fmt: &dyn SessionFormat,
    history: Vec<PlantedTurn>,
    skill_refs: Vec<SkillRef>,
) -> (caliper_harness::history::PlantedSession, Vec<Value>) {
    let home = tmp.join("home");
    let work = tmp.join("work");
    fs::create_dir_all(&work).unwrap();
    let config_home = home.join(config_rel);
    let skills_root = config_home.join("skills");

    let mut ctx = run_context(home.to_string_lossy(), work.to_string_lossy());
    ctx.history = Some(history);
    ctx.skill_refs = skill_refs;
    ctx.populate_spec_names();

    let planted = plant_session(fmt, &ctx, &config_home, &skills_root).unwrap();
    let raw = fs::read_to_string(&planted.path).unwrap();
    let lines: Vec<Value> = raw
        .lines()
        .map(|ln| serde_json::from_str(ln).unwrap())
        .collect();
    (planted, lines)
}

#[test]
fn all_four_formats_plant_under_home_and_expand_installed_skills_case_sensitively() {
    let opencode = OpenCodeSessionFormat::with_version_fn(|| Some("opencode 1.2.3".to_string()));
    let formats: Vec<(&str, &dyn SessionFormat, bool)> = vec![
        (".claude", &ClaudeSessionFormat, false),
        (".codex", &CodexRolloutFormat, false),
        (".pi/agent", &PiSessionFormat, false),
        (".config/opencode", &opencode, true),
    ];

    for (config_rel, fmt, is_opencode) in formats {
        // Basic planting + unique sessions
        let tmp = TempDir::new().unwrap();
        let two_turns = vec![
            PlantedTurn::user("hi"),
            PlantedTurn::assistant("hello", Vec::new()),
        ];
        let (first, lines) =
            plant_and_parse(tmp.path(), config_rel, fmt, two_turns.clone(), vec![]);
        assert!(first.path.starts_with(tmp.path().join("home")));
        assert!(first
            .path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .contains(&first.id));
        let strs = all_strings(&lines);
        assert!(strs.iter().any(|s| s == "hi"));
        assert!(strs.iter().any(|s| s == "hello"));

        let (second, _) = plant_and_parse(tmp.path(), config_rel, fmt, two_turns, vec![]);
        assert_ne!(first.id, second.id);
        assert_ne!(first.path, second.path);

        // Declared slash command reads installed copy, not source
        let tmp2 = TempDir::new().unwrap();
        let skills_root = tmp2.path().join("home").join(config_rel).join("skills");
        let refs = install_skill_copy(tmp2.path(), &skills_root, &["repro-first"]);
        let slash_hist = vec![
            PlantedTurn::user("/repro-first go"),
            PlantedTurn::assistant("On it.", Vec::new()),
        ];
        let (_, lines) = plant_and_parse(tmp2.path(), config_rel, fmt, slash_hist.clone(), refs);
        let joined = all_strings(&lines).join("\n");
        assert!(joined.contains("Installed copy."));
        assert!(!joined.contains("Write the failing test first."));
        assert!(!all_strings(&lines).iter().any(|s| s == "/repro-first go"));

        // Ablated (undeclared) slash command stays literal
        let (_, lines_ablated) =
            plant_and_parse(tmp2.path(), config_rel, fmt, slash_hist, Vec::new());
        assert!(all_strings(&lines_ablated)
            .iter()
            .any(|s| s == "/repro-first go"));

        // Case-sensitive slash command
        let tmp3 = TempDir::new().unwrap();
        let skills_root3 = tmp3.path().join("home").join(config_rel).join("skills");
        let refs3 = install_skill_copy(tmp3.path(), &skills_root3, &["repro-first", "REPRO-FIRST"]);
        let upper_hist = vec![
            PlantedTurn::user("/REPRO-FIRST go"),
            PlantedTurn::assistant("On it.", Vec::new()),
        ];
        let (_, lines_upper) = plant_and_parse(tmp3.path(), config_rel, fmt, upper_hist, refs3);
        assert!(all_strings(&lines_upper)
            .iter()
            .any(|s| s == "/REPRO-FIRST go"));
        assert!(!all_strings(&lines_upper)
            .join("\n")
            .contains("Installed copy."));

        // Multi-call shell pairing
        let multi_hist = vec![
            PlantedTurn::user("Look around."),
            PlantedTurn::assistant(
                "Two at once.",
                vec![
                    PlantedShellCall {
                        run: "ls".to_string(),
                        output: "a.py".to_string(),
                    },
                    PlantedShellCall {
                        run: "pwd".to_string(),
                        output: "/work".to_string(),
                    },
                ],
            ),
            PlantedTurn::assistant(
                "",
                vec![PlantedShellCall {
                    run: "cat a.py".to_string(),
                    output: "x = 1".to_string(),
                }],
            ),
        ];
        let (_, multi_lines) = plant_and_parse(tmp.path(), config_rel, fmt, multi_hist, vec![]);
        let ids: Vec<String> = all_strings(&multi_lines)
            .into_iter()
            .filter(|s| s.starts_with(fmt.call_prefix()))
            .collect();
        let unique: std::collections::HashSet<&String> = ids.iter().collect();
        assert_eq!(unique.len(), 3);
        let expected_mentions = if is_opencode { 1 } else { 2 };
        for id in &unique {
            assert_eq!(ids.iter().filter(|x| x == id).count(), expected_mentions);
        }
    }
}

fn canon(path: &Path) -> std::path::PathBuf {
    let p = fs::canonicalize(path).unwrap();
    #[cfg(windows)]
    if let Some(raw) = p.to_str() {
        if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
            return std::path::PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = raw.strip_prefix(r"\\?\") {
            return std::path::PathBuf::from(rest);
        }
    }
    p
}

#[test]
fn claude_code_session_format_details() {
    let tmp = TempDir::new().unwrap();
    let (planted, lines) = plant_and_parse(
        tmp.path(),
        ".claude",
        &ClaudeSessionFormat,
        sample_history(),
        vec![],
    );
    let real_work = canon(&tmp.path().join("work"));
    let slug: String = real_work
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    assert_eq!(
        planted.path,
        tmp.path()
            .join("home")
            .join(".claude")
            .join("projects")
            .join(&slug)
            .join(format!("{}.jsonl", planted.id))
    );
    assert_eq!(lines.len(), 4);
    assert!(lines[0]["parentUuid"].is_null());
    assert_eq!(lines[1]["parentUuid"], lines[0]["uuid"]);
    assert_eq!(lines[2]["parentUuid"], lines[1]["uuid"]);
    assert_eq!(lines[3]["parentUuid"], lines[2]["uuid"]);
    assert_eq!(lines[1]["message"]["content"][1]["name"], "Bash");
    assert_eq!(
        lines[2]["message"]["content"][0]["tool_use_id"],
        lines[1]["message"]["content"][1]["id"]
    );

    // Slash command expansion
    let skills_root = tmp.path().join("home").join(".claude").join("skills");
    let refs = install_skill_copy(tmp.path(), &skills_root, &["repro-first"]);
    let (_, slines) = plant_and_parse(
        tmp.path(),
        ".claude",
        &ClaudeSessionFormat,
        vec![
            PlantedTurn::user("/repro-first the double dash"),
            PlantedTurn::assistant("On it.", Vec::new()),
        ],
        refs,
    );
    let installed_dir = skills_root.join("repro-first");
    assert_eq!(
        slines[0]["message"]["content"],
        format!(
            "<command-name>/repro-first</command-name>\n\
             <command-args>the double dash</command-args>\n\n\
             Base directory for this skill: {}\n\n\
             Installed copy.\n\n\
             ARGUMENTS: the double dash",
            installed_dir.display()
        )
    );
}

#[test]
fn codex_rollout_and_pi_and_opencode_format_details() {
    let tmp = TempDir::new().unwrap();
    let (codex_planted, codex_lines) = plant_and_parse(
        tmp.path(),
        ".codex",
        &CodexRolloutFormat,
        sample_history(),
        vec![],
    );
    assert_eq!(codex_lines[0]["type"], "session_meta");
    assert_eq!(codex_lines[0]["payload"]["id"], codex_planted.id);
    assert_eq!(codex_lines[0]["payload"]["source"], "exec");
    assert_eq!(codex_lines[3]["payload"]["type"], "function_call");
    assert_eq!(codex_lines[3]["payload"]["name"], "exec_command");
    assert_eq!(
        codex_lines[4]["payload"]["call_id"],
        codex_lines[3]["payload"]["call_id"]
    );

    // Codex slash command includes full SKILL.md with frontmatter
    let codex_skills = tmp.path().join("home").join(".codex").join("skills");
    let crefs = install_skill_copy(tmp.path(), &codex_skills, &["repro-first"]);
    let (_, clines) = plant_and_parse(
        tmp.path(),
        ".codex",
        &CodexRolloutFormat,
        vec![PlantedTurn::user("/repro-first the double dash")],
        crefs,
    );
    assert_eq!(
        clines[1]["payload"]["content"][0]["text"],
        "$repro-first the double dash"
    );
    let expected_skill = format!(
        "<skill>\n<name>repro-first</name>\n<path>{}</path>\n{}\n</skill>",
        codex_skills.join("repro-first").join("SKILL.md").display(),
        installed_md()
    );
    assert_eq!(clines[2]["payload"]["content"][0]["text"], expected_skill);

    // Pi session format
    let (pi_planted, pi_lines) = plant_and_parse(
        tmp.path(),
        ".pi/agent",
        &PiSessionFormat,
        sample_history(),
        vec![],
    );
    assert_eq!(pi_lines[0]["type"], "session");
    assert_eq!(pi_lines[0]["version"], 3);
    assert_eq!(pi_lines[0]["id"], pi_planted.id);
    assert!(pi_lines[1]["parentId"].is_null());
    assert_eq!(pi_lines[2]["parentId"], pi_lines[1]["id"]);
    assert_eq!(pi_lines[2]["message"]["stopReason"], "toolUse");
    assert_eq!(pi_lines[4]["message"]["stopReason"], "stop");

    // OpenCode single JSON document format
    let oc = OpenCodeSessionFormat::with_version_fn(|| Some("opencode 2.4.1".to_string()));
    let (oc_planted, oc_lines) = plant_and_parse(
        tmp.path(),
        ".config/opencode",
        &oc,
        sample_history(),
        vec![],
    );
    assert_eq!(oc_lines.len(), 1);
    let doc = &oc_lines[0];
    assert_eq!(doc["info"]["id"], oc_planted.id);
    assert_eq!(doc["info"]["version"], "2.4.1");
    assert!(oc_planted.id.starts_with("ses_"));
    let msgs = doc["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 3);
    assert_eq!(msgs[0]["info"]["role"], "user");
    assert_eq!(msgs[1]["info"]["role"], "assistant");
    assert_eq!(msgs[1]["info"]["parentID"], msgs[0]["info"]["id"]);

    // Direct expand_slash_command test
    let refs = install_skill_copy(tmp.path(), &tmp.path().join("sr"), &["repro-first"]);
    let expanded = expand_slash_command(
        &PlantedTurn::user("/repro-first arg1 arg2"),
        &refs,
        &tmp.path().join("sr"),
    )
    .unwrap();
    assert_eq!(expanded.name, "repro-first");
    assert_eq!(expanded.args, "arg1 arg2");
    assert_eq!(expanded.body().unwrap(), "Installed copy.");
}
