mod common;

use std::collections::BTreeSet;
use std::fs;
#[cfg(unix)]
use std::path::Path;

use caliper_core::{ProcessResult, RunContext};
use caliper_harness::base::{AgentReport, CliHarnessHooks, CommandSpec};
#[cfg(unix)]
use caliper_harness::user_layer::copy_user_tree;
use caliper_harness::user_layer::{discover_user_skills, stage, StagedUserLayer, UNLISTED_MCP};
use caliper_harness::HarnessError;
use indexmap::IndexMap;
use tempfile::TempDir;

use common::{global_lock, run_context, skill_ref, write_skill, EnvGuard};

struct FakeCliHooks {
    name: &'static str,
    config_home: &'static str,
    supports_mcp: bool,
    recursive: bool,
    from_dir: bool,
    manifest: Option<&'static str>,
    rules: &'static [&'static str],
    settings: &'static [&'static str],
    synced_prefix: Option<&'static str>,
    config_home_env: Option<&'static str>,
}

impl CliHarnessHooks for FakeCliHooks {
    fn name(&self) -> &str {
        self.name
    }
    fn config_home(&self) -> &str {
        self.config_home
    }
    fn supports_mcp(&self) -> bool {
        self.supports_mcp
    }
    fn recursive_user_skills(&self) -> bool {
        self.recursive
    }
    fn skill_name_from_dir(&self) -> bool {
        self.from_dir
    }
    fn bundled_manifest(&self) -> Option<&str> {
        self.manifest
    }
    fn user_rules(&self) -> &[&str] {
        self.rules
    }
    fn user_settings_files(&self) -> &[&str] {
        self.settings
    }
    fn synced_skill_prefix(&self) -> Option<&str> {
        self.synced_prefix
    }
    fn config_home_env(&self) -> Option<&str> {
        self.config_home_env
    }
    fn command(
        &self,
        _ctx: &RunContext,
        _planted: Option<&caliper_harness::history::PlantedSession>,
    ) -> Result<CommandSpec, HarnessError> {
        Ok(CommandSpec::new(vec!["true".to_string()]))
    }
    fn read(&self, _proc: &ProcessResult, _ctx: &RunContext) -> AgentReport {
        AgentReport::new()
    }
}

#[test]
fn user_skills_skip_hidden_and_bundled_and_declared_names_win() {
    let _lock = global_lock();
    let mut env = EnvGuard::new();
    let tmp = TempDir::new().unwrap();
    let real = tmp.path().join("real");
    let skills = real.join(".hermes/skills");

    write_skill(&skills.join(".system"), "imagegen", "sys");
    write_skill(&skills.join("apple"), "apple-notes", "bundled");
    write_skill(&skills.join("notes"), "personal", "first");
    write_skill(&skills.join("other"), "personal", "second");
    write_skill(&skills, "subject", "user-subject");
    write_skill(&skills, "ablated", "user-ablated");
    fs::write(skills.join(".bundled_manifest"), "apple-notes:abc123\n").unwrap();

    env.set("HOME", &real.to_string_lossy());
    env.remove("HERMES_HOME");

    let spec_src = tmp.path().join("spec-skills");
    let subj_md = write_skill(&spec_src, "subject", "spec-subject");

    let iso = tmp.path().join("iso");
    let mut ctx = run_context(
        iso.to_string_lossy(),
        tmp.path().join("w").to_string_lossy(),
    );
    ctx.user_customizations = true;
    ctx.skill_refs = vec![skill_ref("subject", subj_md)];
    ctx.spec_skill_names = BTreeSet::from(["subject".to_string(), "ablated".to_string()]);

    let hooks = FakeCliHooks {
        name: "hermes",
        config_home: ".hermes",
        supports_mcp: true,
        recursive: true,
        from_dir: false,
        manifest: Some(".bundled_manifest"),
        rules: &[],
        settings: &["config.yaml"],
        synced_prefix: None,
        config_home_env: Some("HERMES_HOME"),
    };
    fs::write(real.join(".hermes/config.yaml"), "model: x\n").unwrap();

    let staged = stage(&hooks, &ctx).unwrap();
    assert_eq!(staged.skill_names(), vec!["personal"]);
    assert!(iso.join(".hermes/skills/personal/SKILL.md").is_file());
    assert!(
        fs::read_to_string(iso.join(".hermes/skills/personal/SKILL.md"))
            .unwrap()
            .contains("first")
    );
    assert!(!iso.join(".hermes/skills/ablated").exists());
    assert!(!iso.join(".hermes/skills/apple-notes").exists());
    assert!(!iso.join(".hermes/skills/imagegen").exists());

    let mut report = AgentReport::new();
    report.mcp_servers = Some(vec!["mine".to_string()]);
    assert_eq!(
        staged.loaded(&report),
        Some(vec![
            "mcp:mine".to_string(),
            "settings:config.yaml".to_string(),
            "skill:personal".to_string(),
        ])
    );

    // Unknown MCP inventory records UNLISTED_MCP
    let report_unlisted = AgentReport::new();
    assert_eq!(
        staged.loaded(&report_unlisted),
        Some(vec![
            UNLISTED_MCP.to_string(),
            "settings:config.yaml".to_string(),
            "skill:personal".to_string(),
        ])
    );
}

