"""User customizations observed at the CLI attempt boundary."""

import json
import os
import subprocess
import sys
from datetime import datetime, timezone
from pathlib import Path

import pytest
from conftest import patch_cli_calls, run_context

from caliper.harness import user_layer
from caliper.harness.antigravity import AntigravityHarness
from caliper.harness.base import AgentReport, CliHarness
from caliper.harness.claude_code import ClaudeCodeHarness
from caliper.harness.codex import CodexHarness
from caliper.harness.hermes import HermesHarness
from caliper.harness.opencode import OpenCodeHarness
from caliper.harness.pi import PiHarness
from caliper.harness.user_layer import UNLISTED_MCP
from caliper.schema.results import AggregateScore, McpUsage, RunMeta, RunResults
from caliper.skills import SkillRef


@pytest.fixture(autouse=True)
def _posix_layout(monkeypatch):
    """These tests exercise the ``.hermes`` layout; Windows has ``test_hermes_windows.py``."""
    monkeypatch.setattr(sys, "platform", "linux")


@pytest.mark.parametrize(
    ("backend", "folder"),
    [
        (ClaudeCodeHarness, ".claude"),
        (CodexHarness, ".codex"),
        (HermesHarness, ".hermes"),
        (PiHarness, ".pi/agent"),
    ],
)
@pytest.mark.parametrize("loads", [True, False])
def test_user_skills_are_copied_and_declared_names_win(
    monkeypatch, tmp_path, backend, folder, loads
):
    home = tmp_path / "real"
    for name in ["personal", "subject", "ablated"]:
        skill = home / folder / "skills" / name
        skill.mkdir(parents=True)
        (skill / "SKILL.md").write_text(
            f"---\nname: {name}\ndescription: test\n---\nuser"
        )
    source = tmp_path / "source"
    source.mkdir()
    (source / "SKILL.md").write_text("---\nname: subject\ndescription: test\n---\nspec")
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda n: n)
    monkeypatch.setattr("caliper.harness.codex.CODEX_APP_CLI", tmp_path / "missing")
    monkeypatch.setattr(
        ClaudeCodeHarness, "_seed_credentials_from_keychain", lambda *a: None
    )

    def fake(cmd, **kwargs):
        return subprocess.CompletedProcess(
            cmd,
            0,
            stdout=json.dumps({"type": "system", "subtype": "init", "mcp_servers": []}),
            stderr="",
        )

    patch_cli_calls(monkeypatch, fake)
    iso = tmp_path / "iso"
    result = backend().run(
        run_context(
            isolated_home=str(iso),
            user_customizations=loads,
            skill_refs=[SkillRef("subject", source / "SKILL.md")],
            spec_skill_names=frozenset({"subject", "ablated"}),
        )
    )
    root = iso / folder / "skills"
    assert (root / "subject" / "SKILL.md").read_text().endswith("spec")
    assert not (root / "ablated").exists()
    assert (root / "personal" / "SKILL.md").exists() is loads
    if loads:
        assert result.loaded_user_customizations == ["skill:personal"]
        (root / "personal" / "SKILL.md").write_text("attempt mutation")
        assert (
            (home / folder / "skills" / "personal" / "SKILL.md")
            .read_text()
            .endswith("user")
        )
    else:
        assert result.loaded_user_customizations is None


