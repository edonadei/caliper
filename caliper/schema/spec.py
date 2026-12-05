"""Eval spec (``.eval.yaml``) and planted history schemas and loader."""

from __future__ import annotations

import re
from collections.abc import Hashable, Iterable
from pathlib import Path, PurePosixPath, PureWindowsPath

import yaml
import yaml.constructor
from pydantic import (
    BaseModel,
    ConfigDict,
    Field,
    TypeAdapter,
    ValidationError,
    ValidationInfo,
    field_validator,
    model_validator,
)

from caliper.backends import (
    DEFAULT_BACKEND,
    EFFORT_WORDS,
    VALID_BACKENDS,
    normalize_backend,
)

DEFAULT_USER_CUSTOMIZATIONS: bool = True  # docs/adr/0028
_SLASH_COMMAND_RE = re.compile(r"/([A-Za-z0-9_.-]+)(?:\s+(.*))?", re.DOTALL)
_REMOTE_MCP_TYPES = frozenset({"http", "sse"})
_VALID_MCP_TYPES = frozenset({"stdio"}) | _REMOTE_MCP_TYPES
_MCP_NAME_RE = re.compile(r"[A-Za-z0-9_-]+")
_MCP_TRANSPORTS = {
    True: (
        "remote MCP server (type: {type})",
        "url",
        "stdio-only",
        ("command", "args", "env"),
    ),
    False: (
        "stdio MCP server",
        "command",
        "remote-only (type: http / sse)",
        ("url", "headers"),
    ),
}
_REMOVED_KEYS = {
    "skill.backend": "--model",
    "skill.model": "--model",
    "judge": "--judge-model",
}
_YAML_KINDS = {
    type(None): "nothing",
    str: "a string",
    int: "a number",
    float: "a number",
    bool: "a boolean",
}


class _StrictModel(BaseModel):
    model_config = ConfigDict(extra="forbid")


def parse_target(value: str) -> tuple[str | None, str | None, str | None]:
    """Parse ``[backend][:model][@effort]`` (docs/adr/0045)."""
    effort = None
    head, at, word = value.rpartition("@")
    if at and (word in EFFORT_WORDS or normalize_backend(head) in VALID_BACKENDS):
        value, effort = head, word or None
    if ":" in value:
        backend, _, model = value.partition(":")
        return normalize_backend(backend) or None, model or None, effort
    normalized = normalize_backend(value)
    if normalized in VALID_BACKENDS:
        return normalized, None, effort
    return None, value or None, effort


def assert_script_path(raw: str, spec_dir: Path) -> Path | None:
    raw = raw.strip()
    if "\n" in raw or not raw.endswith(".py"):
        return None
    path = Path(raw)
    return path if path.is_absolute() else spec_dir / path


def _first_duplicate(values: Iterable[str]) -> str | None:
    seen: set[str] = set()
    for value in values:
        if value in seen:
            return value
        seen.add(value)
    return None


class PlantedShellCall(_StrictModel):
    run: str
    output: str


class PlantedTurn(_StrictModel):
    """Backend-neutral turn of planted history (docs/adr/0036)."""

    user: str | None = None
    assistant: str | None = None
    shell: list[PlantedShellCall] = []

    @property
    def slash_command(self) -> tuple[str, str] | None:
        match = _SLASH_COMMAND_RE.fullmatch((self.user or "").strip())
        return (match[1], (match[2] or "").strip()) if match else None

    @model_validator(mode="after")
    def check_shape(self) -> PlantedTurn:
        if (self.user is None) == (self.assistant is None):
            raise ValueError("a turn has exactly one of `user:` or `assistant:`")
        if self.user is not None and self.shell:
            raise ValueError("only an assistant turn can run `shell:` commands")
        if self.assistant is not None and not self.assistant.strip() and not self.shell:
            raise ValueError("an assistant turn needs text or `shell:` commands")
        return self


_PLANTED_TURNS = TypeAdapter(list[PlantedTurn])


def load_history(path: Path) -> list[PlantedTurn]:
    if not path.is_file():
        raise ValueError(f"history file not found: {path}")
    try:
        raw = _load_yaml(path.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, yaml.YAMLError) as exc:
        raise ValueError(f"history {path}: {exc}") from exc
    if not raw:
        raise ValueError(f"history {path} needs at least one turn")
    if not isinstance(raw, list):
        raise ValueError(
            f"history {path} must be a list of turns, not {_yaml_kind(raw)}"
        )
    try:
        turns = _PLANTED_TURNS.validate_python(raw)
    except ValidationError as exc:
        err = exc.errors()[0]
        turn, *field = err["loc"]
        if err["type"] == "extra_forbidden":
            msg = f"unknown key `{field.pop()}`"
        elif err["type"] == "value_error":
            msg = str(err["ctx"]["error"])
        else:
            msg = err["msg"]
        where = ".".join(str(part) for part in field)
        label = f"turn {turn + 1 if isinstance(turn, int) else turn}"
        raise ValueError(
            f"history {label}{f', {where}' if where else ''}: {msg}"
        ) from None
    if turns[0].user is None:
        raise ValueError(f"history {path} must start with a user turn")
    return turns


