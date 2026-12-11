use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use caliper_core::{McpServer, PlantedTurn, SkillEntry, SkillRef, SkillSnapshot, TaskSpec};
use caliper_runtime::skills::{
    apply_ablation, declared_slash_command, frontmatter, frontmatter_name, install_skills,
    resolve_skills, resolve_skills_with_max_bytes, skill_body, undeclared_slash_commands,
    validate_activates, AblationError,
};
use caliper_runtime::skillsnapshot::snapshot_skill;
use indexmap::IndexMap;
use tempfile::TempDir;
#[cfg(unix)]
use walkdir::WalkDir;

fn write_skill(dir: &Path, name: &str, body: Option<&str>) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let path = dir.join("SKILL.md");
    let content = match body {
        Some(text) => text.to_string(),
        None => format!("---\nname: {name}\ndescription: Test skill.\n---\n\nDo the thing.\n"),
    };
    fs::write(&path, content).unwrap();
    path
}

fn path_entries(paths: &[&str]) -> Vec<SkillEntry> {
    paths
        .iter()
        .map(|s| SkillEntry::Path((*s).to_string()))
        .collect()
}

fn make_task(name: &str, activates: Option<Vec<&str>>) -> TaskSpec {
    TaskSpec {
        id: "task-001".to_string(),
        name: name.to_string(),
        history: None,
        prompt: "p".to_string(),
        expect: Some("e".to_string()),
        assert_script: None,
        activates: activates.map(|v| v.into_iter().map(str::to_string).collect()),
        setup: None,
        cleanup: None,
    }
}

fn git(args: &[&str], cwd: &Path) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("run git");
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[cfg(unix)]
fn symlink(link: &Path, target: &Path) {
    std::os::unix::fs::symlink(target, link).unwrap();
}

// ---------------------------------------------------------------------------
// frontmatter, frontmatter_name, skill_body (from tests/test_skills.py)
// ---------------------------------------------------------------------------

#[test]
fn frontmatter_and_name_and_body_parsing() {
    assert_eq!(
        frontmatter_name("---\nname: grill-skill\ndesc: x\n---\n\nbody"),
        Some("grill-skill".to_string())
    );
    assert_eq!(
        skill_body("---\nname: grill-skill\n---\n\n  hello world  \n"),
        "hello world"
    );
    assert_eq!(skill_body("plain body\n"), "plain body");
    assert!(!frontmatter("---\nname: x\n---\n").is_empty());
    assert!(frontmatter("# no frontmatter").is_empty());

    assert_eq!(frontmatter_name("# Just a heading\n"), None);
    assert_eq!(
        frontmatter_name("---\ndescription: no name here\n---\n"),
        None
    );
    assert_eq!(
        frontmatter_name("---\nname: \"quoted-skill\"\n---\n"),
        Some("quoted-skill".to_string())
    );

    let valid_cases = [
        ("name: my-skill # the skill\n", "my-skill"),
        ("\"name\": my-skill\n", "my-skill"),
        ("name: >-\n  my-skill\n", "my-skill"),
        ("name: 'it''s'\n", "it's"),
        ("name: my-skill\ndescription: Use when: x\n", "my-skill"),
    ];
    for (fm, expected) in valid_cases {
        assert_eq!(
            frontmatter_name(&format!("---\n{fm}---\n")),
            Some(expected.to_string()),
            "failed on frontmatter:\n{fm}"
        );
    }

    let invalid_cases = [
        "name:\ndescription: d\n",
        "name:\ndescription: Use when: x\n",
        "meta:\n  name: nested\n",
        "name: [a, b]\n",
    ];
    for fm in invalid_cases {
        assert_eq!(
            frontmatter_name(&format!("---\n{fm}---\n")),
            None,
            "expected None for frontmatter:\n{fm}"
        );
    }
}

// ---------------------------------------------------------------------------
// resolve_skills (from tests/test_skills.py)
// ---------------------------------------------------------------------------

