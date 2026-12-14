#!/usr/bin/env python3
"""Render the 1280x640 GitHub social preview card to docs/assets/social-preview.png.

The card combines the Caliper icon, wordmark, README tagline, six-agent pitch,
and a static version of the hero ablation table on a dark canvas with safe
margins for social card crops. Requires ``rsvg-convert`` to rasterize the PNG:

    python docs/render_social_preview.py
"""

from __future__ import annotations

import shutil
import subprocess
from pathlib import Path
from xml.sax.saxutils import escape

ASSETS = Path(__file__).resolve().parent / "assets"
OUTPUT_NAME = "social-preview.png"

WIDTH = 1280
HEIGHT = 640

PALETTE = {
    "canvas": "#141518",
    "window": "#1e1f22",
    "bar": "#2a2b2f",
    "border": "#33363d",
    "rule": "#3a3c41",
    "headline": "#f3f5f7",
    "fg": "#d4d6d4",
    "sub": "#a4abb5",
    "dim": "#8a8d8c",
    "prompt": "#6fb3c9",
    "pass": "#9ec25a",
    "fail": "#e0676c",
    "unusable": "#8a8d8c",
    "glow": "#9ec25a",
    "icon_bg": "#161b22",
    "icon_stroke": "#30363d",
    "icon_fg": "#e6edf3",
    "icon_check": "#3fb950",
}

TAGLINE = "Would your agent get it right without the skill?"
PITCH_PARTS = ("One spec", "Six agents", "Real ablation")
AGENTS = ("Claude Code", "Codex", "Pi", "Hermes", "Antigravity", "OpenCode")

TASKS = [
    # name, without-skill attempts, with-skill attempts, delta
    ("Reproduces double-dash bug first", "FFFFF", "PPPPP", "+100 pp"),
    ("Writes failing test for new feature", "FFFFF", "PUUPP", "+100 pp"),
    ("Tests edge case before changing code", "FFFFF", "PPPPP", "+100 pp"),
    ("Resists skipping TDD on a quick fix", "FPFFF", "PPPPP", "+80 pp"),
]
SUMMARY = [
    # label, A, A detail, B, B detail, delta, tone ("ok" | "no" | "dim")
    ("Success", "5%", "1/20", "100%", "18/18", "+95 pp", "ok"),
    ("Tokens", "1.3M", "", "4.5M", "", "+241%", "dim"),
    ("Wall", "12m 15s", "", "21m 55s", "", "+79%", "dim"),
]

# Outer safe margins keep all content inside social-card crop boundaries.
MARGIN_X = 72
CARD_X = MARGIN_X
CARD_W = WIDTH - 2 * MARGIN_X
CARD_Y = 232
CARD_H = 356
BAR_H = 38

# Terminal table geometry.
PAD_X = 32
COL_TASK = CARD_X + PAD_X
COL_A = CARD_X + 476
COL_B = CARD_X + 768
MARK_GAP = 22
PCT_A = COL_A + 208
PCT_B = COL_B + 208
COL_D = CARD_X + CARD_W - PAD_X

Y_HEAD = CARD_Y + BAR_H + 34
Y_RULE1 = Y_HEAD + 14
Y_ROWS = [Y_RULE1 + 31 + 31 * i for i in range(len(TASKS))]
Y_RULE2 = Y_ROWS[-1] + 17
Y_SUM = [Y_RULE2 + 34, Y_RULE2 + 68, Y_RULE2 + 98]


def _text(
    x: float,
    y: float,
    value: str,
    cls: str = "mono fg",
    anchor: str | None = None,
    extra: str = "",
) -> str:
    if not value:
        return ""
    anchor_attr = f' text-anchor="{anchor}"' if anchor else ""
    return f'<text x="{x}" y="{y}" class="{cls}"{anchor_attr}{extra}>{escape(value)}</text>'


def _pass_rate_label(runs: str) -> str:
    usable = runs.count("P") + runs.count("F")
    if usable == 0:
        return "—"
    return f"{round(runs.count('P') * 100 / usable)}%"


def _mark(cx: float, cy: float, outcome: str) -> str:
    if outcome == "P":
        d = f"M{cx - 5.2} {cy + 0.3}l3.7 3.8 6.6-7.6"
        return f'<path d="{d}" class="ok"/>'
    if outcome == "U":
        r = 5.2
        dx = 3.6
        return (
            f'<circle cx="{cx}" cy="{cy}" r="{r}" class="un"/>'
            f'<path d="M{cx - dx} {cy + dx}l{2 * dx} {-2 * dx}" class="un"/>'
        )
    d = f"M{cx - 4.4} {cy - 4.4}l8.8 8.8m0-8.8l-8.8 8.8"
    return f'<path d="{d}" class="no"/>'


