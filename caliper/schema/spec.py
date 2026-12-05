"""Eval spec (``.eval.yaml``) and planted history schemas and loader."""

from __future__ import annotations

import re
from collections import Counter
from collections.abc import Hashable, Iterable
from pathlib import Path, PurePosixPath, PureWindowsPath

import pydantic
import yaml
from yaml.constructor import ConstructorError

from caliper import backends

DEFAULT_USER_CUSTOMIZATIONS: bool = True  # docs/adr/0028


class _StrictModel(pydantic.BaseModel):
    model_config = pydantic.ConfigDict(extra="forbid", populate_by_name=True)


def parse_target(value: str) -> tuple[str | None, str | None, str | None]:
    """Parse ``[backend][:model][@effort]`` (docs/adr/0045)."""
    norm = backends.normalize_backend
    head, at, word = value.rpartition("@")
    effort = None
    if at and (word in backends.EFFORT_WORDS or norm(head) in backends.VALID_BACKENDS):
        value, effort = head, word or None
    if ":" in value:
        backend, _, model = value.partition(":")
        return norm(backend) or None, model or None, effort
    if (backend := norm(value)) in backends.VALID_BACKENDS:
        return backend, None, effort
    return None, value or None, effort


def assert_script_path(raw: str, spec_dir: Path) -> Path | None:
    raw = raw.strip()
    return None if "\n" in raw or not raw.endswith(".py") else spec_dir / raw


def _first_duplicate(values: Iterable[str]) -> str | None:
    return next((val for val, count in Counter(values).items() if count > 1), None)


class PlantedShellCall(_StrictModel):
    run: str
    output: str


# Backend-neutral turn of planted history (docs/adr/0036).
class PlantedTurn(_StrictModel):
    user: str | None = None
    assistant: str | None = None
    shell: list[PlantedShellCall] = []

    @property
    def slash_command(self) -> tuple[str, str] | None:
        pat = r"/([A-Za-z0-9_.-]+)(?:\s+(.*))?"
        match = re.fullmatch(pat, (self.user or "").strip(), re.DOTALL)
        return (match[1], (match[2] or "").strip()) if match else None

    @pydantic.model_validator(mode="after")
    def check_shape(self) -> PlantedTurn:
        if (self.user is None) == (self.assistant is None):
            raise ValueError("a turn has exactly one of `user:` or `assistant:`")
        if self.user is not None and self.shell:
            raise ValueError("only an assistant turn can run `shell:` commands")
        if self.assistant is not None and not self.assistant.strip() and not self.shell:
            raise ValueError("an assistant turn needs text or `shell:` commands")
        return self


def _read_yaml(path: Path, error_type: type[ValueError], prefix: str = "") -> object:
    try:
        return _load_yaml(path.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, yaml.YAMLError) as exc:
        raise error_type(f"{prefix}{exc}") from exc


def load_history(path: Path) -> list[PlantedTurn]:
    if not path.is_file():
        raise ValueError(f"history file not found: {path}")
    raw = _read_yaml(path, ValueError, f"history {path}: ")
    if not raw:
        raise ValueError(f"history {path} needs at least one turn")
    if not isinstance(raw, list):
        msg = f"history {path} must be a list of turns, not {_yaml_kind(raw)}"
        raise ValueError(msg)
    try:
        turns = pydantic.TypeAdapter(list[PlantedTurn]).validate_python(raw)
    except pydantic.ValidationError as exc:
        err = exc.errors()[0]
        turn, *field = err["loc"]
        kind = err["type"]
        if kind == "extra_forbidden":
            msg = f"unknown key `{field.pop()}`"
        else:
            msg = str(err["ctx"]["error"]) if kind == "value_error" else err["msg"]
        where = f", {'.'.join(map(str, field))}" if field else ""
        label = turn + 1 if isinstance(turn, int) else turn
        raise ValueError(f"history turn {label}{where}: {msg}") from None
    if turns[0].user is None:
        raise ValueError(f"history {path} must start with a user turn")
    return turns