fn canon(path: &Path) -> PathBuf {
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
fn resolve_skills_handles_valid_order_empty_and_all_rejection_cases() {
    let tmp = TempDir::new().unwrap();
    write_skill(&tmp.path().join("mine"), "mine", None);
    let refs = resolve_skills(&path_entries(&["./mine/SKILL.md"]), tmp.path(), None, &[]).unwrap();
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].name, "mine");
    assert_eq!(
        refs[0].path,
        canon(&tmp.path().join("mine").join("SKILL.md"))
    );
    assert_eq!(refs[0].directory(), canon(&tmp.path().join("mine")));

    // Peers in order.
    write_skill(&tmp.path().join("a"), "alpha", None);
    write_skill(&tmp.path().join("b"), "beta", None);
    let peers = resolve_skills(
        &path_entries(&["./a/SKILL.md", "./b/SKILL.md"]),
        tmp.path(),
        None,
        &[],
    )
    .unwrap();
    let names: Vec<&str> = peers.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(names, vec!["alpha", "beta"]);

    // Empty list.
    assert!(resolve_skills(&[], tmp.path(), None, &[])
        .unwrap()
        .is_empty());

    // Missing file.
    let err =
        resolve_skills(&path_entries(&["./nope/SKILL.md"]), tmp.path(), None, &[]).unwrap_err();
    assert!(err.to_string().contains("does not exist"));

    // Lone non-SKILL.md file.
    fs::write(tmp.path().join("review.md"), "Review the code.\n").unwrap();
    let err = resolve_skills(&path_entries(&["./review.md"]), tmp.path(), None, &[]).unwrap_err();
    assert!(err.to_string().contains("SKILL.md"));
    assert!(err.to_string().to_lowercase().contains("install"));

    // Directory named SKILL.md.
    fs::create_dir_all(tmp.path().join("dirskill").join("SKILL.md")).unwrap();
    let err = resolve_skills(
        &path_entries(&["./dirskill/SKILL.md"]),
        tmp.path(),
        None,
        &[],
    )
    .unwrap_err();
    assert!(err.to_string().contains("is not a file"));

    // Non-UTF-8 SKILL.md.
    fs::create_dir_all(tmp.path().join("badutf8")).unwrap();
    fs::write(
        tmp.path().join("badutf8").join("SKILL.md"),
        b"---\nname: a\n---\n\xff\xfe\n",
    )
    .unwrap();
    let err = resolve_skills(
        &path_entries(&["./badutf8/SKILL.md"]),
        tmp.path(),
        None,
        &[],
    )
    .unwrap_err();
    assert!(err.to_string().contains("UTF-8"));

    // Missing frontmatter name.
    write_skill(
        &tmp.path().join("nameless"),
        "unused",
        Some("---\ndescription: x\n---\nbody"),
    );
    let err = resolve_skills(
        &path_entries(&["./nameless/SKILL.md"]),
        tmp.path(),
        None,
        &[],
    )
    .unwrap_err();
    assert!(err.to_string().contains("frontmatter"));

    // Duplicate and case-insensitive collision.
    write_skill(&tmp.path().join("one"), "same-name", None);
    write_skill(&tmp.path().join("two"), "same-name", None);
    let err = resolve_skills(
        &path_entries(&["./one/SKILL.md", "./two/SKILL.md"]),
        tmp.path(),
        None,
        &[],
    )
    .unwrap_err();
    assert!(err.to_string().contains("same-name"));

    write_skill(&tmp.path().join("low"), "foo", None);
    write_skill(&tmp.path().join("up"), "FOO", None);
    let err = resolve_skills(
        &path_entries(&["./low/SKILL.md", "./up/SKILL.md"]),
        tmp.path(),
        None,
        &[],
    )
    .unwrap_err();
    assert!(err.to_string().contains("'foo'") && err.to_string().contains("'FOO'"));

    // Unsafe directory component names.
    for (idx, bad) in ["../escape", "with/slash", ".", "..", ""]
        .iter()
        .enumerate()
    {
        let dir = tmp.path().join(format!("unsafe-{idx}"));
        write_skill(
            &dir,
            "unused",
            Some(&format!("---\nname: '{bad}'\n---\nbody")),
        );
        assert!(resolve_skills(
            &path_entries(&[&format!("./unsafe-{idx}/SKILL.md")]),
            tmp.path(),
            None,
            &[],
        )
        .is_err());
    }

    // Forbidden SKILL.md vs forbidden companion file vs oversized SKILL.md.
    let err = resolve_skills(
        &path_entries(&["./a/SKILL.md"]),
        tmp.path(),
        None,
        &[r"SKILL\.md$".to_string()],
    )
    .unwrap_err();
    assert!(err.to_string().contains("SKILL.md would not be installed"));

    let err =
        resolve_skills_with_max_bytes(&path_entries(&["./a/SKILL.md"]), tmp.path(), None, &[], 10)
            .unwrap_err();
    assert!(err.to_string().contains("SKILL.md would not be installed"));

    fs::write(tmp.path().join("a").join("answers.md"), "key").unwrap();
    let ok = resolve_skills(
        &path_entries(&["./a/SKILL.md"]),
        tmp.path(),
        None,
        &["answers".to_string()],
    )
    .unwrap();
    assert_eq!(ok[0].name, "alpha");
}