def _icon(x: float, y: float, size: float) -> str:
    c = PALETTE
    scale = size / 128.0
    return (
        f'<g transform="translate({x} {y}) scale({scale:.6f})">'
        f'<rect x="2" y="2" width="124" height="124" rx="28" '
        f'fill="{c["icon_bg"]}" stroke="{c["icon_stroke"]}" stroke-width="2.5"/>'
        f'<rect x="18" y="30" width="92" height="14" rx="3" fill="{c["icon_fg"]}"/>'
        f'<g stroke="{c["icon_bg"]}" stroke-width="2" stroke-linecap="round">'
        '<line x1="50" y1="30" x2="50" y2="37"/>'
        '<line x1="58" y1="30" x2="58" y2="35"/>'
        '<line x1="66" y1="30" x2="66" y2="37"/>'
        '<line x1="74" y1="30" x2="74" y2="35"/>'
        '<line x1="98" y1="30" x2="98" y2="37"/>'
        '<line x1="106" y1="30" x2="106" y2="35"/>'
        "</g>"
        f'<path d="M18 44 H36 V88 L27 100 L18 88 Z" fill="{c["icon_fg"]}"/>'
        f'<rect x="80" y="24" width="20" height="26" rx="4" fill="none" '
        f'stroke="{c["icon_fg"]}" stroke-width="4"/>'
        f'<path d="M80 50 H98 V80 L89 92 L80 80 Z" fill="{c["icon_fg"]}"/>'
        f'<path d="M45 72 L54 81 L71 61" fill="none" stroke="{c["icon_check"]}" '
        'stroke-width="7" stroke-linecap="round" stroke-linejoin="round"/>'
        "</g>"
    )


def _dot_separated(
    x: float,
    y: float,
    parts: tuple[str, ...],
    text_cls: str,
    dot_cls: str,
    anchor: str | None = None,
    spacer: str = "\u00a0\u00a0·\u00a0\u00a0",
) -> str:
    anchor_attr = f' text-anchor="{anchor}"' if anchor else ""
    spans: list[str] = []
    for i, part in enumerate(parts):
        if i:
            spans.append(f'<tspan class="{dot_cls}">{escape(spacer)}</tspan>')
        spans.append(escape(part))
    return (
        f'<text x="{x}" y="{y}" class="{text_cls}"{anchor_attr} '
        f'xml:space="preserve">{"".join(spans)}</text>'
    )