class TaskSpec(_StrictModel):
    id: str = ""
    name: str
    history: str | None = None
    prompt: str
    expect: str | None = None
    assert_script: str | None = Field(None, alias="assert")
    activates: list[str] | None = None
    setup: str | None = None
    cleanup: str | None = None

    model_config = ConfigDict(populate_by_name=True, extra="forbid")

    @field_validator("expect", "assert_script", "history")
    @classmethod
    def validate_text_fields(
        cls, value: str | None, info: ValidationInfo
    ) -> str | None:
        if value is None:
            return None
        field = info.field_name
        if not value.strip():
            key = "assert" if field == "assert_script" else field
            raise ValueError(f"`{key}:` is blank")
        if (spec_dir := (info.context or {}).get("spec_dir")) is None:
            return value
        if field == "assert_script":
            path = assert_script_path(value, spec_dir)
            if path is not None and not path.is_file():
                raise ValueError(f"assert script not found: {path}")
        elif field == "history":
            load_history(spec_dir / value.strip())
        return value

    def planted_history(self, spec_dir: Path) -> list[PlantedTurn] | None:
        if self.history is None:
            return None
        return load_history(spec_dir / self.history.strip())

    @model_validator(mode="after")
    def require_at_least_one_check(self) -> TaskSpec:
        if not self.expect and not self.assert_script and self.activates is None:
            raise ValueError(
                f"Task '{self.name}' must have at least one of: expect, assert, activates"
            )
        return self


class SandboxConfig(_StrictModel):
    forbidden_files: list[str] = []
    extra_path: list[str] = []

    @field_validator("forbidden_files")
    @classmethod
    def check_patterns_compile(cls, value: list[str]) -> list[str]:
        for index, pattern in enumerate(value):
            try:
                re.compile(pattern)
            except re.error as exc:
                raise ValueError(
                    f"forbidden_files[{index}] is not a valid regex: {pattern!r} ({exc})"
                ) from exc
        return value


class McpServer(_StrictModel):
    """Declared MCP server: local ``stdio`` or remote ``http``/``sse`` (docs/adr/0009, docs/adr/0011)."""

    type: str = "stdio"
    command: str | None = None
    args: list[str] = []
    env: dict[str, str] = {}
    url: str | None = None
    headers: dict[str, str] = {}

    @property
    def is_remote(self) -> bool:
        return self.type in _REMOTE_MCP_TYPES

    @model_validator(mode="after")
    def check_transport(self) -> McpServer:
        if self.type not in _VALID_MCP_TYPES:
            valid = ", ".join(sorted(_VALID_MCP_TYPES))
            raise ValueError(
                f"invalid MCP server type '{self.type}': must be one of {valid}"
            )
        template, req_name, other, forbidden = _MCP_TRANSPORTS[self.is_remote]
        label = template.format(type=self.type)
        req_val = getattr(self, req_name)
        if not (req_val and req_val.strip()):
            raise ValueError(f"{label} requires a non-empty {req_name}")
        if stray := [
            name for name in forbidden if getattr(self, name) not in (None, [], {})
        ]:
            raise ValueError(
                f"{label} cannot set {', '.join(stray)}: those are {other} fields"
            )
        return self


class GitSkillSource(_StrictModel):
    """Skill neighbourhood entry fetched from git (docs/adr/0016, docs/adr/0017)."""

    repo: str
    ref: str | None = None
    path: str = "SKILL.md"

    @field_validator("path")
    @classmethod
    def check_path(cls, value: str) -> str:
        win = PureWindowsPath(value)
        if "\\" in value or win.drive or win.root or ".." in PurePosixPath(value).parts:
            raise ValueError(
                f"path '{value}' must stay inside the repo: use relative forward slashes"
            )
        if PurePosixPath(value).name != "SKILL.md":
            raise ValueError(
                f"path '{value}' must point at a SKILL.md file, not a directory"
            )
        return value