// ---------------------------------------------------------------------------
// install_skills (from tests/test_skills.py)
// ---------------------------------------------------------------------------

#[test]
fn install_skills_copies_tree_excludes_cheat_surfaces_and_honours_limits() {
    let tmp = TempDir::new().unwrap();

    // Empty install creates no root.
    let empty_root = tmp.path().join("no-root");
    install_skills(&[], &empty_root, &[]).unwrap();
    assert!(!empty_root.exists());

    // Full directory tree + progressive disclosure + excluded dirs + oversized + forbidden.
    let src = tmp.path().join("src");
    write_skill(&src, "unit-normalizer", None);
    fs::write(src.join("REFERENCE.md"), "the details").unwrap();
    fs::create_dir_all(src.join("references")).unwrap();
    fs::write(src.join("references").join("extra.md"), "more details").unwrap();
    fs::write(src.join("unit.eval.yaml"), "tasks: []").unwrap();
    fs::create_dir_all(src.join(".caliper")).unwrap();
    fs::write(src.join(".caliper").join("run.json"), "{}").unwrap();
    fs::create_dir_all(src.join(".git")).unwrap();
    fs::write(src.join(".git").join("HEAD"), "ref: refs/heads/main").unwrap();
    fs::create_dir_all(src.join("__pycache__")).unwrap();
    fs::write(src.join("__pycache__").join("x.pyc"), "bin").unwrap();
    fs::create_dir_all(src.join("node_modules")).unwrap();
    fs::write(src.join("node_modules").join("a.js"), "js").unwrap();
    fs::create_dir_all(src.join(".venv")).unwrap();
    fs::write(src.join(".venv").join("py"), "py").unwrap();
    fs::write(src.join("answers.txt"), "42").unwrap();
    fs::write(src.join("blob.bin"), vec![b'x'; 6 * 1024 * 1024]).unwrap();

    let forbidden = vec![r".*answers\.txt$".to_string()];
    let refs = resolve_skills(
        &path_entries(&["./src/SKILL.md"]),
        tmp.path(),
        None,
        &forbidden,
    )
    .unwrap();
    let root = tmp.path().join("root");
    install_skills(&refs, &root, &forbidden).unwrap();

    let installed = root.join("unit-normalizer");
    assert!(installed.join("SKILL.md").exists());
    assert_eq!(
        fs::read_to_string(installed.join("REFERENCE.md")).unwrap(),
        "the details"
    );
    assert_eq!(
        fs::read_to_string(installed.join("references").join("extra.md")).unwrap(),
        "more details"
    );
    assert!(!installed.join("unit.eval.yaml").exists());
    assert!(!installed.join(".caliper").exists());
    assert!(!installed.join(".git").exists());
    assert!(!installed.join("__pycache__").exists());
    assert!(!installed.join("node_modules").exists());
    assert!(!installed.join(".venv").exists());
    assert!(!installed.join("answers.txt").exists());
    assert!(!installed.join("blob.bin").exists());
}

