from pathlib import Path

import typer
from pydantic import ValidationError
from rich.console import Console
from rich.panel import Panel

from caliper import skills as skill_ops
from caliper.commands.diagnosis import BadInput, fail, fail_on
from caliper.schema.spec import UnreadableSpec, load_spec, spec_name
from caliper.skillfetch import SkillFetcher

console = Console()
_UTF8 = "utf" in (getattr(console.file, "encoding", None) or "").lower()
CHECK, ARROW = ("✓", "→") if _UTF8 else ("OK", "->")


def validate_cmd(
    spec_file: Path = typer.Argument(..., help="Path to .eval.yaml spec file"),
) -> None:
    if not spec_file.exists():
        fail(BadInput(f"File not found: {spec_file}"))
    with fail_on(UnreadableSpec):
        try:
            spec = load_spec(spec_file)
        except ValidationError as exc:
            sep = f" {ARROW} "
            lines = [
                f"  {sep.join(map(str, err['loc']))}  {err['msg']}"
                for err in exc.errors()
            ]
            fail(BadInput("\n".join(lines), title="Validation failed"))

    # Offline by design: warm caches resolve, uncached git sources are skipped (docs/adr/0016).
    fetcher = SkillFetcher(offline=True)
    try:
        refs = skill_ops.resolve_skills(
            list(spec.skills),
            spec_file.parent,
            fetcher=fetcher,
            forbidden_files=spec.sandbox.forbidden_files,
        )
        skill_ops.validate_activates(spec.tasks, refs, closed=not fetcher.unresolved)
    except skill_ops.SkillResolutionError as exc:
        fail(BadInput(str(exc), title="Validation failed"))

    named = ", ".join(ref.name for ref in refs)
    if unresolved := len(fetcher.unresolved):
        suffix = "" if unresolved == 1 else "s"
        uncached = f"[dim]{unresolved} git source{suffix} not cached[/dim]"
        skills = f"{named}, {uncached}" if named else uncached
    else:
        skills = named or "(bare agent — no skills)"

    notes: list[str] = []
    if fetcher.unresolved and any(task.activates for task in spec.tasks):
        notes.append(
            "activates: names not checked — a git source is uncached, so the\n"
            "           neighbourhood is not fully known here. `caliper run` checks them."
        )
    elif not fetcher.unresolved:
        planted = {
            task.name: turns
            for task in spec.tasks
            if (turns := task.planted_history(spec_file.parent)) is not None
        }
        notes.extend(skill_ops.undeclared_slash_commands(planted, refs))
    caveat = "".join(
        f"\n  [yellow]note[/yellow]     [dim]{note}[/dim]" for note in notes
    )

    custom = spec.user_customizations
    if custom is True:
        req = "\n  [yellow]user[/yellow]     [dim]loads the runner's own customizations (user_customizations: true)[/dim]"
    elif custom is False:
        req = "\n  user     [dim]isolated from the runner's own customizations (user_customizations: false)[/dim]"
    else:
        req = ""
    asserted = sum(1 for task in spec.tasks if task.activates is not None)
    body = (
        f"[bold]{spec_name(spec_file)}[/bold]\n"
        f"  skills   [cyan]{skills}[/cyan]\n"
        f"  tasks    [cyan]{len(spec.tasks)}[/cyan] [dim]({asserted} asserting activates:)[/dim]\n"
        f"  engine   [dim]chosen at run time (--model / --judge-model)[/dim]{req}{caveat}"
    )
    title = f"[bold green]{CHECK} Spec is valid[/bold green]"
    console.print(Panel(body, title=title, border_style="green"))