class TaskSpec(_StrictModel):
    id: str = ""
    name: str
    history: str | None = None
    prompt: str
    expect: str | None = None
    assert_script: str | None = pydantic.Field(None, alias="assert")
    activates: list[str] | None = None
    setup: str | None = None
    cleanup: str | None = None

    def planted_history(self, spec_dir: Path) -> list[PlantedTurn] | None:
        return load_history(spec_dir / self.history.strip()) if self.history else None

    @pydantic.field_validator("expect", "assert_script", "history")
    @classmethod
    def _non_blank(cls, value: str | None, info: pydantic.ValidationInfo) -> str | None:
        if value is not None and not value.strip():
            key = (info.field_name or "").removesuffix("_script")
            raise ValueError(f"`{key}:` is blank")
        return value

    @pydantic.field_validator("assert_script", "history")
    @classmethod
    def _check_file_refs(
        cls, value: str | None, info: pydantic.ValidationInfo
    ) -> str | None:
        if value and (spec_dir := (info.context or {}).get("spec_dir")):
            if info.field_name == "history":
                load_history(spec_dir / value.strip())
            elif (path := assert_script_path(value, spec_dir)) and not path.is_file():
                raise ValueError(f"assert script not found: {path}")
        return value

    @pydantic.model_validator(mode="after")
    def _require_check(self) -> TaskSpec:
        if not self.expect and not self.assert_script and self.activates is None:
            msg = f"Task '{self.name}' must have at least one of: expect, assert, activates"
            raise ValueError(msg)
        return self


class SandboxConfig(_StrictModel):
    forbidden_files: list[str] = []
    extra_path: list[str] = []

    @pydantic.field_validator("forbidden_files")
    def check_patterns_compile(cls, value: list[str]) -> list[str]:
        for index, pattern in enumerate(value):
            try:
                re.compile(pattern)
            except re.error as exc:
                msg = f"forbidden_files[{index}] is not a valid regex: {pattern!r} ({exc})"
                raise ValueError(msg) from exc
        return value


# Declared MCP server: local stdio or remote http/sse (docs/adr/0009, docs/adr/0011).
class McpServer(_StrictModel):
    type: str = "stdio"
    command: str | None = None
    args: list[str] = []
    env: dict[str, str] = {}
    url: str | None = None
    headers: dict[str, str] = {}

    @property
    def is_remote(self) -> bool:
        return self.type in {"http", "sse"}

    @pydantic.model_validator(mode="after")
    def check_transport(self) -> McpServer:
        if self.type not in {"stdio", "http", "sse"}:
            msg = f"invalid MCP server type '{self.type}': must be one of http, sse, stdio"
            raise ValueError(msg)
        if self.is_remote:
            label, req = f"remote MCP server (type: {self.type})", "url"
            other, forbid = "stdio-only", ("command", "args", "env")
        else:
            label, req = "stdio MCP server", "command"
            other, forbid = "remote-only (type: http / sse)", ("url", "headers")
        if not (getattr(self, req) or "").strip():
            raise ValueError(f"{label} requires a non-empty {req}")
        if stray := [key for key in forbid if getattr(self, key) not in (None, [], {})]:
            msg = f"{label} cannot set {', '.join(stray)}: those are {other} fields"
            raise ValueError(msg)
        return self


# Skill neighbourhood entry fetched from git (docs/adr/0016, docs/adr/0017).
class GitSkillSource(_StrictModel):
    repo: str
    ref: str | None = None
    path: str = "SKILL.md"

    @pydantic.field_validator("path")
    def check_path(cls, value: str) -> str:
        win, posix = PureWindowsPath(value), PurePosixPath(value)
        if "\\" in value or win.drive or win.root or ".." in posix.parts:
            msg = f"path '{value}' must stay inside the repo: use relative forward slashes"
            raise ValueError(msg)
        if posix.name != "SKILL.md":
            msg = f"path '{value}' must point at a SKILL.md file, not a directory"
            raise ValueError(msg)
        return value