#[cfg(unix)]
#[test]
fn install_skills_symlink_following_and_forbidden_or_excluded_targets() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("src");
    write_skill(&src, "linked", None);

    // Allowed shared file symlink.
    fs::create_dir_all(tmp.path().join("shared")).unwrap();
    fs::write(tmp.path().join("shared").join("guide.md"), "shared guide").unwrap();
    symlink(&src.join("guide.md"), Path::new("../shared/guide.md"));

    // Symlink to forbidden inside dir.
    fs::create_dir_all(src.join("answers")).unwrap();
    fs::write(src.join("answers").join("key.md"), "42").unwrap();
    symlink(&src.join("hint_in.md"), Path::new("answers/key.md"));

    // Symlink to forbidden outside dir.
    fs::create_dir_all(tmp.path().join("answers")).unwrap();
    fs::write(tmp.path().join("answers").join("key.md"), "42").unwrap();
    symlink(
        &src.join("hint_out.md"),
        &tmp.path().join("answers").join("key.md"),
    );

    // Symlinks to excluded targets (.git/config, old.eval.yaml).
    fs::create_dir_all(src.join(".git")).unwrap();
    fs::write(src.join(".git").join("config"), "excluded").unwrap();
    fs::write(src.join("old.eval.yaml"), "excluded").unwrap();
    symlink(&src.join("alias_git.md"), Path::new(".git/config"));
    symlink(&src.join("alias_eval.md"), Path::new("old.eval.yaml"));

    let forbidden = vec!["answers/".to_string()];
    let refs = resolve_skills(
        &path_entries(&["./src/SKILL.md"]),
        tmp.path(),
        None,
        &forbidden,
    )
    .unwrap();
    let root = tmp.path().join("root");
    install_skills(&refs, &root, &forbidden).unwrap();

    let guide = root.join("linked").join("guide.md");
    assert!(!fs::symlink_metadata(&guide)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(fs::read_to_string(&guide).unwrap(), "shared guide");
    assert!(!root.join("linked").join("hint_in.md").exists());
    assert!(!root.join("linked").join("hint_out.md").exists());
    assert!(!root.join("linked").join("alias_git.md").exists());
    assert!(!root.join("linked").join("alias_eval.md").exists());
}

// ---------------------------------------------------------------------------
// validate_activates, slash commands, apply_ablation (tests/test_ablation.py)
// ---------------------------------------------------------------------------

#[test]
fn validate_activates_and_slash_command_helpers() {
    let tmp = TempDir::new().unwrap();
    write_skill(&tmp.path().join("a"), "alpha", None);
    write_skill(&tmp.path().join("b"), "beta", None);
    let refs = resolve_skills(
        &path_entries(&["./a/SKILL.md", "./b/SKILL.md"]),
        tmp.path(),
        None,
        &[],
    )
    .unwrap();

    validate_activates(&[make_task("t", Some(vec!["alpha", "beta"]))], &refs, true).unwrap();
    validate_activates(&[make_task("t", Some(vec![]))], &[], true).unwrap();
    validate_activates(&[make_task("t", None)], &[], true).unwrap();
    // Unclosed skips check.
    validate_activates(&[make_task("t", Some(vec!["ghost"]))], &refs, false).unwrap();

    let err = validate_activates(&[make_task("t", Some(vec!["ghost"]))], &refs, true).unwrap_err();
    assert!(err.to_string().contains("ghost"));
    assert!(err.to_string().contains("alpha"));

    // Slash commands.
    let declared_turn = PlantedTurn::user("/alpha run fast");
    assert_eq!(
        declared_slash_command(&declared_turn, &refs),
        Some(("alpha".to_string(), "run fast".to_string()))
    );
    let undeclared_turn = PlantedTurn::user("/ghost arg");
    assert_eq!(declared_slash_command(&undeclared_turn, &refs), None);

    let mut histories = IndexMap::new();
    histories.insert("My Task".to_string(), vec![declared_turn, undeclared_turn]);
    assert_eq!(
        undeclared_slash_commands(&histories, &refs),
        vec!["Task 'My Task' plants /ghost, undeclared in skills:."]
    );
}