class EvalSpec(_StrictModel):
    skills: list[str | GitSkillSource] = []
    sandbox: SandboxConfig = Field(default_factory=SandboxConfig)
    mcp: dict[str, McpServer] = {}
    user_customizations: bool | None = None
    tasks: list[TaskSpec]

    @field_validator("mcp")
    @classmethod
    def validate_server_names(cls, value: dict[str, McpServer]) -> dict[str, McpServer]:
        for name in value:
            if not _MCP_NAME_RE.fullmatch(name):
                raise ValueError(
                    f"invalid MCP server name '{name}': must match [A-Za-z0-9_-]+"
                )
        return value

    @field_validator("tasks")
    @classmethod
    def validate_tasks(cls, value: list[TaskSpec]) -> list[TaskSpec]:
        if not value:
            raise ValueError("a spec needs at least one task")
        if duplicate := _first_duplicate(task.name for task in value):
            raise ValueError(
                f"two tasks are named {duplicate!r}: task names must be unique"
            )
        value = [
            task if task.id else task.model_copy(update={"id": f"task-{index:03d}"})
            for index, task in enumerate(value, 1)
        ]
        if duplicate_id := _first_duplicate(task.id for task in value):
            raise ValueError(f"two tasks have the id {duplicate_id!r}")
        return value


class UnreadableSpec(ValueError):
    """Spec file could not be read or parsed into a candidate spec."""


def _reject_legacy_keys(raw: dict) -> None:
    skill = raw.get("skill")
    offenders = [
        f"skill.{key}"
        for key in ("backend", "model")
        if isinstance(skill, dict) and key in skill
    ]
    if "judge" in raw:
        offenders.append("judge")
    if offenders:
        lines = [f"  - {key} (use {_REMOVED_KEYS[key]})" for key in offenders]
        raise UnreadableSpec(
            f"Engine fields moved to runtime flags (default: {DEFAULT_BACKEND}). Delete:\n"
            + "\n".join(lines)
        )
    if "skill" in raw:
        path = skill.get("path") if isinstance(skill, dict) else None
        raise UnreadableSpec(
            "`skill:` was replaced by `skills:` (a list of skill paths). "
            f"Replace with:\n\nskills:\n  - {path or './SKILL.md'}"
        )


class _UniqueKeyLoader(yaml.SafeLoader):
    def construct_mapping(self, node, deep=False):
        if isinstance(node, yaml.MappingNode):
            seen = set()
            for key_node, _ in node.value:
                if key_node.tag == "tag:yaml.org,2002:merge":
                    continue
                key = self.construct_object(key_node, deep=deep)
                if not isinstance(key, Hashable):
                    problem = "found unhashable key"
                elif key in seen:
                    problem = f"found duplicate key {key!r}"
                else:
                    seen.add(key)
                    continue
                raise yaml.constructor.ConstructorError(
                    "while constructing a mapping",
                    node.start_mark,
                    problem,
                    key_node.start_mark,
                )
        return super().construct_mapping(node, deep=deep)


def _load_yaml(text: str) -> object:
    return yaml.load(text, Loader=_UniqueKeyLoader)


def load_spec(path: Path) -> EvalSpec:
    if not is_usable_spec_name(spec_name(path)):
        raise UnreadableSpec(
            f"{path.name!r} gives no usable spec name; rename to <name>.eval.yaml"
        )
    try:
        raw = _load_yaml(path.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, yaml.YAMLError) as exc:
        raise UnreadableSpec(str(exc)) from exc
    if raw is None:
        raise UnreadableSpec("the spec is empty: it needs at least a `tasks:` list")
    if not isinstance(raw, dict):
        raise UnreadableSpec(
            f"the spec must be a mapping with a `tasks:` list, not a {type(raw).__name__}"
        )
    _reject_legacy_keys(raw)
    tasks = raw.get("tasks")
    if "tasks" in raw and not isinstance(tasks, list):
        raise UnreadableSpec(
            f"`tasks:` must be a list of tasks, not {_yaml_kind(tasks)}"
        )
    for index, task in enumerate(tasks or [], 1):
        if not isinstance(task, dict):
            raise UnreadableSpec(
                f"task {index} must be a mapping with `name:` and `prompt:`, not "
                f"{_yaml_kind(task)} ({task!r})"
            )
        task["id"] = f"task-{index:03d}"
    return EvalSpec.model_validate(raw, context={"spec_dir": path.parent})


def _yaml_kind(value: object) -> str:
    return _YAML_KINDS.get(
        type(value), "a list" if isinstance(value, list) else "a mapping"
    )


def spec_name(path: Path) -> str:
    return path.stem.removesuffix(".eval")


def is_usable_spec_name(name: str) -> bool:
    return name not in ("", ".", "..") and not any(sep in name for sep in "/\\")
