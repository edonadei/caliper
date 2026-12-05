"""Opt-out controls. These commands never emit telemetry themselves."""

import typer

from caliper import telemetry
from caliper.commands.diagnosis import CannotRun, fail

_HELP = "Control anonymous CLI usage metrics (on by default; opt out here)."
app = typer.Typer(help=_HELP, no_args_is_help=True)


@app.command()
def status() -> None:
    """Show the saved preference, environment overrides, and delivery status."""
    pref, target = telemetry.preference(), telemetry.destination()
    saved = {None: "none yet", True: "enabled", False: "disabled"}[pref]
    typer.echo(f"Saved preference: {saved}")
    if telemetry.forced_off():
        msg = "Collection disabled by CALIPER_TELEMETRY_DISABLED or DO_NOT_TRACK."
    elif pref is False:
        msg = "Collection disabled. Re-enable with: caliper telemetry enable"
    elif pref is None:
        ci = "Collection disabled in CI unless enabled explicitly."
        nxt = "Collection starts after the next command, which shows a one-time notice. Opt out with: caliper telemetry disable"
        msg = ci if telemetry.in_ci() else nxt
    elif target is None:
        msg = "Collection inactive: no valid PostHog project is configured."
    else:
        msg = f"Collection enabled. Destination: https://{target[0]}"
    typer.echo(msg)


def _set(enabled: bool, msg: str) -> None:
    try:
        telemetry.set_enabled(enabled)
    except (OSError, RuntimeError):
        err = "Cannot save telemetry preference in Caliper's config directory. Set CALIPER_TELEMETRY_DISABLED=1 or DO_NOT_TRACK=1 to disable collection."
        fail(CannotRun(err))
    typer.echo(msg)


@app.command()
def enable() -> None:
    """Share command, version, OS, backend, outcome and duration buckets."""
    msg = "Enabled anonymous CLI usage metrics sent to PostHog.\nOnly command, Caliper version, OS family, backend, outcome and duration bucket are sent.\nNo prompts, outputs, paths, arguments, error text or installation ID are sent."
    _set(True, msg)
    status()


@app.command()
def disable() -> None:
    """Opt out. No telemetry requests are made while disabled."""
    _set(False, "Telemetry disabled.")