#[test]
fn apply_ablation_covers_skills_mcp_qualifiers_dedup_unknown_and_ambiguity() {
    let subject = SkillRef::from_path("subject", "/x/subject/SKILL.md");
    let keeper = SkillRef::from_path("keeper", "/x/keeper/SKILL.md");
    let weather_skill = SkillRef::from_path("weather", "/x/weather/SKILL.md");
    let mut mcp = IndexMap::new();
    mcp.insert("weather".to_string(), McpServer::stdio("python3"));

    // Remove one skill.
    let (kept_s, kept_m, markers, ablated_skill) = apply_ablation(
        &[subject.clone(), keeper.clone()],
        &["subject".into()],
        &IndexMap::new(),
    )
    .unwrap();
    assert_eq!(kept_s.len(), 1);
    assert_eq!(kept_s[0].name, "keeper");
    assert!(kept_m.is_empty());
    assert_eq!(markers, vec!["subject"]);
    assert!(ablated_skill);

    // Repeat skill -> deduplicated marker.
    let (_, _, markers, _) = apply_ablation(
        &[subject.clone(), keeper.clone()],
        &["subject".into(), "subject".into()],
        &IndexMap::new(),
    )
    .unwrap();
    assert_eq!(markers, vec!["subject"]);

    // Ablate all skills.
    let (kept_s, _, markers, ablated_skill) = apply_ablation(
        &[subject.clone(), keeper.clone()],
        &["subject".into(), "keeper".into()],
        &IndexMap::new(),
    )
    .unwrap();
    assert!(kept_s.is_empty());
    assert_eq!(markers, vec!["keeper", "subject"]);
    assert!(ablated_skill);

    // Ablate MCP server without collision.
    let (kept_s, kept_m, markers, ablated_skill) =
        apply_ablation(std::slice::from_ref(&subject), &["weather".into()], &mcp).unwrap();
    assert_eq!(kept_s.len(), 1);
    assert!(kept_m.is_empty());
    assert_eq!(markers, vec!["mcp:weather"]);
    assert!(!ablated_skill);

    // Repeat server bare + qualified -> deduplicated.
    let (_, _, markers, _) = apply_ablation(
        std::slice::from_ref(&subject),
        &["weather".into(), "mcp:weather".into()],
        &mcp,
    )
    .unwrap();
    assert_eq!(markers, vec!["mcp:weather"]);

    // Collision on bare name -> AblationError with title "Invalid ablation".
    let err = apply_ablation(
        &[subject.clone(), weather_skill.clone()],
        &["weather".into()],
        &mcp,
    )
    .unwrap_err();
    assert_eq!(err.title(), AblationError::TITLE);
    assert_eq!(err.title(), "Invalid ablation");
    assert!(err.to_string().contains("skill:weather"));
    assert!(err.to_string().contains("mcp:weather"));

    // Qualified mcp:weather removes server only.
    let (kept_s, kept_m, markers, ablated_skill) = apply_ablation(
        &[subject.clone(), weather_skill.clone()],
        &["mcp:weather".into()],
        &mcp,
    )
    .unwrap();
    assert_eq!(kept_s.len(), 2);
    assert!(kept_m.is_empty());
    assert_eq!(markers, vec!["mcp:weather"]);
    assert!(!ablated_skill);

    // Qualified skill:weather removes skill only.
    let (kept_s, kept_m, markers, ablated_skill) = apply_ablation(
        &[subject.clone(), weather_skill.clone()],
        &["skill:weather".into()],
        &mcp,
    )
    .unwrap();
    assert_eq!(kept_s.len(), 1);
    assert_eq!(kept_s[0].name, "subject");
    assert_eq!(kept_m.len(), 1);
    assert_eq!(markers, vec!["weather"]);
    assert!(ablated_skill);

    // Unknown skill or server.
    let err =
        apply_ablation(std::slice::from_ref(&subject), &["subjekt".into()], &mcp).unwrap_err();
    assert!(err.to_string().contains("subjekt"));
    let err = apply_ablation(&[subject], &["mcp:snow".into()], &mcp).unwrap_err();
    assert!(err.to_string().contains("mcp:snow"));
}

// ---------------------------------------------------------------------------
// snapshot_skill (from tests/test_skillsnapshot.py)
// ---------------------------------------------------------------------------