#[test]
fn non_recursive_from_dir_skips_nested_and_root_and_tracks_synced_and_builtins() {
    let _lock = global_lock();
    let mut env = EnvGuard::new();
    let tmp = TempDir::new().unwrap();
    let real = tmp.path().join("real");
    let skills = real.join(".claude/skills");
    write_skill(&skills, "personal", "body");
    write_skill(&skills.join("synced/bucket-1"), "pdf", "cached");
    write_skill(&skills.join("category"), "nested", "nested");
    write_skill(&skills, ".hidden", "hidden");
    fs::write(skills.join("SKILL.md"), "---\nname: stray\n---\n").unwrap();
    fs::write(real.join(".claude/CLAUDE.md"), "my rules").unwrap();
    env.set("HOME", &real.to_string_lossy());
    env.remove("CLAUDE_CONFIG_DIR");

    let iso = tmp.path().join("iso");
    let mut ctx = run_context(
        iso.to_string_lossy(),
        tmp.path().join("w").to_string_lossy(),
    );
    ctx.user_customizations = true;
    ctx.spec_skill_names = BTreeSet::from(["subject".to_string()]);

    let hooks = FakeCliHooks {
        name: "claude-code",
        config_home: ".claude",
        supports_mcp: true,
        recursive: false,
        from_dir: true,
        manifest: None,
        rules: &["CLAUDE.md"],
        settings: &["settings.json"],
        synced_prefix: Some("anthropic-skills:"),
        config_home_env: Some("CLAUDE_CONFIG_DIR"),
    };

    let staged = stage(&hooks, &ctx).unwrap();
    assert_eq!(staged.skill_names(), vec!["personal"]);
    assert_eq!(
        fs::read_to_string(iso.join(".claude/CLAUDE.md")).unwrap(),
        "my rules"
    );

    let mut report = AgentReport::new();
    report.exposed_skills = Some(vec![
        "subject".to_string(),
        "personal".to_string(),
        "anthropic-skills:pdf".to_string(),
        "debug".to_string(),
    ]);
    report.mcp_servers = Some(Vec::new());

    assert_eq!(
        staged.user_skill_names(&report),
        vec!["anthropic-skills:pdf", "personal"]
    );
    assert_eq!(staged.builtin(&report), Some(vec!["debug".to_string()]));
    assert_eq!(
        staged.loaded(&report),
        Some(vec![
            "rules:CLAUDE.md".to_string(),
            "skill:anthropic-skills:pdf".to_string(),
            "skill:personal".to_string(),
        ])
    );

    // Isolated mode stages nothing and never promotes synced skills into user_skill_names or builtin
    let mut iso_ctx = ctx.clone();
    iso_ctx.user_customizations = false;
    let isolated = stage(&hooks, &iso_ctx).unwrap();
    let mut iso_report = AgentReport::new();
    iso_report.exposed_skills = Some(vec![
        "subject".to_string(),
        "anthropic-skills:pdf".to_string(),
        "debug".to_string(),
    ]);
    iso_report.mcp_servers = Some(Vec::new());
    assert!(isolated.loaded(&iso_report).is_none());
    assert!(isolated.user_skill_names(&iso_report).is_empty());
    assert_eq!(
        isolated.builtin(&iso_report),
        Some(vec!["debug".to_string()])
    );
}