class EvalSpec(_StrictModel):
    skills: list[str | GitSkillSource] = []
    sandbox: SandboxConfig = pydantic.Field(default_factory=SandboxConfig)
    mcp: dict[str, McpServer] = {}
    user_customizations: bool | None = None
    tasks: list[TaskSpec]

    @pydantic.field_validator("mcp")
    @classmethod
    def validate_server_names(cls, value: dict[str, McpServer]) -> dict[str, McpServer]:
        for name in value:
            if not re.fullmatch(r"[A-Za-z0-9_-]+", name):
                msg = f"invalid MCP server name '{name}': must match [A-Za-z0-9_-]+"
                raise ValueError(msg)
        return value

    @pydantic.field_validator("tasks")
    @classmethod
    def validate_tasks(cls, value: list[TaskSpec]) -> list[TaskSpec]:
        if not value:
            raise ValueError("a spec needs at least one task")
        if dup := _first_duplicate(task.name for task in value):
            raise ValueError(f"two tasks are named {dup!r}: task names must be unique")
        value = [
            task if task.id else task.model_copy(update={"id": f"task-{index:03d}"})
            for index, task in enumerate(value, 1)
        ]
        if dup_id := _first_duplicate(task.id for task in value):
            raise ValueError(f"two tasks have the id {dup_id!r}")
        return value


# Spec file could not be read or parsed into a candidate spec.
class UnreadableSpec(ValueError): ...


class _UniqueKeyLoader(yaml.SafeLoader):
    def construct_mapping(self, node, deep=False):
        if not isinstance(node, yaml.MappingNode):
            return super().construct_mapping(node, deep=deep)
        seen = set()
        for key_node, _ in node.value:
            if key_node.tag == "tag:yaml.org,2002:merge":
                continue
            key = self.construct_object(key_node, deep=deep)
            if isinstance(key, Hashable) and key not in seen:
                seen.add(key)
                continue
            ok = isinstance(key, Hashable)
            prob = f"found duplicate key {key!r}" if ok else "found unhashable key"
            marks = (node.start_mark, prob, key_node.start_mark)
            raise ConstructorError("while constructing a mapping", *marks)
        return super().construct_mapping(node, deep=deep)


def _load_yaml(text: str) -> object:
    return yaml.load(text, Loader=_UniqueKeyLoader)


def load_spec(path: Path) -> EvalSpec:
    if not is_usable_spec_name(spec_name(path)):
        msg = f"{path.name!r} gives no usable spec name; rename to <name>.eval.yaml"
        raise UnreadableSpec(msg)
    raw = _read_yaml(path, UnreadableSpec)
    if raw is None:
        raise UnreadableSpec("the spec is empty: it needs at least a `tasks:` list")
    if not isinstance(raw, dict):
        msg = f"the spec must be a mapping with a `tasks:` list, not a {type(raw).__name__}"
        raise UnreadableSpec(msg)
    raw_skill = raw.get("skill")
    skill = raw_skill if isinstance(raw_skill, dict) else {}
    bad = [
        f"  - skill.{key} (use --model)" for key in ("backend", "model") if key in skill
    ]
    if "judge" in raw:
        bad.append("  - judge (use --judge-model)")
    if bad:
        head = f"Engine fields moved to runtime flags (default: {backends.DEFAULT_BACKEND}). Delete:"
        raise UnreadableSpec("\n".join([head, *bad]))
    if "skill" in raw:
        hint = skill.get("path") or "./SKILL.md"
        msg = f"`skill:` was replaced by `skills:` (a list of skill paths). Replace with:\n\nskills:\n  - {hint}"
        raise UnreadableSpec(msg)
    tasks = raw.get("tasks")
    if "tasks" in raw and not isinstance(tasks, list):
        msg = f"`tasks:` must be a list of tasks, not {_yaml_kind(tasks)}"
        raise UnreadableSpec(msg)
    for index, task in enumerate(tasks or [], 1):
        if not isinstance(task, dict):
            msg = f"task {index} must be a mapping with `name:` and `prompt:`, not {_yaml_kind(task)} ({task!r})"
            raise UnreadableSpec(msg)
        task["id"] = f"task-{index:03d}"
    return EvalSpec.model_validate(raw, context={"spec_dir": path.parent})


def _yaml_kind(value: object) -> str:
    if value is None:
        return "nothing"
    kinds = {str: "a string", int: "a number", float: "a number", bool: "a boolean"}
    return kinds.get(type(value), "a list" if isinstance(value, list) else "a mapping")


def spec_name(path: Path) -> str:
    return path.stem.removesuffix(".eval")


def is_usable_spec_name(name: str) -> bool:
    return name not in ("", ".", "..") and not any(sep in name for sep in "/\\")