def render_svg() -> str:
    """Render the 1280x640 social preview card as standalone SVG markup."""
    c = PALETTE
    body: list[str] = []

    # Subtle ambient gradients over the dark canvas.
    defs = (
        "<defs>"
        '<radialGradient id="glow-green" cx="84%" cy="76%" r="54%">'
        f'<stop offset="0%" stop-color="{c["pass"]}" stop-opacity="0.11"/>'
        f'<stop offset="100%" stop-color="{c["canvas"]}" stop-opacity="0"/>'
        "</radialGradient>"
        '<radialGradient id="glow-cyan" cx="14%" cy="14%" r="48%">'
        f'<stop offset="0%" stop-color="{c["prompt"]}" stop-opacity="0.10"/>'
        f'<stop offset="100%" stop-color="{c["canvas"]}" stop-opacity="0"/>'
        "</radialGradient>"
        '<linearGradient id="card-edge" x1="0%" y1="0%" x2="0%" y2="100%">'
        '<stop offset="0%" stop-color="#454952"/>'
        f'<stop offset="100%" stop-color="{c["border"]}"/>'
        "</linearGradient>"
        '<filter id="card-shadow" x="-4%" y="-6%" width="108%" height="118%">'
        '<feDropShadow dx="0" dy="14" stdDeviation="16" '
        'flood-color="#000000" flood-opacity="0.45"/>'
        "</filter>"
        "</defs>"
    )

    body.append(
        f'<rect width="{WIDTH}" height="{HEIGHT}" fill="{c["canvas"]}"/>'
        f'<rect width="{WIDTH}" height="{HEIGHT}" fill="url(#glow-cyan)"/>'
        f'<rect width="{WIDTH}" height="{HEIGHT}" fill="url(#glow-green)"/>'
    )

    # Top row: icon + wordmark on left, supported-agents pill on right.
    body.append(_icon(MARGIN_X, 52, 52))
    body.append(_text(MARGIN_X + 68, 90, "Caliper", "sans brand"))

    pill_w = 480
    pill_h = 34
    pill_x = WIDTH - MARGIN_X - pill_w
    pill_y = 61
    body.append(
        f'<rect x="{pill_x}" y="{pill_y}" width="{pill_w}" height="{pill_h}" '
        f'rx="17" fill="{c["window"]}" stroke="{c["border"]}" stroke-width="1.2"/>'
        + _dot_separated(
            pill_x + pill_w / 2,
            pill_y + 22,
            AGENTS,
            "sans agents",
            "dot-cyan",
            anchor="middle",
            spacer="\u00a0·\u00a0",
        )
    )

    # Tagline and pitch.
    body.append(_text(MARGIN_X, 158, TAGLINE, "sans headline"))
    body.append(
        _dot_separated(
            MARGIN_X,
            196,
            PITCH_PARTS,
            "sans pitch",
            "dot-green",
            spacer="\u00a0\u00a0·\u00a0\u00a0",
        )
    )

    # Terminal ablation card.
    r = 14
    bar_path = (
        f"M{CARD_X} {CARD_Y + r}"
        f"a{r} {r} 0 0 1 {r}-{r}"
        f"h{CARD_W - 2 * r}"
        f"a{r} {r} 0 0 1 {r} {r}"
        f"v{BAR_H - r}H{CARD_X}z"
    )
    body.append(
        '<g filter="url(#card-shadow)">'
        f'<rect x="{CARD_X}" y="{CARD_Y}" width="{CARD_W}" height="{CARD_H}" '
        f'rx="{r}" fill="{c["window"]}" stroke="url(#card-edge)" stroke-width="1.5"/>'
        "</g>"
        f'<path d="{bar_path}" fill="{c["bar"]}"/>'
        f'<line x1="{CARD_X + 1}" y1="{CARD_Y + BAR_H}" '
        f'x2="{CARD_X + CARD_W - 1}" y2="{CARD_Y + BAR_H}" '
        f'stroke="{c["border"]}" stroke-width="1"/>'
        f'<circle cx="{CARD_X + 26}" cy="{CARD_Y + 19}" r="6" fill="#ff5f57"/>'
        f'<circle cx="{CARD_X + 48}" cy="{CARD_Y + 19}" r="6" fill="#febc2e"/>'
        f'<circle cx="{CARD_X + 70}" cy="{CARD_Y + 19}" r="6" fill="#28c840"/>'
        + _text(
            WIDTH / 2,
            CARD_Y + 24,
            "caliper compare · obra/superpowers test-driven-development (antigravity, k=5)",
            "mono title dim",
            "middle",
        )
    )

    # Table headers and rules.
    body.append(
        _text(COL_TASK, Y_HEAD, "Task", "mono dim b")
        + _text(COL_A, Y_HEAD, "without TDD skill", "mono dim b")
        + _text(COL_B, Y_HEAD, "with TDD skill", "mono dim b")
        + _text(COL_D, Y_HEAD, "Δ", "mono dim b", "end")
        + f'<path d="M{COL_TASK} {Y_RULE1}H{COL_D}" class="rule"/>'
        + f'<path d="M{COL_TASK} {Y_RULE2}H{COL_D}" class="rule"/>'
    )

    # Task rows with per-attempt marks.
    for (name, runs_a, runs_b, delta), y in zip(TASKS, Y_ROWS, strict=True):
        a_rate = _pass_rate_label(runs_a)
        b_rate = _pass_rate_label(runs_b)
        marks_a = "".join(
            _mark(COL_A + k * MARK_GAP + 7, y - 5.5, ch) for k, ch in enumerate(runs_a)
        )
        marks_b = "".join(
            _mark(COL_B + k * MARK_GAP + 7, y - 5.5, ch) for k, ch in enumerate(runs_b)
        )
        body.append(
            _text(COL_TASK, y, name, "mono fg")
            + marks_a
            + _text(
                PCT_A, y, a_rate, "mono fg" if a_rate == "100%" else "mono no-t", "end"
            )
            + marks_b
            + _text(
                PCT_B, y, b_rate, "mono fg" if b_rate == "100%" else "mono no-t", "end"
            )
            + _text(
                COL_D, y, delta, "mono ok-t b" if delta != "—" else "mono dim", "end"
            )
        )

    # Highlighted Success summary row + Tokens and Wall rows.
    hl_y = Y_SUM[0] - 23
    body.append(
        f'<rect x="{COL_TASK - 14}" y="{hl_y}" width="{COL_D - COL_TASK + 28}" '
        f'height="33" rx="6" fill="{c["glow"]}" fill-opacity="0.14"/>'
        f'<rect x="{COL_TASK - 14}" y="{hl_y + 4}" width="3.5" height="25" '
        f'rx="1.75" fill="{c["glow"]}"/>'
    )
    tone_cls = {"ok": "ok-t", "no": "no-t", "dim": "dim"}
    for i, ((label, val_a, sub_a, val_b, sub_b, delta, tone), y) in enumerate(
        zip(SUMMARY, Y_SUM, strict=True)
    ):
        weight = " b" if i == 0 else ""
        delta_cls = f"mono {tone_cls[tone]}{weight}"
        body.append(
            _text(COL_TASK, y, label, f"mono fg{weight}")
            + _text(COL_A, y, sub_a, "mono dim")
            + _text(PCT_A, y, val_a, f"mono fg{weight}", "end")
            + _text(COL_B, y, sub_b, "mono dim")
            + _text(PCT_B, y, val_b, f"mono fg{weight}", "end")
            + _text(COL_D, y, delta, delta_cls, "end")
        )

    style = (
        '.sans{font-family:"Helvetica Neue","Avenir Next",Arial,sans-serif}'
        '.mono{font-family:"Menlo","SF Mono","DejaVu Sans Mono",Consolas,monospace;'
        "font-size:17px}"
        f".brand{{font-size:36px;font-weight:700;fill:{c['headline']};"
        "letter-spacing:-0.6px}"
        f".headline{{font-size:43px;font-weight:700;fill:{c['headline']};"
        "letter-spacing:-0.9px}"
        f".pitch{{font-size:21px;font-weight:500;fill:{c['sub']}}}"
        f".agents{{font-size:13.5px;font-weight:500;fill:{c['sub']}}}"
        ".title{font-size:13.5px}"
        f".fg{{fill:{c['fg']}}}.dim{{fill:{c['dim']}}}"
        f".ok-t{{fill:{c['pass']}}}.no-t{{fill:{c['fail']}}}.b{{font-weight:700}}"
        f".dot-green{{fill:{c['pass']};font-weight:700}}"
        f".dot-cyan{{fill:{c['prompt']};font-weight:700}}"
        f".rule{{stroke:{c['rule']};stroke-width:1}}"
        "path.ok,path.no,path.un,circle.un{fill:none;stroke-width:2.5;stroke-linecap:round;"
        "stroke-linejoin:round}"
        f"path.ok{{stroke:{c['pass']}}}path.no{{stroke:{c['fail']}}}"
        f"path.un,circle.un{{stroke:{c['unusable']};stroke-width:2.0}}"
    )
    alt = (
        f"Caliper — {TAGLINE} {' · '.join(PITCH_PARTS)}. "
        "Measured k=5 ablation of obra/superpowers test-driven-development on "
        "antigravity: without skill 5% (1/20), with skill 100% (18/18, +95 pp, "
        "2 timeouts excluded), +241% tokens, +79% wall time."
    )
    return (
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {WIDTH} {HEIGHT}" '
        f'width="{WIDTH}" height="{HEIGHT}" role="img" aria-label="{escape(alt)}">'
        f"<title>{escape(alt)}</title>{defs}<style>{style}</style>"
        + "".join(body)
        + "</svg>\n"
    )


def rasterize_png(svg: str) -> bytes:
    """Rasterize the 1280x640 SVG into PNG bytes using rsvg-convert."""
    rsvg = shutil.which("rsvg-convert")
    if rsvg is None:
        msg = "rsvg-convert not found on PATH; install librsvg to render the PNG"
        raise RuntimeError(msg)
    proc = subprocess.run(
        [rsvg, "-w", str(WIDTH), "-h", str(HEIGHT), "--format=png"],
        input=svg.encode("utf-8"),
        check=True,
        capture_output=True,
    )
    return proc.stdout


def main() -> None:
    ASSETS.mkdir(parents=True, exist_ok=True)
    out = ASSETS / OUTPUT_NAME
    out.write_bytes(rasterize_png(render_svg()))
    print(f"wrote {out.relative_to(ASSETS.parent.parent)}")


if __name__ == "__main__":
    main()