@pytest.mark.parametrize(
    ("backend", "folder", "settings", "rules", "content", "marker"),
    [
        (
            ClaudeCodeHarness,
            ".claude",
            "settings.json",
            "CLAUDE.md",
            '{"hooks": {}, "env": {"PERSONAL": "yes"}}',
            "PERSONAL",
        ),
        (
            CodexHarness,
            ".codex",
            "config.toml",
            "AGENTS.md",
            'developer_instructions = "personal"\nmodel_reasoning_effort = "high"\n',
            "developer_instructions",
        ),
        (
            HermesHarness,
            ".hermes",
            "config.yaml",
            None,
            "model:\n  provider: anthropic\nagent:\n  max_turns: 9\n",
            "max_turns",
        ),
    ],
)
@pytest.mark.parametrize("loads", [True, False])
def test_settings_and_rules_follow_the_switch(
    monkeypatch, tmp_path, backend, folder, settings, rules, content, marker, loads
):
    home = tmp_path / "real"
    real = home / folder
    real.mkdir(parents=True)
    (real / settings).write_text(content)
    if rules:
        (real / rules).write_text("Personal instructions")
    (real / "SOUL.md").write_text("Persona")
    (real / "MEMORY.md").write_text("Mutable memory")
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda n: n)
    monkeypatch.setattr("caliper.harness.codex.CODEX_APP_CLI", tmp_path / "missing")
    monkeypatch.setattr(
        ClaudeCodeHarness, "_seed_credentials_from_keychain", lambda *a: None
    )
    patch_cli_calls(
        monkeypatch,
        lambda cmd, **kwargs: subprocess.CompletedProcess(
            cmd,
            0,
            stdout=json.dumps({"type": "system", "subtype": "init", "mcp_servers": []}),
            stderr="",
        ),
    )
    iso = tmp_path / "iso"
    result = backend().run(
        run_context(isolated_home=str(iso), user_customizations=loads)
    )
    staged = iso / folder
    text = (staged / settings).read_text() if (staged / settings).exists() else ""
    assert (marker in text) is loads
    if rules:
        assert (staged / rules).exists() is loads
    assert not (staged / "SOUL.md").exists()
    assert not (staged / "MEMORY.md").exists()
    if loads:
        expected = [f"settings:{settings}"]
        if rules:
            expected.append(f"rules:{rules}")
        assert result.loaded_user_customizations == sorted(expected)


@pytest.mark.parametrize("loads", [True, False])
@pytest.mark.parametrize(
    ("skill_location", "skill_name", "command_name"),
    [
        ("skills/review", "review", "review:review"),
        ("skills/review", "fancy", "review:fancy"),
        (".", "root-skill", "review:root-skill"),
        ("skills/review", "review:fancy", "review:fancy"),
    ],
)
def test_claude_plugins_use_private_installations(
    monkeypatch, tmp_path, loads, skill_location, skill_name, command_name
):
    home = tmp_path / "real"
    real = home / ".claude"
    plugins = real / "plugins"
    plugin = plugins / "cache" / "market" / "review" / "1.0"
    (plugin / "examples").mkdir(parents=True)
    (plugin / "examples/SKILL.md").write_text("Example, not an installed skill")
    (plugin / skill_location).mkdir(parents=True, exist_ok=True)
    (plugin / skill_location / "SKILL.md").write_text(
        f"---\nname: {skill_name}\ndescription: Review\n---\nReview code"
    )
    (real / "settings.json").write_text(
        json.dumps(
            {"enabledPlugins": {"review@market": True, "disabled@market": False}}
        )
    )
    (plugins / "installed_plugins.json").write_text(
        json.dumps(
            {
                "version": 2,
                "plugins": {
                    "review@market": [
                        {"scope": "user", "installPath": str(plugin), "version": "1.0"}
                    ],
                    "project@market": [{"scope": "project", "installPath": "/missing"}],
                },
            }
        )
    )
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setattr(
        ClaudeCodeHarness, "_seed_credentials_from_keychain", lambda *a: None
    )
    patch_cli_calls(
        monkeypatch,
        lambda cmd, **kwargs: subprocess.CompletedProcess(
            cmd,
            0,
            stdout=json.dumps({"type": "system", "subtype": "init", "mcp_servers": []}),
            stderr="",
        ),
    )
    iso = tmp_path / "iso"
    result = ClaudeCodeHarness().run(
        run_context(isolated_home=str(iso), user_customizations=loads)
    )
    registry = iso / ".claude/plugins/installed_plugins.json"
    assert registry.exists() is loads
    if loads:
        entries = json.loads(registry.read_text())["plugins"]
        assert set(entries) == {"review@market"}
        installed = Path(entries["review@market"][0]["installPath"])
        assert installed.is_relative_to(iso)
        assert (installed / skill_location / "SKILL.md").is_file()
        assert result.loaded_user_customizations == [
            "plugin:review@market",
            "settings:settings.json",
            f"skill:{command_name}",
        ]
        assert command_name in result.user_skill_names
        suffix = result.user_skill_paths[command_name]
        assert not Path(suffix).is_absolute()
        assert (iso / ".claude" / suffix).is_file()