#[test]
fn snapshot_git_and_path_provenance_and_missing_skill() {
    // 1. Git provenance comes from ref, not checkout.
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("checkout");
    fs::create_dir(&repo).unwrap();
    git(&["init", "-b", "main"], &repo);
    git(&["config", "user.email", "t@example.com"], &repo);
    git(&["config", "user.name", "Test"], &repo);
    write_skill(&repo, "mine", None);
    git(&["add", "-A"], &repo);
    git(&["commit", "-m", "first"], &repo);

    let fake_sha = "b".repeat(40);
    let snap = snapshot_skill(
        &SkillRef::from_git("mine", repo.join("SKILL.md"), "owner/name", &fake_sha),
        &[],
    );
    assert_eq!(snap.git_repo.as_deref(), Some("owner/name"));
    assert_eq!(snap.git_sha.as_deref(), Some(fake_sha.as_str()));

    // 2. Path source interrogated for repo & commit.
    let tmp2 = TempDir::new().unwrap();
    let work = tmp2.path().join("work");
    fs::create_dir(&work).unwrap();
    git(&["init", "-b", "main"], &work);
    git(&["config", "user.email", "t@example.com"], &work);
    git(&["config", "user.name", "Test"], &work);
    let local = write_skill(&work.join("skills").join("mine"), "mine", None);
    git(&["add", "-A"], &work);
    git(&["commit", "-m", "first"], &work);

    let snap2 = snapshot_skill(&SkillRef::from_path("mine", &local), &[]);
    assert_eq!(snap2.source_kind, "path");
    assert_eq!(
        fs::canonicalize(snap2.git_repo.as_deref().unwrap()).unwrap(),
        fs::canonicalize(&work).unwrap()
    );
    assert_eq!(
        snap2.git_sha.as_deref(),
        Some(git(&["rev-parse", "HEAD"], &work).as_str())
    );
    assert_eq!(
        snap2.files.keys().cloned().collect::<Vec<_>>(),
        vec!["SKILL.md"]
    );

    // 3. Missing skill file snapshots as empty.
    let gone = snapshot_skill(
        &SkillRef::from_path("gone", tmp.path().join("gone").join("SKILL.md")),
        &[],
    );
    assert!(gone.files.is_empty());
    assert_eq!(gone.name, "gone");
}

#[test]
fn snapshot_captures_companions_line_endings_binary_and_matches_install_exactly() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("mine");
    write_skill(&dir, "mine", None);
    fs::write(dir.join("REFERENCE.md"), "Run `scripts/run.sh`.\n").unwrap();
    fs::create_dir_all(dir.join("scripts")).unwrap();
    fs::write(dir.join("scripts").join("run.sh"), "echo hi\n").unwrap();
    fs::create_dir_all(dir.join("fixtures")).unwrap();
    fs::write(dir.join("fixtures").join("data.json"), "{\"a\": 1}\n").unwrap();
    fs::create_dir_all(dir.join("references")).unwrap();
    fs::write(dir.join("references").join("x.txt"), "notes\n").unwrap();

    let ref_ = SkillRef::from_path("mine", dir.join("SKILL.md"));
    let snap = snapshot_skill(&ref_, &[]);
    let keys: BTreeSet<&str> = snap.files.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        BTreeSet::from([
            "SKILL.md",
            "REFERENCE.md",
            "scripts/run.sh",
            "fixtures/data.json",
            "references/x.txt",
        ])
    );
    assert_eq!(
        snap.files["scripts/run.sh"].content.as_deref(),
        Some("echo hi\n")
    );

    // Editing unreferenced file changes digest.
    let before_digest = snap.content_digest();
    fs::write(dir.join("fixtures").join("data.json"), "{\"a\": 2}\n").unwrap();
    let after_digest = snapshot_skill(&ref_, &[]).content_digest();
    assert_ne!(before_digest, after_digest);

    // Line ending CRLF vs LF is drift.
    fs::write(dir.join("REFERENCE.md"), b"one\r\ntwo\r\n").unwrap();
    let crlf = snapshot_skill(&ref_, &[]).content_digest();
    fs::write(dir.join("REFERENCE.md"), b"one\ntwo\n").unwrap();
    let lf = snapshot_skill(&ref_, &[]).content_digest();
    assert_ne!(crlf, lf);

    // Binary file captured with content=None and exact SHA-256 hex digest + JSON roundtrip.
    fs::write(dir.join("logo.png"), b"\x89PNG\r\n\x1a\n\xff\xfe").unwrap();
    let bin_snap = snapshot_skill(&ref_, &[]);
    assert_eq!(bin_snap.files["logo.png"].content, None);
    assert_eq!(
        bin_snap.files["logo.png"].hash,
        "sha256:608b46bb11fb3fd7be889e6e75fb4deee0ea15be13ad778fef9d04007828b877"
    );
    let roundtrip: SkillSnapshot =
        serde_json::from_str(&serde_json::to_string(&bin_snap).unwrap()).unwrap();
    assert_eq!(roundtrip, bin_snap);
}

