from pathlib import Path

import typer
from pydantic import ValidationError
from rich.panel import Panel

from caliper import skills as skill_ops
from caliper.commands.diagnosis import BadInput, console, fail, fail_on
from caliper.schema.spec import UnreadableSpec, load_spec, spec_name
from caliper.skillfetch import SkillFetcher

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
                f"  {sep.join(map(str, e['loc']))}  {e['msg']}" for e in exc.errors()
            ]
            fail(BadInput("\n".join(lines), title="Validation failed"))
    # Offline by design: warm caches resolve, uncached git sources are skipped (docs/adr/0016).
    fetcher, base = SkillFetcher(offline=True), spec_file.parent
    forbid = spec.sandbox.forbidden_files
    try:
        refs = skill_ops.resolve_skills(
            list(spec.skills), base, fetcher=fetcher, forbidden_files=forbid
        )
        skill_ops.validate_activates(spec.tasks, refs, closed=not fetcher.unresolved)
    except skill_ops.SkillResolutionError as exc:
        fail(BadInput(str(exc), title="Validation failed"))
    named = ", ".join(r.name for r in refs)
    if n := len(fetcher.unresolved):
        uncached = f"[dim]{n} git source{'' if n == 1 else 's'} not cached[/dim]"
        skills = f"{named}, {uncached}" if named else uncached
    else:
        skills = named or "(bare agent — no skills)"
    notes: list[str] = []
    if fetcher.unresolved and any(t.activates for t in spec.tasks):
        msg = "activates: names not checked — a git source is uncached, so the\n           neighbourhood is not fully known here. `caliper run` checks them."
        notes.append(msg)
    elif not fetcher.unresolved:
        planted = {
            t.name: h for t in spec.tasks if (h := t.planted_history(base)) is not None
        }
        notes.extend(skill_ops.undeclared_slash_commands(planted, refs))
    caveat = "".join(f"\n  [yellow]note[/yellow]     [dim]{n}[/dim]" for n in notes)
    req = {
        True: "\n  [yellow]user[/yellow]     [dim]loads the runner's own customizations (user_customizations: true)[/dim]",
        False: "\n  user     [dim]isolated from the runner's own customizations (user_customizations: false)[/dim]",
    }.get(spec.user_customizations, "")
    asserted = sum(1 for t in spec.tasks if t.activates is not None)
    body = f"[bold]{spec_name(spec_file)}[/bold]\n  skills   [cyan]{skills}[/cyan]\n  tasks    [cyan]{len(spec.tasks)}[/cyan] [dim]({asserted} asserting activates:)[/dim]\n  engine   [dim]chosen at run time (--model / --judge-model)[/dim]{req}{caveat}"
    title = f"[bold green]{CHECK} Spec is valid[/bold green]"
    console.print(Panel(body, title=title, border_style="green"))