def test_claude_plugin_metadata_is_read_as_utf8(monkeypatch, tmp_path):
    # "Ł" encodes to C5 81, and 0x81 is undefined in cp1252, Windows' default.
    home = tmp_path / "real"
    real = home / ".claude"
    plugins = real / "plugins"
    plugin = plugins / "cache" / "market" / "review" / "1.0"
    (plugin / ".claude-plugin").mkdir(parents=True)
    (plugin / ".claude-plugin/plugin.json").write_text(
        json.dumps({"name": "review", "description": "Łódź"}, ensure_ascii=False),
        encoding="utf-8",
    )
    (plugin / "skills/review").mkdir(parents=True)
    (plugin / "skills/review/SKILL.md").write_text(
        "---\nname: review\ndescription: Łódź\n---\nReview code", encoding="utf-8"
    )
    (real / "settings.json").write_text(
        json.dumps({"enabledPlugins": {"review@market": True}})
    )
    (plugins / "installed_plugins.json").write_text(
        json.dumps(
            {
                "version": 2,
                "plugins": {
                    "review@market": [
                        {
                            "scope": "user",
                            "installPath": str(plugin),
                            "version": "Łódź",
                        }
                    ],
                },
            },
            ensure_ascii=False,
        ),
        encoding="utf-8",
    )
    monkeypatch.setenv("HOME", str(home))
    # Path.home() on a Windows host reads USERPROFILE, not HOME.
    monkeypatch.setenv("USERPROFILE", str(home))
    monkeypatch.setattr(
        ClaudeCodeHarness, "_seed_credentials_from_keychain", lambda *a: None
    )
    patch_cli_calls(
        monkeypatch,
        lambda cmd, **kwargs: subprocess.CompletedProcess(
            cmd,
            0,
            stdout=json.dumps({"type": "system", "subtype": "init", "mcp_servers": []}),
            stderr="",
        ),
    )
    result = ClaudeCodeHarness().run(
        run_context(isolated_home=str(tmp_path / "iso"), user_customizations=True)
    )
    assert "review:review" in result.user_skill_names


@pytest.mark.parametrize(
    "frontmatter", ["description: Review", "name: renamed\ndescription: Review"]
)
def test_claude_user_skills_keep_the_directory_command_name(
    monkeypatch, tmp_path, frontmatter
):
    home = tmp_path / "real"
    source = home / ".claude/skills/native"
    source.mkdir(parents=True)
    (source / "SKILL.md").write_text(f"---\n{frontmatter}\n---\nReview")
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setattr(
        ClaudeCodeHarness, "_seed_credentials_from_keychain", lambda *a: None
    )
    patch_cli_calls(
        monkeypatch,
        lambda cmd, **kwargs: subprocess.CompletedProcess(
            cmd,
            0,
            stdout=json.dumps({"type": "system", "subtype": "init", "mcp_servers": []}),
            stderr="",
        ),
    )
    iso = tmp_path / "iso"
    result = ClaudeCodeHarness().run(
        run_context(isolated_home=str(iso), user_customizations=True)
    )
    assert (iso / ".claude/skills/native/SKILL.md").is_file()
    assert result.loaded_user_customizations == ["skill:native"]