#[test]
fn invalid_user_skill_name_is_rejected() {
    let tmp = TempDir::new().unwrap();
    let bad = tmp.path().join("bad");
    fs::create_dir_all(&bad).unwrap();
    fs::write(bad.join("SKILL.md"), "---\nname: ../escape\n---\nbody").unwrap();

    let err = discover_user_skills(
        &[tmp.path().to_path_buf()],
        &BTreeSet::new(),
        true,
        false,
        None,
    )
    .unwrap_err();
    assert!(matches!(err, HarnessError::Configuration(_)));
    assert!(err.to_string().contains("Invalid user skill name"));
}

#[test]
fn unsupported_mcp_backend_stages_nothing() {
    let _lock = global_lock();
    let mut env = EnvGuard::new();
    let tmp = TempDir::new().unwrap();
    let real = tmp.path().join("real");
    write_skill(&real.join(".nomcp/skills"), "personal", "body");
    env.set("HOME", &real.to_string_lossy());

    let iso = tmp.path().join("iso");
    let mut ctx = run_context(
        iso.to_string_lossy(),
        tmp.path().join("w").to_string_lossy(),
    );
    ctx.user_customizations = true;

    let hooks = FakeCliHooks {
        name: "no-mcp",
        config_home: ".nomcp",
        supports_mcp: false,
        recursive: true,
        from_dir: false,
        manifest: None,
        rules: &[],
        settings: &[],
        synced_prefix: None,
        config_home_env: None,
    };

    let staged = stage(&hooks, &ctx).unwrap();
    assert!(staged.skill_names().is_empty());
    assert!(!iso.join(".nomcp/skills/personal").exists());
}

#[cfg(unix)]
#[test]
fn copy_user_tree_repoints_escaping_relative_symlinks() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new().unwrap();
    let outside = tmp.path().join("outside.txt");
    fs::write(&outside, "secret").unwrap();

    let src = tmp.path().join("src");
    fs::create_dir_all(src.join("sub")).unwrap();
    fs::write(src.join("inside.txt"), "ok").unwrap();
    symlink(Path::new("../inside.txt"), src.join("sub/internal_link")).unwrap();
    symlink(Path::new("../../outside.txt"), src.join("sub/escape_link")).unwrap();

    let dst = tmp.path().join("copy");
    copy_user_tree(&src, &dst).unwrap();

    // Internal symlink stays relative; escaping symlink becomes absolute pointing to outside.txt
    assert!(!fs::read_link(dst.join("sub/internal_link"))
        .unwrap()
        .is_absolute());
    let escaped_target = fs::read_link(dst.join("sub/escape_link")).unwrap();
    assert!(escaped_target.is_absolute());
    assert_eq!(escaped_target, outside);
    assert_eq!(
        fs::read_to_string(dst.join("sub/escape_link")).unwrap(),
        "secret"
    );
}

#[test]
fn staged_user_layer_excludes_spec_mcps() {
    let mut layer = StagedUserLayer {
        loads_user_layer: true,
        spec_skill_names: BTreeSet::new(),
        spec_mcp_names: BTreeSet::from(["declared".to_string()]),
        files: vec![],
        skills: vec![],
        plugin_skill_paths: IndexMap::from([("p:s".to_string(), "plugins/s/SKILL.md".to_string())]),
        synced_skill_prefix: None,
    };
    layer.files.push("plugin:p@m".to_string());
    let mut rep = AgentReport::new();
    rep.mcp_servers = Some(vec!["declared".to_string(), "personal".to_string()]);
    assert_eq!(
        layer.loaded(&rep),
        Some(vec![
            "mcp:personal".to_string(),
            "plugin:p@m".to_string(),
            "skill:p:s".to_string(),
        ])
    );
}