#[cfg(unix)]
#[test]
fn snapshot_symlinks_cheat_surfaces_and_exact_parity_with_install() {
    let tmp = TempDir::new().unwrap();
    let shared = tmp.path().join("shared");
    fs::create_dir(&shared).unwrap();
    fs::write(shared.join("guide.md"), "# Shared guide\n").unwrap();

    let dir = tmp.path().join("mine");
    write_skill(&dir, "mine", None);
    fs::write(dir.join("REFERENCE.md"), "# Reference\n").unwrap();
    fs::create_dir_all(dir.join("scripts")).unwrap();
    fs::write(dir.join("scripts").join("run.sh"), "echo hi\n").unwrap();
    fs::create_dir_all(dir.join("fixtures")).unwrap();
    fs::write(dir.join("fixtures").join("data.json"), "{\"a\": 1}\n").unwrap();
    fs::write(dir.join("logo.png"), b"\x89PNG\r\n\x1a\n\xff\xfe").unwrap();
    fs::write(dir.join("blob.bin"), vec![b'x'; 6 * 1024 * 1024]).unwrap();
    fs::create_dir_all(dir.join(".git")).unwrap();
    fs::write(dir.join(".git").join("HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(dir.join("mine.eval.yaml"), "tasks: []\n").unwrap();
    fs::create_dir_all(dir.join(".caliper")).unwrap();
    fs::write(dir.join(".caliper").join("run.json"), "{}\n").unwrap();
    fs::create_dir_all(dir.join("answers")).unwrap();
    fs::write(dir.join("answers").join("key.md"), "42\n").unwrap();
    symlink(&dir.join("hint.md"), Path::new("answers/key.md"));
    symlink(&dir.join("guide.md"), Path::new("../shared/guide.md"));
    symlink(&dir.join("references"), Path::new("../shared"));

    let ref_ = SkillRef::from_path("mine", dir.join("SKILL.md"));
    let forbidden = vec!["answers/".to_string()];
    let root = tmp.path().join("root");

    let snap = snapshot_skill(&ref_, &forbidden);
    install_skills(std::slice::from_ref(&ref_), &root, &forbidden).unwrap();

    let installed: BTreeSet<String> = WalkDir::new(root.join("mine"))
        .into_iter()
        .flatten()
        .filter(|e| e.path().is_file())
        .map(|e| {
            e.path()
                .strip_prefix(root.join("mine"))
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect();
    let expected: BTreeSet<String> = [
        "SKILL.md",
        "REFERENCE.md",
        "scripts/run.sh",
        "fixtures/data.json",
        "logo.png",
        "guide.md",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    assert_eq!(installed, expected);
    assert_eq!(
        snap.files.keys().cloned().collect::<BTreeSet<_>>(),
        installed
    );

    // Editing file symlink target changes digest.
    let before = snap.content_digest();
    fs::write(shared.join("guide.md"), "# Shared guide v2\n").unwrap();
    assert_ne!(snapshot_skill(&ref_, &forbidden).content_digest(), before);

    // Editing file under directory symlink does NOT change digest.
    fs::write(shared.join("style.md"), "v1\n").unwrap();
    let d1 = snapshot_skill(&ref_, &forbidden).content_digest();
    fs::write(shared.join("style.md"), "v2\n").unwrap();
    let d2 = snapshot_skill(&ref_, &forbidden).content_digest();
    assert_eq!(d1, d2);

    // Skill reached through linked directory captures identical files.
    let real = tmp.path().join("real").join("mine2");
    write_skill(&real, "mine2", None);
    fs::create_dir_all(real.join("references")).unwrap();
    fs::write(real.join("references").join("guide.md"), "# Guide\n").unwrap();
    let linked = tmp.path().join("linked");
    symlink(&linked, &tmp.path().join("real"));

    let through_link = snapshot_skill(
        &SkillRef::from_path("mine2", linked.join("mine2").join("SKILL.md")),
        &[],
    );
    let direct = snapshot_skill(&SkillRef::from_path("mine2", real.join("SKILL.md")), &[]);
    assert_eq!(through_link.files, direct.files);
    assert_eq!(
        through_link.files.keys().cloned().collect::<BTreeSet<_>>(),
        BTreeSet::from(["SKILL.md".to_string(), "references/guide.md".to_string()])
    );
}