@pytest.mark.parametrize(
    ("backend", "folder"),
    [
        (CodexHarness, ".codex"),
        (HermesHarness, ".hermes"),
        (PiHarness, ".pi/agent"),
    ],
)
def test_cli_shipped_skills_are_not_user_skills(monkeypatch, tmp_path, backend, folder):
    home = tmp_path / "real"
    skills = home / folder / "skills"
    for location, name in [
        (".system/imagegen", "imagegen"),
        ("apple/apple-notes", "apple-notes"),
        ("notes/personal", "personal"),
        ("other/personal", "personal"),
    ]:
        (skills / location).mkdir(parents=True)
        (skills / location / "SKILL.md").write_text(
            f"---\nname: {name}\ndescription: test\n---\n{location}"
        )
    (skills / ".bundled_manifest").write_text("apple-notes:abc123\n")
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda n: n)
    monkeypatch.setattr("caliper.harness.codex.CODEX_APP_CLI", tmp_path / "missing")
    patch_cli_calls(
        monkeypatch,
        lambda cmd, **kwargs: subprocess.CompletedProcess(
            cmd,
            0,
            stdout=json.dumps({"type": "system", "subtype": "init", "mcp_servers": []}),
            stderr="",
        ),
    )
    iso = tmp_path / "iso"
    result = backend().run(
        run_context(isolated_home=str(iso), user_customizations=True)
    )
    skill_names = {
        n for n in result.loaded_user_customizations if n.startswith("skill:")
    }
    # Only hermes ships a manifest of bundled skills; hidden roots are skipped
    # everywhere, and the first of two same-named skills wins on recursive backends.
    expected = {"skill:personal"}
    if backend is not HermesHarness:
        expected.add("skill:apple-notes")
    assert skill_names == expected
    assert (
        (iso / folder / "skills/personal/SKILL.md")
        .read_text()
        .endswith("notes/personal")
    )


def test_claude_user_skills_skip_synced_cache_and_nested_dirs(monkeypatch, tmp_path):
    home = tmp_path / "real"
    skills = home / ".claude/skills"
    for location, name in [
        ("personal", "personal"),
        ("synced/bucket-1/pdf", "pdf"),
        ("synced/bucket-1/stale-cached", "stale-cached"),
        ("category/nested", "nested"),
        (".hidden", "hidden"),
    ]:
        (skills / location).mkdir(parents=True)
        (skills / location / "SKILL.md").write_text(
            f"---\nname: {name}\ndescription: test\n---\n{location}"
        )
    (skills / "personal/references").mkdir()
    (skills / "personal/references/guide.md").write_text("guide")
    (skills / "SKILL.md").write_text("---\nname: stray\ndescription: test\n---\n")
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setattr(
        ClaudeCodeHarness, "_seed_credentials_from_keychain", lambda *a: None
    )
    init = {
        "type": "system",
        "subtype": "init",
        "mcp_servers": [],
        "skills": ["personal", "anthropic-skills:pdf", "debug"],
    }
    patch_cli_calls(
        monkeypatch,
        lambda cmd, **kwargs: subprocess.CompletedProcess(
            cmd, 0, stdout=json.dumps(init), stderr=""
        ),
    )
    iso = tmp_path / "iso"
    result = ClaudeCodeHarness().run(
        run_context(isolated_home=str(iso), user_customizations=True)
    )
    installed = iso / ".claude/skills"
    assert sorted(p.name for p in installed.iterdir()) == ["personal"]
    assert (installed / "personal/references/guide.md").read_text() == "guide"
    assert result.loaded_user_customizations == [
        "skill:anthropic-skills:pdf",
        "skill:personal",
    ]
    assert result.user_skill_names == ["anthropic-skills:pdf", "personal"]
    assert result.builtin_skill_names == ["debug"]


@pytest.mark.skipif(os.name == "nt", reason="symlinks need privileges on Windows")
def test_claude_user_skills_load_direct_symlinks(monkeypatch, tmp_path):
    home = tmp_path / "real"
    external = home / ".agents/skills/real-target"
    external.mkdir(parents=True)
    (external / "SKILL.md").write_text(
        "---\nname: other-name\ndescription: test\n---\nLinked body"
    )
    skills = home / ".claude/skills"
    (skills / "synced/bucket-1/cached").mkdir(parents=True)
    (skills / "synced/bucket-1/cached/SKILL.md").write_text(
        "---\nname: cached\ndescription: test\n---\nCached body"
    )
    (skills / "linked-skill").symlink_to(external, target_is_directory=True)
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setattr(
        ClaudeCodeHarness, "_seed_credentials_from_keychain", lambda *a: None
    )
    patch_cli_calls(
        monkeypatch,
        lambda cmd, **kwargs: subprocess.CompletedProcess(
            cmd,
            0,
            stdout=json.dumps({"type": "system", "subtype": "init", "mcp_servers": []}),
            stderr="",
        ),
    )
    iso = tmp_path / "iso"
    result = ClaudeCodeHarness().run(
        run_context(isolated_home=str(iso), user_customizations=True)
    )
    installed = iso / ".claude/skills"
    assert sorted(p.name for p in installed.iterdir()) == ["linked-skill"]
    assert (installed / "linked-skill/SKILL.md").read_text().endswith("Linked body")
    assert result.loaded_user_customizations == ["skill:linked-skill"]


def test_skills_are_recorded_when_the_mcp_inventory_is_unknown(monkeypatch, tmp_path):
    home = tmp_path / "real"
    skill = home / ".claude/skills/personal"
    skill.mkdir(parents=True)
    (skill / "SKILL.md").write_text("---\nname: personal\ndescription: test\n---\n")
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setattr(
        ClaudeCodeHarness, "_seed_credentials_from_keychain", lambda *a: None
    )
    patch_cli_calls(
        monkeypatch,
        lambda cmd, **kwargs: subprocess.CompletedProcess(cmd, 0, stdout="", stderr=""),
    )
    result = ClaudeCodeHarness().run(
        run_context(isolated_home=str(tmp_path / "iso"), user_customizations=True)
    )
    assert result.loaded_user_customizations == [UNLISTED_MCP, "skill:personal"]


# --- the staging module, without spawning a CLI ------------------------------


def _personal_skill(home: Path, folder: str) -> None:
    skill = home / folder / "skills" / "personal"
    skill.mkdir(parents=True)
    (skill / "SKILL.md").write_text("---\nname: personal\ndescription: test\n---\n")


@pytest.mark.parametrize(
    ("backend", "folder", "rules"),
    [
        (ClaudeCodeHarness, ".claude", "CLAUDE.md"),
        (CodexHarness, ".codex", "AGENTS.md"),
        (HermesHarness, ".hermes", None),
        (PiHarness, ".pi/agent", "AGENTS.md"),
    ],
)
def test_staging_copies_the_user_layer_into_the_attempt_home(
    monkeypatch, tmp_path, backend, folder, rules
):
    """Staged against a temp home, read back through one value: no CLI involved."""
    home = tmp_path / "real"
    _personal_skill(home, folder)
    if rules:
        (home / folder / rules).write_text("Personal instructions")
    monkeypatch.setenv("HOME", str(home))
    iso = tmp_path / "iso"
    ctx = run_context(isolated_home=str(iso), user_customizations=True)

    staged = user_layer.stage(backend(), ctx)

    assert staged.skill_names == ["personal"]
    assert (iso / folder / "skills/personal/SKILL.md").is_file()
    expected = ["skill:personal"] + ([f"rules:{rules}"] if rules else [])
    report = AgentReport(read_mcp_servers=lambda: ["mine"])
    assert staged.loaded(report) == sorted(["mcp:mine", *expected])


@pytest.mark.parametrize(
    ("backend", "variable", "folder", "rules"),
    [
        (ClaudeCodeHarness, "CLAUDE_CONFIG_DIR", ".claude", "CLAUDE.md"),
        (CodexHarness, "CODEX_HOME", ".codex", "AGENTS.md"),
        (HermesHarness, "HERMES_HOME", ".hermes", None),
        (PiHarness, "PI_CODING_AGENT_DIR", ".pi/agent", "AGENTS.md"),
    ],
)
def test_staging_reads_the_config_home_the_operator_selected(
    monkeypatch, tmp_path, backend, variable, folder, rules
):
    """The user layer is the selected config home's, as the CLI would load it."""
    selected = tmp_path / "selected"
    _personal_skill(selected, "")
    if rules:
        (selected / rules).write_text("Personal instructions")
    monkeypatch.setenv(variable, str(selected))
    monkeypatch.setenv("HOME", str(tmp_path / "real"))
    iso = tmp_path / "iso"
    ctx = run_context(isolated_home=str(iso), user_customizations=True)

    staged = user_layer.stage(backend(), ctx)

    assert staged.skill_names == ["personal"]
    assert (iso / folder / "skills/personal/SKILL.md").is_file()
    if rules:
        assert (iso / folder / rules).read_text() == "Personal instructions"


def test_an_isolated_attempt_stages_and_records_nothing(monkeypatch, tmp_path):
    home = tmp_path / "real"
    _personal_skill(home, ".claude")
    monkeypatch.setenv("HOME", str(home))
    iso = tmp_path / "iso"
    ctx = run_context(isolated_home=str(iso), user_customizations=False)

    staged = user_layer.stage(ClaudeCodeHarness(), ctx)

    assert staged.skill_names == []
    assert not (iso / ".claude/skills/personal").exists()
    assert staged.loaded(AgentReport(read_mcp_servers=lambda: ["mine"])) is None


def test_a_backend_without_mcp_stages_nothing_even_when_asked(monkeypatch, tmp_path):
    """The run seam already turns the choice off here; staging agrees on its own."""

    class NoMcpHarness(CliHarness):
        name = "no-mcp"
        config_home = ".no-mcp"

        def _command(self, ctx, planted):  # pragma: no cover
            raise NotImplementedError

        def _read(self, proc, ctx):  # pragma: no cover
            raise NotImplementedError

    home = tmp_path / "real"
    _personal_skill(home, ".no-mcp")
    monkeypatch.setenv("HOME", str(home))
    iso = tmp_path / "iso"
    ctx = run_context(isolated_home=str(iso), user_customizations=True)

    staged = user_layer.stage(NoMcpHarness(), ctx)

    assert staged.skill_names == []
    assert not (iso / ".no-mcp/skills/personal").exists()


def test_built_in_skills_are_what_is_neither_declared_nor_the_users(
    monkeypatch, tmp_path
):
    home = tmp_path / "real"
    _personal_skill(home, ".claude")
    monkeypatch.setenv("HOME", str(home))
    ctx = run_context(
        isolated_home=str(tmp_path / "iso"),
        user_customizations=True,
        spec_skill_names=frozenset({"subject"}),
    )
    staged = user_layer.stage(ClaudeCodeHarness(), ctx)

    exposed = AgentReport(exposed_skills=["subject", "personal", "debug"])
    assert staged.builtin(exposed) == ["debug"]
    assert staged.builtin(AgentReport()) is None


@pytest.mark.parametrize("loads", [True, False])
def test_synced_account_skills_are_the_users_never_built_in(
    monkeypatch, tmp_path, loads
):
    """Skills Claude Code syncs from claude.ai come from the account, not the CLI."""
    home = tmp_path / "real"
    _personal_skill(home, ".claude")
    monkeypatch.setenv("HOME", str(home))
    ctx = run_context(isolated_home=str(tmp_path / "iso"), user_customizations=loads)
    staged = user_layer.stage(ClaudeCodeHarness(), ctx)

    report = AgentReport(
        exposed_skills=["personal", "anthropic-skills:pdf", "debug"],
        read_mcp_servers=list,
    )
    assert "anthropic-skills:pdf" not in (staged.builtin(report) or [])
    if loads:
        assert "skill:anthropic-skills:pdf" in staged.loaded(report)
        assert "anthropic-skills:pdf" in staged.user_skill_names(report)
    else:
        assert staged.loaded(report) is None
        assert staged.user_skill_names(report) == []


@pytest.mark.parametrize(
    ("backend", "config_rel", "config_body", "stdout"),
    [
        pytest.param(
            CodexHarness,
            ".codex/config.toml",
            '[mcp_servers.active]\ncommand = "echo"\n\n'
            '[mcp_servers.off]\ncommand = "echo"\nenabled = false\n',
            "",
            id="codex",
        ),
        pytest.param(
            OpenCodeHarness,
            ".config/opencode/opencode.json",
            json.dumps(
                {
                    "mcp": {
                        "active": {"type": "local", "command": ["echo"]},
                        "off": {
                            "type": "local",
                            "command": ["echo"],
                            "enabled": False,
                        },
                    }
                }
            ),
            "",
            id="opencode",
        ),
        pytest.param(
            AntigravityHarness,
            ".gemini/config/mcp_config.json",
            json.dumps(
                {
                    "mcpServers": {
                        "active": {"command": "echo"},
                        "off": {"command": "echo", "disabled": True},
                    }
                }
            ),
            "",
            id="antigravity",
        ),
        pytest.param(
            HermesHarness,
            ".hermes/config.yaml",
            "mcp_servers:\n"
            "  active:\n    command: echo\n"
            "  off:\n    command: echo\n    enabled: false\n",
            "",
            id="hermes",
        ),
        pytest.param(
            ClaudeCodeHarness,
            ".claude.json",
            json.dumps({"mcpServers": {"active": {"command": "echo"}}}),
            json.dumps(
                {
                    "type": "system",
                    "subtype": "init",
                    "mcp_servers": [
                        {"name": "active", "status": "connected"},
                        {"name": "off", "status": "disabled"},
                    ],
                }
            ),
            id="claude-code",
        ),
    ],
)
def test_disabled_user_mcp_servers_stay_out_of_customizations_and_mcp_usage(
    monkeypatch, tmp_path, backend, config_rel, config_body, stdout
):
    home = tmp_path / "real"
    cfg = home / config_rel
    cfg.parent.mkdir(parents=True)
    cfg.write_text(config_body, encoding="utf-8")
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.delenv("CODEX_HOME", raising=False)
    monkeypatch.delenv("HERMES_HOME", raising=False)
    monkeypatch.delenv("CLAUDE_CONFIG_DIR", raising=False)
    monkeypatch.delenv("XDG_CONFIG_HOME", raising=False)
    monkeypatch.delenv("XDG_DATA_HOME", raising=False)
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda n, **_: n)
    monkeypatch.setattr("caliper.harness.codex.CODEX_APP_CLI", tmp_path / "missing")
    monkeypatch.setattr(
        ClaudeCodeHarness, "_seed_credentials_from_keychain", lambda *a: None
    )
    patch_cli_calls(
        monkeypatch,
        lambda cmd, **kwargs: subprocess.CompletedProcess(
            cmd, 0, stdout=stdout, stderr=""
        ),
    )

    harness = backend()
    result = harness.run(
        run_context(isolated_home=str(tmp_path / "iso"), user_customizations=True)
    )

    assert result.loaded_user_customizations is not None
    assert "mcp:active" in result.loaded_user_customizations
    assert "mcp:off" not in result.loaded_user_customizations

    saved = RunResults(
        run=RunMeta(
            spec="demo",
            timestamp=datetime(2026, 8, 1, tzinfo=timezone.utc),
            k=1,
            backend=harness.name,
            mcp_servers=[],
            user_customizations=True,
            loaded_user_customizations=result.loaded_user_customizations,
        ),
        task_results=[],
        aggregate=AggregateScore(avg_score=0.0, per_task=[]),
    )
    assert [u.server for u in McpUsage.from_run_results(saved)] == ["active"]
