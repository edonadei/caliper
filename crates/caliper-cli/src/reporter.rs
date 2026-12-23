//! Terminal rendering for `caliper run`, `caliper report`, and `caliper compare` (docs/adr/0014).

use std::collections::{BTreeSet, HashMap};
use std::io::{self, IsTerminal};
use std::time::Duration;

use caliper_core::{
    EffortSource, McpUsage, ObservedActivation, Outcome, OutcomeCounts, PooledCount, RunComparison,
    RunMeta, RunResults, SkillActivationStats, TaskResult, ToolUsage, UsageTotals,
};
use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget, ProgressStyle};
use owo_colors::OwoColorize;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

// ---------------------------------------------------------------------------
// Exported glyphs & constants
// ---------------------------------------------------------------------------

/// Default UTF-8 glyph for passing attempts.
pub const PASS_GLYPH: &str = "✓";
/// Default UTF-8 glyph for failed attempts.
pub const FAIL_GLYPH: &str = "✗";
/// Default UTF-8 glyph for unusable attempts (timeout, infra_error, judge_error) and hook markers.
pub const UNUSABLE_GLYPH: &str = "⊘";
/// Default UTF-8 glyph for skipped / pending attempts.
pub const SKIPPED_GLYPH: &str = "·";
/// Default UTF-8 glyph for pending attempts.
pub const PENDING_GLYPH: &str = "·";
/// Default UTF-8 glyph for warnings and cheats.
pub const WARN_GLYPH: &str = "⚠";
/// Default UTF-8 glyph for missing values / em-dash rules.
pub const RULE_GLYPH: &str = "—";
/// Default UTF-8 glyph for middle-dot separators.
pub const SEP_GLYPH: &str = "·";
/// Default UTF-8 glyph for arrows (`A → B`).
pub const TO_GLYPH: &str = "→";
/// Default UTF-8 glyph for regression markers.
pub const DOWN_GLYPH: &str = "▼";
/// Default UTF-8 glyph for delta column headers.
pub const DELTA_GLYPH: &str = "Δ";

/// Threshold between per-attempt mark strips (`k <= 5`) and compact tallies (`k > 5`).
pub const STRIP_MAX: usize = 5;
/// Right-justification width for score percentages in rate cells.
pub const RATE_W: usize = 6;
/// Character ceiling before truncating attempt outputs and hook failure outputs to their tail.
pub const OUTPUT_TRUNCATE_AT: usize = 500;

/// Glyph set supporting UTF-8 terminals and ASCII fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Glyphs {
    pub sep: &'static str,
    pub rule: &'static str,
    pub warn: &'static str,
    pub check: &'static str,
    pub cross: &'static str,
    pub to: &'static str,
    pub unusable: &'static str,
    pub pending: &'static str,
    pub down: &'static str,
    pub delta: &'static str,
    pub unicode: bool,
}

impl Glyphs {
    pub const UNICODE: Self = Self {
        sep: SEP_GLYPH,
        rule: RULE_GLYPH,
        warn: WARN_GLYPH,
        check: PASS_GLYPH,
        cross: FAIL_GLYPH,
        to: TO_GLYPH,
        unusable: UNUSABLE_GLYPH,
        pending: PENDING_GLYPH,
        down: DOWN_GLYPH,
        delta: DELTA_GLYPH,
        unicode: true,
    };

    pub const ASCII: Self = Self {
        sep: "-",
        rule: "-",
        warn: "!",
        check: "+",
        cross: "x",
        to: "->",
        unusable: "o",
        pending: ".",
        down: "v",
        delta: "delta",
        unicode: false,
    };

    pub const fn for_unicode(unicode: bool) -> Self {
        if unicode {
            Self::UNICODE
        } else {
            Self::ASCII
        }
    }
}

/// Detect whether stdout should use ANSI colors, honoring `NO_COLOR`, `FORCE_COLOR`, and TTY.
pub fn should_use_color() -> bool {
    if std::env::var("NO_COLOR").is_ok_and(|v| !v.is_empty()) {
        return false;
    }
    if std::env::var("CLICOLOR_FORCE").is_ok_and(|v| !v.is_empty() && v != "0")
        || std::env::var("FORCE_COLOR").is_ok_and(|v| !v.is_empty() && v != "0")
    {
        return true;
    }
    if std::env::var("CLICOLOR").is_ok_and(|v| v == "0") {
        return false;
    }
    io::stdout().is_terminal()
}

/// Detect whether the active locale supports UTF-8 glyphs.
pub fn detect_unicode() -> bool {
    for key in ["LC_ALL", "LC_CTYPE", "LANG"] {
        if let Ok(val) = std::env::var(key) {
            if val.is_empty() {
                continue;
            }
            let lower = val.to_ascii_lowercase();
            if lower.contains("utf") {
                return true;
            }
            if lower == "c" || lower == "posix" {
                return false;
            }
        }
    }
    true
}

/// Configuration governing color, glyph fallback, and panel wrapping width.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderOptions {
    pub color: bool,
    pub unicode: bool,
    pub width: usize,
}

impl RenderOptions {
    pub fn plain() -> Self {
        Self {
            color: false,
            unicode: true,
            width: 120,
        }
    }

    pub fn auto() -> Self {
        Self {
            color: should_use_color(),
            unicode: detect_unicode(),
            width: 120,
        }
    }

    pub fn with_color(color: bool) -> Self {
        Self {
            color,
            unicode: true,
            width: 120,
        }
    }

    pub const fn glyphs(&self) -> Glyphs {
        Glyphs::for_unicode(self.unicode)
    }
}

impl Default for RenderOptions {
    fn default() -> Self {
        Self::auto()
    }
}

// ---------------------------------------------------------------------------
// StyledText & rendering primitives
// ---------------------------------------------------------------------------

/// Visual style applied to a span of terminal text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Style {
    #[default]
    Default,
    Dim,
    Bold,
    Green,
    DimGreen,
    BoldGreen,
    Red,
    BoldRed,
    Yellow,
    BoldYellow,
    Cyan,
    BoldCyan,
    DimStrike,
    BrightBlack,
    Badge,
}

impl Style {
    pub fn apply(self, text: &str, color: bool) -> String {
        if !color || text.is_empty() || matches!(self, Self::Default) {
            return text.to_string();
        }
        match self {
            Self::Default => text.to_string(),
            Self::Dim => format!("{}", text.dimmed()),
            Self::Bold => format!("{}", text.bold()),
            Self::Green => format!("{}", text.green()),
            Self::DimGreen => format!("{}", text.green().dimmed()),
            Self::BoldGreen => format!("{}", text.green().bold()),
            Self::Red => format!("{}", text.red()),
            Self::BoldRed => format!("{}", text.red().bold()),
            Self::Yellow => format!("{}", text.yellow()),
            Self::BoldYellow => format!("{}", text.yellow().bold()),
            Self::Cyan => format!("{}", text.cyan()),
            Self::BoldCyan => format!("{}", text.cyan().bold()),
            Self::DimStrike => format!("{}", text.dimmed().strikethrough()),
            Self::BrightBlack => format!("{}", text.bright_black()),
            Self::Badge => format!("{}", text.black().on_cyan().bold()),
        }
    }
}

/// One contiguous slice of styled text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub text: String,
    pub style: Style,
}

/// Multi-span terminal text supporting plain extraction, display-width measurement, and ANSI rendering.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StyledText {
    spans: Vec<Span>,
}

impl StyledText {
    pub fn empty() -> Self {
        Self { spans: Vec::new() }
    }

    pub fn plain(text: impl Into<String>) -> Self {
        Self::styled(text, Style::Default)
    }

    pub fn styled(text: impl Into<String>, style: Style) -> Self {
        let s = text.into();
        if s.is_empty() {
            Self::empty()
        } else {
            Self {
                spans: vec![Span { text: s, style }],
            }
        }
    }

    pub fn push(&mut self, text: impl Into<String>, style: Style) -> &mut Self {
        let s = text.into();
        if !s.is_empty() {
            self.spans.push(Span { text: s, style });
        }
        self
    }

    pub fn append(&mut self, other: StyledText) -> &mut Self {
        self.spans.extend(other.spans);
        self
    }

    pub fn is_empty(&self) -> bool {
        self.spans.iter().all(|s| s.text.is_empty())
    }

    pub fn spans(&self) -> &[Span] {
        &self.spans
    }

    pub fn plain_text(&self) -> String {
        let mut out = String::new();
        for span in &self.spans {
            out.push_str(&span.text);
        }
        out
    }

    pub fn width(&self) -> usize {
        self.spans
            .iter()
            .map(|s| UnicodeWidthStr::width(s.text.as_str()))
            .sum()
    }

    pub fn render(&self, color: bool) -> String {
        let mut out = String::new();
        for span in &self.spans {
            out.push_str(&span.style.apply(&span.text, color));
        }
        out
    }

    /// Return a copy whose spans all carry `style` (matching Rich's `Text.stylize`).
    pub fn with_override_style(&self, style: Style) -> Self {
        Self {
            spans: self
                .spans
                .iter()
                .map(|s| Span {
                    text: s.text.clone(),
                    style,
                })
                .collect(),
        }
    }

    /// Return a copy applying `fallback` only to spans with `Style::Default`.
    pub fn with_default_style(&self, fallback: Style) -> Self {
        Self {
            spans: self
                .spans
                .iter()
                .map(|s| Span {
                    text: s.text.clone(),
                    style: if s.style == Style::Default {
                        fallback
                    } else {
                        s.style
                    },
                })
                .collect(),
        }
    }

    /// Split styled text on `\n`, preserving per-span styles across lines.
    pub fn split_lines(&self) -> Vec<StyledText> {
        let mut lines = vec![StyledText::empty()];
        for span in &self.spans {
            let mut first = true;
            for part in span.text.split('\n') {
                if !first {
                    lines.push(StyledText::empty());
                }
                first = false;
                if !part.is_empty() {
                    lines.last_mut().unwrap().push(part, span.style);
                }
            }
        }
        lines
    }

    /// Fold styled text into visual lines of at most `max_width` display columns, never dropping chars.
    pub fn fold(&self, max_width: usize) -> Vec<StyledText> {
        let limit = max_width.max(1);
        let mut result = Vec::new();
        for logical in self.split_lines() {
            if logical.width() <= limit {
                result.push(logical);
                continue;
            }
            let mut cur = StyledText::empty();
            let mut cur_w = 0usize;
            for span in logical.spans {
                let mut buf = String::new();
                for ch in span.text.chars() {
                    let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
                    if cur_w > 0 && cur_w + cw > limit {
                        if !buf.is_empty() {
                            cur.push(std::mem::take(&mut buf), span.style);
                        }
                        result.push(std::mem::take(&mut cur));
                        cur_w = 0;
                    }
                    buf.push(ch);
                    cur_w += cw;
                }
                if !buf.is_empty() {
                    cur.push(buf, span.style);
                }
            }
            result.push(cur);
        }
        if result.is_empty() {
            result.push(StyledText::empty());
        }
        result
    }
}

impl From<&str> for StyledText {
    fn from(value: &str) -> Self {
        Self::plain(value)
    }
}

impl From<String> for StyledText {
    fn from(value: String) -> Self {
        Self::plain(value)
    }
}

fn join_styled(parts: Vec<StyledText>, sep: &str, empty: &str) -> StyledText {
    if parts.is_empty() {
        return if empty.is_empty() {
            StyledText::empty()
        } else {
            StyledText::styled(empty, Style::Dim)
        };
    }
    let sep_style = if sep == ", " {
        Style::Dim
    } else {
        Style::Default
    };
    let mut out = StyledText::empty();
    for (idx, part) in parts.into_iter().enumerate() {
        if idx > 0 {
            out.push(sep, sep_style);
        }
        out.append(part);
    }
    out
}

fn pad_left(s: &str, width: usize) -> String {
    let w = UnicodeWidthStr::width(s);
    if w >= width {
        s.to_string()
    } else {
        format!("{}{s}", " ".repeat(width - w))
    }
}

fn truncate_display(s: &str, max_width: usize, unicode: bool) -> String {
    let w = UnicodeWidthStr::width(s);
    if w <= max_width {
        return format!("{s}{}", " ".repeat(max_width - w));
    }
    let ellipsis = if unicode { "…" } else { "..." };
    let ell_w = UnicodeWidthStr::width(ellipsis);
    let target = max_width.saturating_sub(ell_w);
    let mut out = String::new();
    let mut cur = 0usize;
    for ch in s.chars() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if cur + cw > target {
            break;
        }
        out.push(ch);
        cur += cw;
    }
    out.push_str(ellipsis);
    cur += ell_w;
    if cur < max_width {
        out.push_str(&" ".repeat(max_width - cur));
    }
    out
}

fn last_n_chars(s: &str, n: usize) -> &str {
    let total = s.chars().count();
    if total <= n {
        return s;
    }
    let skip = total - n;
    match s.char_indices().nth(skip) {
        Some((idx, _)) => &s[idx..],
        None => "",
    }
}

// ---------------------------------------------------------------------------
// Table & Panel renderers (reusable by list / validate / diagnosis commands)
// ---------------------------------------------------------------------------

/// Column alignment in rendered tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Align {
    #[default]
    Left,
    Right,
}

/// Column definition for [`render_box_table`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableColumn {
    pub header: StyledText,
    pub align: Align,
}

impl TableColumn {
    pub fn left(header: impl Into<StyledText>) -> Self {
        Self {
            header: header.into(),
            align: Align::Left,
        }
    }

    pub fn right(header: impl Into<StyledText>) -> Self {
        Self {
            header: header.into(),
            align: Align::Right,
        }
    }
}

#[derive(Clone, Copy)]
struct BoxChars {
    top_left: char,
    top_right: char,
    bottom_left: char,
    bottom_right: char,
    horizontal: char,
    vertical: char,
    top_mid: char,
    mid_left: char,
    mid_mid: char,
    mid_right: char,
    bottom_mid: char,
}

impl BoxChars {
    const ROUNDED: Self = Self {
        top_left: '╭',
        top_right: '╮',
        bottom_left: '╰',
        bottom_right: '╯',
        horizontal: '─',
        vertical: '│',
        top_mid: '┬',
        mid_left: '├',
        mid_mid: '┼',
        mid_right: '┤',
        bottom_mid: '┴',
    };

    const ASCII: Self = Self {
        top_left: '+',
        top_right: '+',
        bottom_left: '+',
        bottom_right: '+',
        horizontal: '-',
        vertical: '|',
        top_mid: '+',
        mid_left: '+',
        mid_mid: '+',
        mid_right: '+',
        bottom_mid: '+',
    };

    const fn for_unicode(unicode: bool) -> Self {
        if unicode {
            Self::ROUNDED
        } else {
            Self::ASCII
        }
    }
}

fn align_cell(line: &StyledText, width: usize, align: Align, color: bool) -> String {
    let w = line.width();
    let pad = width.saturating_sub(w);
    let rendered = line.render(color);
    match align {
        Align::Left => format!("{rendered}{}", " ".repeat(pad)),
        Align::Right => format!("{}{rendered}", " ".repeat(pad)),
    }
}

/// Render a Unicode rounded (or ASCII fallback) box table with optional footer divider.
pub fn render_box_table(
    cols: &[TableColumn],
    rows: &[Vec<StyledText>],
    footer: &[Vec<StyledText>],
    opts: &RenderOptions,
) -> String {
    if cols.is_empty() {
        return String::new();
    }
    let bx = BoxChars::for_unicode(opts.unicode);
    let ncols = cols.len();

    let header_lines: Vec<Vec<StyledText>> = cols
        .iter()
        .map(|c| c.header.with_default_style(Style::BoldCyan).split_lines())
        .collect();
    let max_header_h = header_lines.iter().map(Vec::len).max().unwrap_or(1);

    let mut widths = vec![0usize; ncols];
    for (ci, lines) in header_lines.iter().enumerate() {
        for ln in lines {
            widths[ci] = widths[ci].max(ln.width());
        }
    }
    for row in rows.iter().chain(footer.iter()) {
        for (ci, cell) in row.iter().enumerate().take(ncols) {
            for ln in cell.split_lines() {
                widths[ci] = widths[ci].max(ln.width());
            }
        }
    }

    let h_bar = |left: char, mid: char, right: char| -> String {
        let mut s = String::new();
        s.push(left);
        for (ci, &w) in widths.iter().enumerate() {
            if ci > 0 {
                s.push(mid);
            }
            for _ in 0..(w + 2) {
                s.push(bx.horizontal);
            }
        }
        s.push(right);
        s
    };

    let mut out = Vec::new();
    out.push(h_bar(bx.top_left, bx.top_mid, bx.top_right));

    // Multi-line header support (e.g. "before\nA").
    for line_idx in 0..max_header_h {
        let mut line = String::new();
        line.push(bx.vertical);
        for ci in 0..ncols {
            let cell_lines = &header_lines[ci];
            let pad_top = max_header_h - cell_lines.len();
            let piece = if line_idx >= pad_top {
                &cell_lines[line_idx - pad_top]
            } else {
                &StyledText::empty()
            };
            line.push(' ');
            line.push_str(&align_cell(piece, widths[ci], cols[ci].align, opts.color));
            line.push(' ');
            line.push(bx.vertical);
        }
        out.push(line);
    }

    out.push(h_bar(bx.mid_left, bx.mid_mid, bx.mid_right));

    let push_rows = |out: &mut Vec<String>, batch: &[Vec<StyledText>]| {
        for row in batch {
            let split: Vec<Vec<StyledText>> = (0..ncols)
                .map(|ci| {
                    row.get(ci)
                        .map(StyledText::split_lines)
                        .unwrap_or_else(|| vec![StyledText::empty()])
                })
                .collect();
            let row_h = split.iter().map(Vec::len).max().unwrap_or(1);
            for li in 0..row_h {
                let mut line = String::new();
                line.push(bx.vertical);
                for ci in 0..ncols {
                    let piece = split[ci].get(li).cloned().unwrap_or_default();
                    line.push(' ');
                    line.push_str(&align_cell(&piece, widths[ci], cols[ci].align, opts.color));
                    line.push(' ');
                    line.push(bx.vertical);
                }
                out.push(line);
            }
        }
    };

    push_rows(&mut out, rows);
    if !footer.is_empty() {
        out.push(h_bar(bx.mid_left, bx.mid_mid, bx.mid_right));
        push_rows(&mut out, footer);
    }
    out.push(h_bar(bx.bottom_left, bx.bottom_mid, bx.bottom_right));
    out.join("\n")
}

/// Render a borderless aligned grid (matching `Table.grid(..., padding=(0, gap))` and `box=None`).
pub fn render_borderless_grid(
    headers: Option<&[StyledText]>,
    rows: &[Vec<StyledText>],
    gap: usize,
    opts: &RenderOptions,
) -> String {
    let ncols = headers
        .map(<[StyledText]>::len)
        .unwrap_or_else(|| rows.iter().map(Vec::len).max().unwrap_or(0));
    if ncols == 0 {
        return String::new();
    }
    let mut widths = vec![0usize; ncols];
    if let Some(hdrs) = headers {
        for (ci, cell) in hdrs.iter().enumerate() {
            widths[ci] = widths[ci].max(cell.width());
        }
    }
    for row in rows {
        for (ci, cell) in row.iter().enumerate().take(ncols) {
            for ln in cell.split_lines() {
                widths[ci] = widths[ci].max(ln.width());
            }
        }
    }

    let sep = " ".repeat(gap);
    let mut lines = Vec::new();
    let emit = |lines: &mut Vec<String>, row: &[StyledText]| {
        let mut s = String::new();
        for (ci, &col_w) in widths.iter().enumerate() {
            if ci > 0 {
                s.push_str(&sep);
            }
            let cell = row.get(ci).cloned().unwrap_or_default();
            if ci + 1 == ncols {
                s.push_str(&cell.render(opts.color));
            } else {
                s.push_str(&align_cell(&cell, col_w, Align::Left, opts.color));
            }
        }
        lines.push(s.trim_end().to_string());
    };

    if let Some(hdrs) = headers {
        let styled_hdrs: Vec<StyledText> = hdrs
            .iter()
            .map(|h| h.with_default_style(Style::BoldCyan))
            .collect();
        emit(&mut lines, &styled_hdrs);
    }
    for row in rows {
        emit(&mut lines, row);
    }
    lines.join("\n")
}

/// Render a bordered rounded (or ASCII fallback) panel around pre-laid-out styled lines.
pub fn render_panel_lines(
    body_lines: &[StyledText],
    title: Option<&StyledText>,
    border_style: Style,
    opts: &RenderOptions,
) -> String {
    let bx = BoxChars::for_unicode(opts.unicode);
    let content_w = body_lines.iter().map(StyledText::width).max().unwrap_or(0);
    let title_w = title.map(StyledText::width).unwrap_or(0);
    // Border + 1-space horizontal padding on each side = 4 chars overhead.
    // Top border with title uses `╭─` + title + `─╮` (min 4 chars overhead).
    let target_inner = opts.width.saturating_sub(4);
    let inner_w = content_w.max(title_w.saturating_add(1)).max(target_inner);

    let b = |s: &str| border_style.apply(s, opts.color);
    let mut out = Vec::with_capacity(body_lines.len() + 2);

    // Top border
    if let Some(t) = title {
        let left_cap = format!("{}{}", bx.top_left, bx.horizontal);
        // inner_w + 2 horizontal slots between corners; left_cap uses 1 horizontal after corner.
        let right_dashes = (inner_w + 2).saturating_sub(1 + t.width());
        let right_cap = format!(
            "{}{}",
            bx.horizontal.to_string().repeat(right_dashes),
            bx.top_right
        );
        out.push(format!(
            "{}{}{}",
            b(&left_cap),
            t.render(opts.color),
            b(&right_cap)
        ));
    } else {
        let top = format!(
            "{}{}{}",
            bx.top_left,
            bx.horizontal.to_string().repeat(inner_w + 2),
            bx.top_right
        );
        out.push(b(&top));
    }

    // Body lines with `padding=(0, 1)`
    let vbar = b(&bx.vertical.to_string());
    for line in body_lines {
        let pad = inner_w.saturating_sub(line.width());
        out.push(format!(
            "{vbar} {}{} {vbar}",
            line.render(opts.color),
            " ".repeat(pad)
        ));
    }

    // Bottom border
    let bottom = format!(
        "{}{}{}",
        bx.bottom_left,
        bx.horizontal.to_string().repeat(inner_w + 2),
        bx.bottom_right
    );
    out.push(b(&bottom));
    out.join("\n")
}

/// Render a bordered panel wrapping a single [`StyledText`] body (for validate / diagnosis panels).
pub fn render_panel(
    body: &StyledText,
    title: Option<&StyledText>,
    border_style: Style,
    opts: &RenderOptions,
) -> String {
    let wrap_w = opts.width.saturating_sub(4).max(20);
    let lines = body.fold(wrap_w);
    render_panel_lines(&lines, title, border_style, opts)
}

// ---------------------------------------------------------------------------
// Numeric, score, duration, mark, and output formatters
// ---------------------------------------------------------------------------

/// Format token counts matching Python `_fmt_tokens` (`420`, `1K`, `12K`, `1.5M`).
pub fn fmt_tokens(n: f64) -> String {
    if n >= 1_000_000.0 {
        format!("{:.1}M", n / 1_000_000.0)
    } else if n >= 1_000.0 {
        format!("{:.0}K", n / 1_000.0)
    } else {
        format!("{}", n as i64)
    }
}

/// Format wall durations matching Python `_fmt_duration` (`0s`, `12s`, `3m 8s`, `1h 2m`).
pub fn fmt_duration(seconds: f64) -> String {
    let t = seconds.round_ties_even().max(0.0) as u64;
    if t < 60 {
        format!("{t}s")
    } else if t < 3600 {
        format!("{}m {}s", t / 60, t % 60)
    } else {
        format!("{}h {}m", t / 3600, (t % 3600) / 60)
    }
}

/// Format per-tool durations matching Python `_fmt_tool_duration` (`0.04s`, `2.0s`, `1m 0s`).
pub fn fmt_tool_duration(seconds: f64) -> String {
    if seconds < 0.1 {
        format!("{seconds:.2}s")
    } else if (seconds * 10.0).round_ties_even() / 10.0 >= 60.0 {
        fmt_duration(seconds)
    } else {
        format!("{seconds:.1}s")
    }
}

/// Format a fraction in `0..=1` (or delta in `-1..=1`) as percentage or signed `pp`.
pub fn fmt_score(score: Option<f64>, signed: bool, glyphs: &Glyphs) -> String {
    let Some(val) = score else {
        return glyphs.rule.to_string();
    };
    let p = val * 100.0;
    let decimals = if (p - p.round_ties_even()).abs() < 0.05 {
        0
    } else {
        1
    };
    let suffix = if signed { " pp" } else { "%" };
    match (signed, decimals) {
        (true, 0) => format!("{p:+.0}{suffix}"),
        (true, _) => format!("{p:+.1}{suffix}"),
        (false, 0) => format!("{p:.0}{suffix}"),
        (false, _) => format!("{p:.1}{suffix}"),
    }
}

/// Pluralize a word using Caliper's rule (`n > 1` appends `s`).
pub fn plural(n: usize, word: &str) -> String {
    if n > 1 {
        format!("{n} {word}s")
    } else {
        format!("{n} {word}")
    }
}

/// Format a relative cost delta (green when cheaper, red when costlier; never a regression).
pub fn fmt_relative(
    before: f64,
    after: f64,
    abs_fmt: Option<&dyn Fn(f64) -> String>,
    glyphs: &Glyphs,
) -> StyledText {
    let delta = after - before;
    if delta.abs() < 1e-9 || (before == 0.0 && abs_fmt.is_none()) {
        return StyledText::styled(glyphs.rule, Style::Dim);
    }
    if before == 0.0 {
        if let Some(f) = abs_fmt {
            return StyledText::styled(format!("+{}", f(after)), Style::Red);
        }
    }
    let pct = ((delta / before).abs() * 100.0).round_ties_even() as i64;
    if pct == 0 {
        return StyledText::styled(glyphs.rule, Style::Dim);
    }
    if delta > 0.0 {
        StyledText::styled(format!("+{pct}%"), Style::Red)
    } else {
        StyledText::styled(format!("-{pct}%"), Style::Green)
    }
}

/// Format attempt/hook output: empty -> dim `[no output]`, >500 chars -> dim truncation header + tail.
///
/// Output text is stored verbatim as plain text spans (never parsed as markup).
pub fn format_output(output: &str) -> StyledText {
    if output.trim().is_empty() {
        return StyledText::styled("[no output]", Style::Dim);
    }
    if output.chars().count() > OUTPUT_TRUNCATE_AT {
        let mut t = StyledText::styled(
            format!("[...truncated, showing last {OUTPUT_TRUNCATE_AT} chars]"),
            Style::Dim,
        );
        t.push("\n", Style::Default);
        t.push(last_n_chars(output, OUTPUT_TRUNCATE_AT), Style::Default);
        return t;
    }
    StyledText::plain(output)
}

fn outcome_mark(outcome: Option<Outcome>, glyphs: &Glyphs) -> (&'static str, Style) {
    match outcome {
        Some(Outcome::Pass) => (glyphs.check, Style::Green),
        Some(Outcome::TaskFail) => (glyphs.cross, Style::BoldRed),
        Some(Outcome::Cheat) => (glyphs.warn, Style::BoldYellow),
        Some(Outcome::NotChecked) => (glyphs.rule, Style::Dim),
        Some(Outcome::InfraError | Outcome::Timeout | Outcome::JudgeError) => {
            (glyphs.unusable, Style::Yellow)
        }
        None => (glyphs.pending, Style::Dim),
    }
}

fn activation_outcome(passed: Option<bool>) -> Outcome {
    match passed {
        Some(true) => Outcome::Pass,
        Some(false) => Outcome::TaskFail,
        None => Outcome::NotChecked,
    }
}

/// Format per-attempt outcome marks as a strip (`✓ ✗ ✓`) for `k <= 5` or tallies (`✓9 ✗1`) for `k > 5`.
pub fn fmt_marks(outcomes: &[Option<Outcome>], k: usize, glyphs: &Glyphs) -> StyledText {
    let mut padded: Vec<(&'static str, Style)> =
        outcomes.iter().map(|&o| outcome_mark(o, glyphs)).collect();
    if padded.len() < k {
        padded.resize(k, (glyphs.pending, Style::Dim));
    }
    if k <= STRIP_MAX {
        let cells: Vec<StyledText> = padded
            .into_iter()
            .map(|(glyph, style)| {
                let st = if glyph == glyphs.check {
                    Style::DimGreen
                } else {
                    style
                };
                StyledText::styled(glyph, st)
            })
            .collect();
        return join_styled(cells, " ", "");
    }
    let mut counts: HashMap<&'static str, usize> = HashMap::new();
    let mut styles: HashMap<&'static str, Style> = HashMap::new();
    for (glyph, style) in padded {
        *counts.entry(glyph).or_insert(0) += 1;
        styles.insert(glyph, style);
    }
    let order = [
        glyphs.check,
        glyphs.cross,
        glyphs.warn,
        glyphs.unusable,
        glyphs.rule,
        glyphs.pending,
    ];
    let tallies: Vec<StyledText> = order
        .into_iter()
        .filter_map(|glyph| {
            let cnt = counts.get(glyph)?;
            let st = styles[glyph];
            Some(StyledText::styled(format!("{glyph}{cnt}"), st))
        })
        .collect();
    join_styled(tallies, " ", "")
}

/// Format per-attempt activation marks for a task.
pub fn fmt_activation_marks(task: &TaskResult, k: usize, glyphs: &Glyphs) -> StyledText {
    let outcomes: Vec<Option<Outcome>> = task
        .attempts
        .iter()
        .map(|att| {
            let out = if att.outcome.is_activation_usable() {
                activation_outcome(att.activation_passed)
            } else {
                Outcome::InfraError
            };
            Some(out)
        })
        .collect();
    fmt_marks(&outcomes, k, glyphs)
}

enum CellEvidence {
    None,
    Str(String),
    Styled(StyledText),
}

fn rate_cell(
    score: Option<f64>,
    ev: CellEvidence,
    style: Option<Style>,
    glyphs: &Glyphs,
) -> StyledText {
    let resolved = match style {
        Some(s) => s,
        None => match score {
            None => Style::Default,
            Some(s) if s >= 0.99 => Style::Default,
            Some(0.0) => Style::BoldRed,
            Some(_) => Style::Yellow,
        },
    };
    let st = if resolved == Style::Default && score.is_none() {
        Style::Dim
    } else {
        resolved
    };
    let mut cell = StyledText::styled(pad_left(&fmt_score(score, false, glyphs), RATE_W), st);
    match ev {
        CellEvidence::None => cell,
        CellEvidence::Styled(t) => {
            cell.push("  ", Style::Default);
            cell.append(t);
            cell
        }
        CellEvidence::Str(s) if s.is_empty() => cell,
        CellEvidence::Str(s) => {
            if score.is_none() {
                cell.push(format!("  {s}"), Style::Dim);
            } else {
                cell.push("  ", Style::Default);
                cell.push(s, Style::Dim);
            }
            cell
        }
    }
}

fn overall_rate(
    score: Option<f64>,
    pooled: PooledCount,
    empty: &str,
    style: Style,
    glyphs: &Glyphs,
) -> StyledText {
    let Some(sc) = score else {
        return rate_cell(
            None,
            CellEvidence::Str(empty.to_string()),
            Some(Style::Default),
            glyphs,
        );
    };
    let same = pooled.rate().is_some_and(|r| (r - sc).abs() < 0.0005);
    let ev = if same {
        format!("{}/{} {}", pooled.successes, pooled.usable, glyphs.check)
    } else {
        format!("avg of {}", pooled.tasks)
    };
    let st = if style != Style::Default {
        style
    } else if sc >= 0.99 {
        Style::BoldGreen
    } else {
        Style::Bold
    };
    rate_cell(Some(sc), CellEvidence::Str(ev), Some(st), glyphs)
}

/// Format the execution success cell for one task.
pub fn success_cell(task: &TaskResult, k: usize, glyphs: &Glyphs) -> StyledText {
    if task.trigger_only() {
        return rate_cell(
            None,
            CellEvidence::Str("probe".to_string()),
            Some(Style::Default),
            glyphs,
        );
    }
    let outs: Vec<Option<Outcome>> = task.attempts.iter().map(|a| Some(a.outcome)).collect();
    rate_cell(
        task.score(),
        CellEvidence::Styled(fmt_marks(&outs, k, glyphs)),
        None,
        glyphs,
    )
}

/// Format the activation cell for one task.
pub fn activation_cell(task: &TaskResult, k: usize, glyphs: &Glyphs) -> StyledText {
    if task.activation_expected.is_none() {
        return rate_cell(None, CellEvidence::None, Some(Style::Default), glyphs);
    }
    rate_cell(
        task.activation_score(),
        CellEvidence::Styled(fmt_activation_marks(task, k, glyphs)),
        None,
        glyphs,
    )
}

fn eng_parts(
    backend: Option<&str>,
    model: Option<&str>,
    effort: Option<&str>,
    effort_source: Option<EffortSource>,
    glyphs: &Glyphs,
) -> StyledText {
    let mut parts = vec![backend.filter(|s| !s.is_empty()).unwrap_or("?").to_string()];
    let has_model = model.is_some_and(|s| !s.is_empty());
    let has_effort = effort.is_some_and(|s| !s.is_empty());
    if has_model || has_effort {
        parts.push(
            model
                .filter(|s| !s.is_empty())
                .unwrap_or("default model")
                .to_string(),
        );
    }
    if let Some(eff) = effort.filter(|s| !s.is_empty()) {
        if effort_source == Some(EffortSource::Config) {
            parts.push(format!("{eff} (your settings)"));
        } else {
            parts.push(eff.to_string());
        }
    }
    StyledText::styled(parts.join(&format!(" {} ", glyphs.sep)), Style::Cyan)
}

fn eng_from_meta(run: &RunMeta, judge: bool, show_source: bool, glyphs: &Glyphs) -> StyledText {
    if judge {
        eng_parts(
            run.judge_backend.as_deref(),
            Some(
                run.judge_model
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("default model"),
            ),
            run.judge_effort.as_deref(),
            None,
            glyphs,
        )
    } else {
        eng_parts(
            Some(run.backend.as_str()),
            run.model.as_deref(),
            run.effort.as_deref(),
            if show_source { run.effort_source } else { None },
            glyphs,
        )
    }
}

fn setup_text(run: &RunMeta) -> StyledText {
    if !run.user_customizations {
        return StyledText::styled("without user customizations", Style::Dim);
    }
    let mut text = StyledText::styled("with user customizations", Style::Yellow);
    match run.loaded_user_customizations.as_deref() {
        Some(loaded) if !loaded.is_empty() => {
            text.push(format!("  {}", loaded.join(", ")), Style::Default);
        }
        None => {
            text.push("  not listed by this backend", Style::Dim);
        }
        Some(_) => {
            text.push("  none found", Style::Dim);
        }
    }
    text
}

fn format_badge(
    cmd: &str,
    spec: StyledText,
    k: StyledText,
    tail: Option<StyledText>,
    opts: &RenderOptions,
) -> String {
    let mut line = StyledText::styled(" CALIPER ", Style::Badge);
    line.push("  ", Style::Default);
    line.push(cmd, Style::Bold);
    line.push("  ", Style::Default);
    line.append(spec);
    line.push("   k=", Style::Dim);
    line.append(k);
    if let Some(t) = tail {
        if !t.is_empty() {
            line.push("   ", Style::Default);
            line.append(t);
        }
    }
    format!("\n{}", line.render(opts.color))
}

fn format_heading(title: &str, subtitle: &str, opts: &RenderOptions) -> String {
    let mut line = StyledText::styled(format!(" {title}"), Style::Bold);
    line.push(format!("  {subtitle}"), Style::Dim);
    format!("\n{}", line.render(opts.color))
}

struct Note {
    level: u8,
    glyph: &'static str,
    label: String,
    body: StyledText,
    aside: String,
}

const NOTE_STYLES: [(Style, Style); 3] = [
    (Style::BoldRed, Style::BoldRed),
    (Style::Yellow, Style::BoldYellow),
    (Style::Dim, Style::Bold),
];

fn render_notes(mut notes: Vec<Note>, opts: &RenderOptions) -> Option<String> {
    if notes.is_empty() {
        return None;
    }
    notes.sort_by_key(|n| n.level);
    let mut out = Vec::with_capacity(notes.len() + 1);
    out.push(String::new());
    for note in notes {
        let (gs, ls) = NOTE_STYLES[(note.level as usize).min(2)];
        let mut line = StyledText::styled(note.label, ls);
        if !note.body.is_empty() {
            line.push("  ", Style::Default);
            line.append(note.body);
        }
        if !note.aside.is_empty() {
            line.push(format!("  {}", note.aside), Style::Dim);
        }
        let prefix = StyledText::styled(format!(" {}", note.glyph), gs);
        out.push(format!(
            "{} {}",
            prefix.render(opts.color),
            line.render(opts.color)
        ));
    }
    Some(out.join("\n"))
}

// ---------------------------------------------------------------------------
// Public Banner & Progress API
// ---------------------------------------------------------------------------

/// Format the startup banner printed at the beginning of `caliper run`.
pub fn format_banner_with(
    spec_name: &str,
    k: usize,
    backend: &str,
    model: Option<&str>,
    effort: Option<&str>,
    opts: &RenderOptions,
) -> String {
    let g = opts.glyphs();
    let eng = eng_parts(Some(backend), model, effort, None, &g);
    format_badge(
        "run",
        StyledText::styled(spec_name, Style::Bold),
        StyledText::styled(k.to_string(), Style::Cyan),
        Some(eng),
        opts,
    )
}

/// Format the startup banner using UTF-8 glyphs and the requested `color` mode.
pub fn format_banner(
    spec_name: &str,
    k: usize,
    backend: &str,
    model: Option<&str>,
    effort: Option<&str>,
    color: bool,
) -> String {
    format_banner_with(
        spec_name,
        k,
        backend,
        model,
        effort,
        &RenderOptions::with_color(color),
    )
}

/// Print the startup banner to stdout.
pub fn print_banner(
    spec_name: &str,
    k: usize,
    backend: &str,
    model: Option<&str>,
    effort: Option<&str>,
) {
    let opts = RenderOptions::auto();
    println!(
        "{}",
        format_banner_with(spec_name, k, backend, model, effort, &opts)
    );
}

/// Snapshot of a single task row tracked by [`ProgressReporter`].
#[derive(Debug, Clone)]
pub struct TaskProgressState {
    pub name: String,
    pub total: usize,
    pub completed: usize,
    pub marks: StyledText,
    pub finished: bool,
}

/// Live progress tracker matching Python `make_progress` / `update_progress`.
pub struct ProgressReporter {
    k: usize,
    opts: RenderOptions,
    order: Vec<String>,
    states: HashMap<String, TaskProgressState>,
    multi: Option<MultiProgress>,
    bars: HashMap<String, ProgressBar>,
}

impl ProgressReporter {
    /// Create a progress tracker; pass `interactive = false` in tests or non-TTY environments.
    pub fn new(tasks: &[String], k: usize, interactive: bool, opts: RenderOptions) -> Self {
        let g = opts.glyphs();
        let initial_marks = fmt_marks(&[], k, &g);
        let multi = interactive.then(|| {
            let mp = MultiProgress::with_draw_target(ProgressDrawTarget::stderr());
            mp.set_move_cursor(false);
            mp
        });
        let style = ProgressStyle::with_template("{spinner} {prefix} {msg} {elapsed}")
            .unwrap_or_else(|_| ProgressStyle::default_spinner());
        let done_style = ProgressStyle::with_template("  {prefix} {msg} {elapsed}")
            .unwrap_or_else(|_| ProgressStyle::default_spinner());
        let _ = done_style;

        let mut order = Vec::with_capacity(tasks.len());
        let mut states = HashMap::with_capacity(tasks.len());
        let mut bars = HashMap::new();

        for name in tasks {
            order.push(name.clone());
            states.insert(
                name.clone(),
                TaskProgressState {
                    name: name.clone(),
                    total: k,
                    completed: 0,
                    marks: initial_marks.clone(),
                    finished: false,
                },
            );
            if let Some(ref mp) = multi {
                let pb = mp.add(ProgressBar::new(k as u64));
                pb.set_style(style.clone());
                pb.set_prefix(truncate_display(name, 40, opts.unicode));
                pb.set_message(initial_marks.render(opts.color));
                pb.enable_steady_tick(Duration::from_millis(120));
                bars.insert(name.clone(), pb);
            }
        }

        Self {
            k,
            opts,
            order,
            states,
            multi,
            bars,
        }
    }

    /// Create a progress tracker configured for the current terminal.
    pub fn for_terminal(tasks: &[String], k: usize) -> Self {
        let opts = RenderOptions::auto();
        let interactive = io::stderr().is_terminal();
        Self::new(tasks, k, interactive, opts)
    }

    /// Update a task row from either attempt-indexed outcomes (`by_attempt`) or `counts`.
    ///
    /// Silently ignores unknown task names, matching Python `update_progress`.
    pub fn update(
        &mut self,
        task_name: &str,
        counts: Option<&OutcomeCounts>,
        finished: bool,
        by_attempt: Option<&HashMap<usize, Outcome>>,
    ) {
        let Some(state) = self.states.get_mut(task_name) else {
            return;
        };
        let (items, mut done): (Vec<Option<Outcome>>, usize) = match by_attempt {
            Some(placed) => {
                let slots = (1..=self.k).map(|n| placed.get(&n).copied()).collect();
                (slots, placed.len())
            }
            None => {
                let outs: Vec<Option<Outcome>> = counts
                    .map(|c| c.outcomes.iter().copied().map(Some).collect())
                    .unwrap_or_default();
                let len = outs.len();
                (outs, len)
            }
        };
        if finished && done < self.k {
            done = self.k;
        }
        let g = self.opts.glyphs();
        let marks = fmt_marks(&items, self.k, &g);
        state.total = self.k;
        state.completed = done;
        state.marks = marks.clone();
        state.finished = finished || done >= self.k;

        if let Some(pb) = self.bars.get(task_name) {
            pb.set_length(self.k as u64);
            pb.set_position(done as u64);
            pb.set_message(marks.render(self.opts.color));
            if state.finished {
                if let Ok(done_st) = ProgressStyle::with_template("  {prefix} {msg} {elapsed}") {
                    pb.set_style(done_st);
                }
                pb.disable_steady_tick();
            }
        }
    }

    /// Print a status or warning line above the live progress bars.
    pub fn println(&self, msg: &str) {
        if let Some(ref mp) = self.multi {
            let _ = mp.println(msg);
        } else {
            eprintln!("{msg}");
        }
    }

    /// Clear transient progress bars once the run completes.
    pub fn finish_and_clear(&self) {
        for pb in self.bars.values() {
            pb.finish_and_clear();
        }
        if let Some(ref mp) = self.multi {
            let _ = mp.clear();
        }
    }

    /// Inspect one task's current progress state.
    pub fn task_state(&self, task_name: &str) -> Option<&TaskProgressState> {
        self.states.get(task_name)
    }

    /// Render a deterministic text snapshot of all task rows (treating task names literally).
    pub fn render_snapshot(&self) -> String {
        let mut lines = Vec::with_capacity(self.order.len());
        for name in &self.order {
            if let Some(st) = self.states.get(name) {
                let prefix = truncate_display(&st.name, 40, self.opts.unicode);
                let spin = if st.finished { " " } else { "*" };
                lines.push(format!(
                    "{spin} {prefix} {}",
                    st.marks.render(self.opts.color)
                ));
            }
        }
        lines.join("\n")
    }
}

// ---------------------------------------------------------------------------
// print_results / format_results
// ---------------------------------------------------------------------------

/// Render a full single-run terminal report with custom [`RenderOptions`].
pub fn format_results_with(results: &RunResults, verbose: bool, opts: &RenderOptions) -> String {
    let g = opts.glyphs();
    let run = &results.run;
    let agg = &results.aggregate;
    let usage = results.usage();
    let k = run.k;
    let tasks = &results.task_results;

    let mut sections: Vec<String> = Vec::new();

    // Section 1: Badge & metadata grid
    let when = run.timestamp.format("%Y-%m-%d %H:%M").to_string();
    sections.push(format_badge(
        "run",
        StyledText::styled(&run.spec, Style::Bold),
        StyledText::styled(k.to_string(), Style::Cyan),
        Some(StyledText::styled(when, Style::Dim)),
        opts,
    ));

    let mut meta_rows: Vec<Vec<StyledText>> = Vec::new();
    let mut add_meta = |key: &str, val: StyledText| {
        meta_rows.push(vec![StyledText::styled(key, Style::Dim), val]);
    };

    add_meta("engine", eng_from_meta(run, false, true, &g));
    if let Some(ref cli) = run.cli_version {
        if !cli.is_empty() {
            add_meta("cli", StyledText::plain(cli));
        }
    }

    let judged = tasks
        .iter()
        .any(|t| t.attempts.iter().any(|a| a.judge_seconds.is_some()));
    if judged && run.judge_backend.as_deref().is_some_and(|s| !s.is_empty()) {
        // Judge follows the backend only, never run.model (docs/adr/0034).
        let same = run.judge_backend.as_deref() == Some(run.backend.as_str())
            && run.judge_model == run.model
            && run.judge_effort == run.effort;
        let judge_val = if same {
            StyledText::styled("same as engine", Style::Dim)
        } else {
            eng_from_meta(run, true, true, &g)
        };
        add_meta("judge", judge_val);
        if let Some(ref jv) = run.judge_cli_version {
            if !jv.is_empty() && run.judge_cli_version != run.cli_version {
                add_meta("judge cli", StyledText::plain(jv));
            }
        }
    }

    let skills: Vec<String> = results
        .skill_snapshots
        .iter()
        .filter(|s| !s.name.is_empty())
        .map(|s| s.name.clone())
        .collect();
    let ablated_skills = run.ablated_skills();
    let ablated_servers = run.ablated_servers();
    let mcp_servers: Vec<String> = run.mcp_servers.clone().unwrap_or_default();

    for (key, cur, rem) in [
        ("skills", &skills, &ablated_skills),
        ("mcp", &mcp_servers, &ablated_servers),
    ] {
        if !cur.is_empty() || !rem.is_empty() {
            let mut items: Vec<StyledText> = cur.iter().map(StyledText::plain).collect();
            for n in rem {
                let mut t = StyledText::styled(n, Style::DimStrike);
                t.push(" removed", Style::Yellow);
                items.push(t);
            }
            add_meta(key, join_styled(items, ", ", "none"));
        }
    }

    add_meta("setup", setup_text(run));

    let probes_only = results.trigger_only();
    let mut st_rows: Vec<(String, Style, String)> = Vec::new();
    if !run.ablated.is_empty() {
        let ext = if !ablated_skills.is_empty() {
            format!(" {} activation observed, not scored", g.sep)
        } else {
            String::new()
        };
        st_rows.push((
            format!("without {}", run.ablated.join(", ")),
            Style::Yellow,
            format!("  via --ablate{ext}"),
        ));
    }
    if probes_only {
        st_rows.push((
            "trigger probes only".to_string(),
            Style::Cyan,
            "  no execution checks · activation is the score".to_string(),
        ));
    }
    if run.interrupted {
        let ran: usize = tasks.iter().map(|t| t.attempts.len()).sum();
        st_rows.push((
            "interrupted".to_string(),
            Style::Yellow,
            format!(
                "  {ran} of {} attempts ran · scored over those",
                k * tasks.len()
            ),
        ));
    }
    if !run.hook_failures.is_empty() {
        st_rows.push((
            format!(
                "{} failed",
                plural(run.hook_failures.len(), "lifecycle hook")
            ),
            Style::BoldRed,
            "  see notes".to_string(),
        ));
    }
    for (idx, (head, style, tail)) in st_rows.into_iter().enumerate() {
        let mut val = StyledText::styled(head, style);
        val.push(tail, Style::Dim);
        add_meta(if idx == 0 { "status" } else { "" }, val);
    }

    sections.push(render_borderless_grid(None, &meta_rows, 2, opts));
    sections.push(String::new());

    // Section 2: Main task scoreboard table
    let cost_cell = |u: &UsageTotals, style: Style, per: bool| -> StyledText {
        let (tok, wall) = if per {
            let w = match u.wall_per_attempt() {
                None => g.rule.to_string(),
                Some(v) => format!("{v:.1}s"),
            };
            (u.tokens_per_attempt(), w)
        } else {
            let t = u.tokens_reported.then_some(u.total_tokens());
            (t, fmt_duration(u.wall_seconds))
        };
        let shown = match tok {
            None => g.rule.to_string(),
            Some(t) => fmt_tokens(t as f64),
        };
        StyledText::styled(
            format!("{}{}", pad_left(&shown, 5), pad_left(&wall, 8)),
            style,
        )
    };

    let any_act = tasks.iter().any(|t| t.activation_expected.is_some());
    let show_ok = !probes_only;
    let show_act = any_act && ablated_skills.is_empty();

    let mut cols = vec![TableColumn::left("Task")];
    if show_ok {
        cols.push(TableColumn::left("success"));
    }
    if verbose {
        cols.push(TableColumn::right("pass@k"));
        cols.push(TableColumn::right("pass^k"));
    }
    if show_act {
        cols.push(TableColumn::left("activation"));
    }
    cols.push(TableColumn::right("cost"));

    let mut rows = Vec::with_capacity(tasks.len());
    for task in tasks {
        let name_st = if task.score().is_none() && !task.trigger_only() {
            Style::Dim
        } else {
            Style::Default
        };
        let mut name = StyledText::styled(&task.task_name, name_st);
        if task.attempts.iter().any(|a| !a.hook_failures.is_empty()) {
            name.push(format!("  {} hook", g.unusable), Style::BoldRed);
        }
        if task.aborted(k) {
            name.push("  aborted", Style::Yellow);
        }

        let mut row = vec![name];
        if show_ok {
            row.push(success_cell(task, k, &g));
        }
        if verbose {
            row.push(StyledText::styled(
                fmt_score(task.pass_at_k(), false, &g),
                Style::Dim,
            ));
            row.push(StyledText::styled(
                fmt_score(task.pass_hat_k(), false, &g),
                Style::Dim,
            ));
        }
        if show_act {
            row.push(activation_cell(task, k, &g));
        }
        row.push(cost_cell(&task.usage(), Style::Dim, false));
        rows.push(row);
    }

    let score = agg.measured().then_some(agg.avg_score);
    let empty_ok = if probes_only {
        "no execution checks"
    } else {
        "no usable attempts"
    };
    let o_ok = overall_rate(
        score,
        results.pooled_success(),
        empty_ok,
        Style::Default,
        &g,
    );
    let o_act = overall_rate(
        agg.avg_activation_score,
        results.pooled_activation(),
        "",
        Style::Default,
        &g,
    );

    let mut foot = vec![StyledText::styled("Overall", Style::Bold)];
    if show_ok {
        foot.push(o_ok);
    }
    if verbose {
        foot.push(StyledText::empty());
        foot.push(StyledText::empty());
    }
    if show_act {
        foot.push(o_act);
    }
    foot.push(cost_cell(&usage, Style::Bold, false));

    let mut per_row = vec![StyledText::styled("per attempt", Style::Dim)];
    for _ in 0..(cols.len() - 2) {
        per_row.push(StyledText::empty());
    }
    per_row.push(cost_cell(&usage, Style::Dim, true));

    sections.push(render_box_table(&cols, &rows, &[foot, per_row], opts));

    // Section 3: Skills table (conditional)
    let rm_lbl = StyledText::styled(pad_left("removed", RATE_W + 2), Style::Yellow);
    let aps = &agg.activation_per_skill;
    let mut measured: Vec<&SkillActivationStats> = aps
        .iter()
        .filter(|s| s.expected > 0 || s.fired > 0)
        .collect();

    if !ablated_skills.is_empty() {
        let obs = ObservedActivation::from_task_results(tasks, Some(&skills));
        if obs.first().is_some_and(|r| r.observed > 0) {
            sections.push(format_heading(
                "Skills",
                "observed only · nothing is asserted on an ablated run",
                opts,
            ));
            let s_cols = [TableColumn::left("Skill"), TableColumn::left("fired")];
            let mut s_rows: Vec<Vec<StyledText>> = obs
                .iter()
                .map(|r| {
                    let st = if r.fired > 0 {
                        Style::Default
                    } else {
                        Style::Dim
                    };
                    let c = rate_cell(
                        Some(r.fired as f64 / r.observed as f64),
                        CellEvidence::Str(format!("{}/{}", r.fired, r.observed)),
                        Some(st),
                        &g,
                    );
                    vec![StyledText::styled(&r.skill, st), c]
                })
                .collect();
            for n in &ablated_skills {
                s_rows.push(vec![
                    StyledText::styled(n, Style::DimStrike),
                    rm_lbl.clone(),
                ]);
            }
            sections.push(render_box_table(&s_cols, &s_rows, &[], opts));
        }
    } else if agg.avg_activation_score.is_some() && !measured.is_empty() {
        let act_cell = |num: i64, den: usize, rate: Option<f64>, hi: bool| -> StyledText {
            let Some(r) = rate else {
                return rate_cell(None, CellEvidence::None, Some(Style::Default), &g);
            };
            if den == 0 {
                return rate_cell(None, CellEvidence::None, Some(Style::Default), &g);
            }
            let good = if hi { r >= 0.99 } else { r <= 0.01 };
            let st = if good { Style::Green } else { Style::BoldRed };
            rate_cell(
                Some(r),
                CellEvidence::Str(format!("{num}/{den}")),
                Some(st),
                &g,
            )
        };
        let severity = |s: &SkillActivationStats| -> f64 {
            let miss = s.recall().map_or(0.0, |r| 1.0 - r);
            let unwanted = s.unwanted_rate().unwrap_or(0.0);
            -miss.max(unwanted)
        };
        measured.sort_by(|a, b| severity(a).total_cmp(&severity(b)));

        sections.push(format_heading(
            "Skills",
            "activation per skill · worst first",
            opts,
        ));
        let s_cols = [
            TableColumn::left("Skill"),
            TableColumn::right("wanted"),
            TableColumn::left("fires when wanted"),
            TableColumn::left("fires when not wanted"),
        ];
        let m_rows: Vec<Vec<StyledText>> = measured
            .into_iter()
            .map(|s| {
                let w = act_cell(s.hits as i64, s.expected, s.recall(), true);
                let u = act_cell(s.unwanted(), s.opportunities(), s.unwanted_rate(), false);
                vec![
                    StyledText::plain(&s.skill),
                    StyledText::styled(format!("{} of {}", s.expected, s.total), Style::Dim),
                    w,
                    u,
                ]
            })
            .collect();
        sections.push(render_box_table(&s_cols, &m_rows, &[], opts));
    }

    // Section 4: MCP servers table (conditional)
    let mcp_rows = McpUsage::from_run_results(results);
    if mcp_rows.iter().any(|r| r.observed > 0) || !ablated_servers.is_empty() {
        sections.push(format_heading(
            "MCP servers",
            "tool calls, from transcripts",
            opts,
        ));
        let show_time = mcp_rows.iter().any(|r| r.tool_seconds.is_some());
        let mut m_cols = vec![
            TableColumn::left("Server"),
            TableColumn::left("called in"),
            TableColumn::right("calls"),
        ];
        if show_time {
            m_cols.push(TableColumn::right("time"));
        }
        let mut m_body: Vec<Vec<StyledText>> = Vec::new();
        for r in &mcp_rows {
            let st = if r.used > 0 {
                Style::Default
            } else {
                Style::Dim
            };
            let mut name = StyledText::styled(&r.server, st);
            if !r.declared {
                name.push("  user", Style::Yellow);
            }
            let rate = (r.observed > 0).then(|| r.used as f64 / r.observed as f64);
            let called = rate_cell(
                rate,
                CellEvidence::Str(format!("{}/{} attempts", r.used, r.observed)),
                Some(st),
                &g,
            );
            let calls = StyledText::styled(
                r.calls.to_string(),
                if r.calls > 0 {
                    Style::Default
                } else {
                    Style::Dim
                },
            );
            let mut row = vec![name, called, calls];
            if show_time {
                let dur = match r.tool_seconds {
                    None => StyledText::styled(g.rule, Style::Dim),
                    Some(t) => StyledText::plain(fmt_tool_duration(t)),
                };
                row.push(dur);
            }
            m_body.push(row);
        }
        for n in &ablated_servers {
            let mut row = vec![
                StyledText::styled(n, Style::DimStrike),
                rm_lbl.clone(),
                StyledText::empty(),
            ];
            if show_time {
                row.push(StyledText::empty());
            }
            m_body.push(row);
        }
        sections.push(render_box_table(&m_cols, &m_body, &[], opts));
    }

    // Section 5: Tools table (verbose only, conditional)
    if verbose {
        let tool_rows = ToolUsage::from_run_results(results);
        if !tool_rows.is_empty() {
            sections.push(format_heading(
                "Tools",
                &format!("per-call sums, from transcripts {} slowest first", g.sep),
                opts,
            ));
            let t_cols = [
                TableColumn::left("Tool"),
                TableColumn::right("calls"),
                TableColumn::right("total"),
                TableColumn::right("avg"),
            ];
            let t_rows: Vec<Vec<StyledText>> = tool_rows
                .iter()
                .map(|r| {
                    let cnt = if r.timed_calls == r.calls {
                        r.calls.to_string()
                    } else {
                        format!("{}/{}", r.timed_calls, r.calls)
                    };
                    let tot = fmt_tool_duration(r.total_seconds);
                    let avg = fmt_tool_duration(r.total_seconds / r.timed_calls as f64);
                    vec![
                        StyledText::plain(&r.tool),
                        StyledText::plain(cnt),
                        StyledText::plain(tot),
                        StyledText::styled(avg, Style::Dim),
                    ]
                })
                .collect();
            sections.push(render_box_table(&t_cols, &t_rows, &[], opts));
        }
    }

    // Section 6: Footnotes
    let mut notes: Vec<Note> = Vec::new();
    let by_id: HashMap<&str, &TaskResult> = tasks.iter().map(|t| (t.task_id.as_str(), t)).collect();
    for fail in &run.hook_failures {
        let task = by_id.get(fail.task_id.as_str()).copied();
        let in_panel =
            task.is_some_and(|t| t.attempts.iter().any(|a| a.hook_failures.contains(fail)));
        let trimmed = fail.output.trim();
        let truncated_out = if trimmed.chars().count() > OUTPUT_TRUNCATE_AT {
            format!("…{}", last_n_chars(trimmed, OUTPUT_TRUNCATE_AT))
        } else {
            trimmed.to_string()
        };
        let task_label = task.map_or(fail.task_id.as_str(), |t| t.task_name.as_str());
        let where_s = format!("{task_label} {} attempt {}", g.sep, fail.attempt);
        let aside = if in_panel {
            "output in the task's panel".to_string()
        } else if !truncated_out.is_empty() {
            truncated_out
        } else {
            "no output".to_string()
        };
        notes.push(Note {
            level: 0,
            glyph: g.unusable,
            label: format!("{} hook exited {}", fail.phase, fail.exit_code),
            body: StyledText::plain(where_s),
            aside,
        });
    }

    let cheats: Vec<&str> = tasks
        .iter()
        .filter(|t| t.any_cheat())
        .map(|t| t.task_name.as_str())
        .collect();
    if !cheats.is_empty() {
        notes.push(Note {
            level: 0,
            glyph: g.warn,
            label: plural(cheats.len(), "cheat"),
            body: StyledText::plain(cheats.join(", ")),
            aside: "a forbidden file was read · counted as a failure".to_string(),
        });
    }

    let noise = results.noise_counts();
    if !noise.is_empty() {
        let total_noise: usize = noise.values().sum();
        let tok = if usage.unusable_tokens > 0 {
            format!("{} tokens, ", fmt_tokens(usage.unusable_tokens as f64))
        } else {
            String::new()
        };
        let detail = noise
            .iter()
            .map(|(o, n)| format!("{n} {}", o.as_str()))
            .collect::<Vec<_>>()
            .join(&format!(" {} ", g.sep));
        let aside = format!(
            "excluded from the score {} spent {tok}{}",
            g.sep,
            fmt_duration(usage.unusable_wall_seconds)
        );
        notes.push(Note {
            level: 1,
            glyph: g.unusable,
            label: format!("{total_noise} unusable"),
            body: StyledText::plain(detail),
            aside,
        });
    }

    if usage.retried_attempts > 0 {
        notes.push(Note {
            level: 1,
            glyph: g.warn,
            label: "throttled".to_string(),
            body: StyledText::plain(format!(
                "{} retries across {}",
                usage.retries,
                plural(usage.retried_attempts, "attempt")
            )),
            aside: "wall excludes the waiting".to_string(),
        });
    }

    let builtin = ObservedActivation::builtin_from_task_results(tasks);
    if !builtin.is_empty() {
        let detail = builtin
            .iter()
            .map(|b| format!("{} {}/{}", b.skill, b.fired, b.observed))
            .collect::<Vec<_>>()
            .join(", ");
        notes.push(Note {
            level: 2,
            glyph: g.sep,
            label: "built-in skills".to_string(),
            body: StyledText::plain(detail),
            aside: format!("ship with {} {} shown, not scored", run.backend, g.sep),
        });
    }

    let dorm: Vec<&str> = aps
        .iter()
        .filter(|s| s.expected == 0 && s.fired == 0)
        .map(|s| s.skill.as_str())
        .collect();
    if agg.avg_activation_score.is_some() && ablated_skills.is_empty() && !dorm.is_empty() {
        notes.push(Note {
            level: 2,
            glyph: g.sep,
            label: "never wanted, never fired".to_string(),
            body: StyledText::plain(dorm.join(", ")),
            aside: "no probe exercises them".to_string(),
        });
    }

    if usage.tokens_reported {
        notes.push(Note {
            level: 2,
            glyph: g.sep,
            label: "tokens".to_string(),
            body: StyledText::plain(format!(
                "{} in / {} out",
                fmt_tokens(usage.prompt_tokens() as f64),
                fmt_tokens(usage.output_tokens as f64)
            )),
            aside: String::new(),
        });
    }

    if usage.tool_timed_attempts > 0 {
        let mut parts = vec![fmt_duration(usage.tool_seconds)];
        if let Some(tp) = usage.tool_per_attempt() {
            parts.push(format!("{tp:.1}s per attempt"));
        }
        if let Some(share) = usage.tool_share() {
            parts.push(format!(
                "{}% of wall",
                (share * 100.0).round_ties_even() as i64
            ));
        }
        notes.push(Note {
            level: 2,
            glyph: g.sep,
            label: "tool time".to_string(),
            body: StyledText::plain(parts.join(&format!(" {} ", g.sep))),
            aside: "part of wall".to_string(),
        });
    }

    if let Some(per) = usage.judge_per_attempt() {
        notes.push(Note {
            level: 2,
            glyph: g.sep,
            label: "judge time".to_string(),
            body: StyledText::plain(format!(
                "{} {} {per:.1}s per graded attempt",
                fmt_duration(usage.judge_seconds),
                g.sep
            )),
            aside: "not in wall".to_string(),
        });
    }

    if let Some(rendered_notes) = render_notes(notes, opts) {
        sections.push(rendered_notes);
    }

    // Section 7: Per-task detail panels
    let mut shown_panel = false;
    let is_ablated_skills = !ablated_skills.is_empty();
    for task in tasks {
        let bad_act = task.activation_score().is_some_and(|s| s < 1.0);
        let bad_ok = !task.trigger_only() && task.score().is_none_or(|s| s < 1.0);
        let has_hook = task.attempts.iter().any(|a| !a.hook_failures.is_empty());
        if verbose || bad_act || bad_ok || has_hook {
            if !shown_panel {
                sections.push(String::new());
                shown_panel = true;
            }
            sections.push(render_task_panel(task, k, verbose, is_ablated_skills, opts));
        }
    }

    sections.push(String::new());
    sections.join("\n")
}

fn render_task_panel(
    task: &TaskResult,
    k: usize,
    verbose: bool,
    ablated: bool,
    opts: &RenderOptions,
) -> String {
    let g = opts.glyphs();
    let mut pairs: Vec<(StyledText, StyledText)> = Vec::new();

    if task.aborted(k) {
        pairs.push((
            StyledText::styled("aborted", Style::Yellow),
            StyledText::plain(format!("after {} of {k} attempts", task.attempts.len())),
        ));
    }
    if verbose {
        if let Some(ref exp) = task.expect {
            if !exp.is_empty() {
                pairs.push((
                    StyledText::styled("expect", Style::Dim),
                    StyledText::plain(exp),
                ));
            }
        }
    }
    if !ablated {
        if let Some(ref exp) = task.activation_expected {
            let text = if exp.is_empty() {
                "nothing (silence)".to_string()
            } else {
                exp.join(", ")
            };
            pairs.push((
                StyledText::styled("should activate", Style::Dim),
                StyledText::plain(text),
            ));
        }
    }

    for att in &task.attempts {
        let key = if att.outcome == Outcome::NotChecked && att.activation_passed.is_some() {
            activation_outcome(att.activation_passed)
        } else {
            att.outcome
        };
        let (glyph, style) = outcome_mark(Some(key), &g);
        let mut meta = StyledText::styled(format!("{:.1}s", att.duration_seconds), Style::Dim);
        if let Some(ts) = att.tool_seconds {
            meta.push(format!(" ({ts:.1}s tools)"), Style::Dim);
        }
        if let Some(tot) = att
            .usage
            .as_ref()
            .and_then(caliper_core::TokenUsage::total_tokens)
        {
            if tot > 0 {
                meta.push(
                    format!(" {} {} tokens", g.sep, fmt_tokens(tot as f64)),
                    Style::Dim,
                );
            }
        }
        if !(att.outcome.is_usable() || att.outcome == Outcome::NotChecked) {
            let mut pref = StyledText::styled(att.outcome.as_str(), Style::Yellow);
            pref.push("  ", Style::Default);
            pref.append(meta);
            meta = pref;
        }
        let mut att_lbl = StyledText::styled(glyph, style);
        att_lbl.push(format!(" attempt {}", att.attempt), Style::Default);
        pairs.push((att_lbl, meta));

        let ok = matches!(att.outcome, Outcome::Pass | Outcome::NotChecked);
        let clean = ok && att.hook_failures.is_empty() && att.activation_passed != Some(false);
        if !verbose && clean {
            continue;
        }

        for ev in &att.cheat_evidence {
            pairs.push((
                StyledText::styled("    cheat", Style::Yellow),
                StyledText::plain(ev),
            ));
        }
        for fail in &att.hook_failures {
            let mut detail = StyledText::plain(format!("exited {}", fail.exit_code));
            if !fail.output.trim().is_empty() {
                detail.push(format!(" {} ", g.sep), Style::Default);
                detail.append(format_output(&fail.output));
            }
            pairs.push((
                StyledText::styled(format!("    {} hook", fail.phase), Style::Red),
                detail,
            ));
        }

        let reached = att
            .activated
            .as_deref()
            .filter(|v| !v.is_empty())
            .map(|v| v.join(", "))
            .unwrap_or_else(|| "nothing".to_string());
        let h_err = matches!(att.outcome, Outcome::Timeout | Outcome::InfraError);
        if att.activation_passed == Some(false) {
            pairs.push((
                StyledText::styled("    activated", Style::Red),
                StyledText::plain(reached),
            ));
        } else if att.activation_observed() && att.activation_passed.is_none() {
            pairs.push((
                StyledText::styled("    activated", Style::Dim),
                StyledText::styled(reached, Style::Dim),
            ));
        } else if att.activated.as_deref().is_some_and(|v| !v.is_empty()) && h_err {
            pairs.push((
                StyledText::styled("    activated so far", Style::Dim),
                StyledText::styled(reached, Style::Dim),
            ));
        }

        if let Some(ref bi) = att.builtin_activated {
            if !bi.is_empty() {
                pairs.push((
                    StyledText::styled("    built-in", Style::Dim),
                    StyledText::styled(bi.join(", "), Style::Dim),
                ));
            }
        }
        pairs.push((
            StyledText::styled("    output", Style::Dim),
            format_output(&att.output),
        ));
        if let Some(ref ev) = att.assert_evidence {
            if !ev.is_empty() {
                let lbl = if h_err { "    error" } else { "    assert" };
                pairs.push((
                    StyledText::styled(lbl, Style::Dim),
                    StyledText::styled(ev, Style::Dim),
                ));
            }
        }
        if let Some(ref reasoning) = att.autorater_reasoning {
            if !reasoning.is_empty() {
                pairs.push((
                    StyledText::styled("    judge", Style::Dim),
                    StyledText::styled(reasoning, Style::Dim),
                ));
            }
        }
        if verbose {
            if let Some(ref script) = att.autorater_script {
                if !script.is_empty() {
                    pairs.push((
                        StyledText::styled("    judge script", Style::Dim),
                        StyledText::styled(script, Style::Dim),
                    ));
                }
            }
        }
    }

    let col0_w = pairs.iter().map(|(l, _)| l.width()).max().unwrap_or(0);
    let inner_target = opts.width.saturating_sub(4);
    let col1_wrap = inner_target.saturating_sub(col0_w + 2).max(24);
    let mut body_lines: Vec<StyledText> = Vec::new();
    for (left, right) in pairs {
        let folded = right.fold(col1_wrap);
        let left_pad = col0_w.saturating_sub(left.width());
        for (idx, chunk) in folded.into_iter().enumerate() {
            let mut row = if idx == 0 {
                let mut l = left.clone();
                if left_pad > 0 {
                    l.push(" ".repeat(left_pad), Style::Default);
                }
                l
            } else {
                StyledText::plain(" ".repeat(col0_w))
            };
            row.push("  ", Style::Default);
            row.append(chunk);
            body_lines.push(row);
        }
    }

    let (score, marks, border) = if task.trigger_only() {
        (
            task.activation_score(),
            fmt_activation_marks(task, k, &g),
            Style::BrightBlack,
        )
    } else {
        let sc = task.score();
        let outs: Vec<Option<Outcome>> = task.attempts.iter().map(|a| Some(a.outcome)).collect();
        let m = fmt_marks(&outs, k, &g);
        let hook = task.attempts.iter().any(|a| !a.hook_failures.is_empty());
        let red = sc == Some(0.0) || hook || task.any_cheat();
        let yel = sc.is_none() || sc.is_some_and(|s| s < 0.99) || task.unusable() > 0;
        let b = if red {
            Style::Red
        } else if yel {
            Style::Yellow
        } else {
            Style::BrightBlack
        };
        (sc, m, b)
    };

    let mut title = StyledText::styled(format!(" {} ", task.task_name), Style::Bold);
    title.push(format!(" {} ", fmt_score(score, false, &g)), Style::Default);
    title.append(marks);
    title.push(" ", Style::Default);
    if task.trigger_only() {
        title.push("  trigger probe ", Style::Dim);
    }

    render_panel_lines(&body_lines, Some(&title), border, opts)
}

/// Render a full single-run terminal report using UTF-8 glyphs and the requested `color` mode.
pub fn format_results(results: &RunResults, verbose: bool, color: bool) -> String {
    format_results_with(results, verbose, &RenderOptions::with_color(color))
}

/// Print a single-run terminal report to stdout.
pub fn print_results(results: &RunResults, verbose: bool) {
    let opts = RenderOptions::auto();
    print!("{}", format_results_with(results, verbose, &opts));
}

// ---------------------------------------------------------------------------
// print_comparison / format_comparison
// ---------------------------------------------------------------------------

const WARNING_HEADS: &[(&str, &str)] = &[
    ("different skill neighbourhoods", "skills differ"),
    ("different MCP servers", "MCP servers differ"),
    ("different judges", "judges differ"),
    ("different user customizations", "setups differ"),
    ("comparing different specs", "specs differ"),
];

/// Render a two-run comparison report with custom [`RenderOptions`].
pub fn format_comparison_with(comp: &RunComparison, verbose: bool, opts: &RenderOptions) -> String {
    let g = opts.glyphs();
    let (a, b) = (&comp.a, &comp.b);
    let a_head = comp.a_label.as_deref().unwrap_or("A");
    let b_head = comp.b_label.as_deref().unwrap_or("B");
    let labelled = comp.a_label.is_some() || comp.b_label.is_some();

    let mut sections: Vec<String> = Vec::new();

    // Section 1: Badge & side-by-side metadata grid
    let mut spec = StyledText::styled(&a.spec, Style::Bold);
    if comp.spec_mismatch {
        spec.push(format!(" {} ", g.to), Style::Dim);
        spec.push(&b.spec, Style::BoldYellow);
    }
    let mut k_txt = StyledText::styled(a.k.to_string(), Style::Cyan);
    if comp.k_mismatch {
        k_txt.push(format!(" {} ", g.to), Style::Dim);
        k_txt.push(b.k.to_string(), Style::BoldYellow);
    }
    sections.push(format_badge("compare", spec, k_txt, None, opts));

    let delta_pair =
        |delta: Option<f64>, reg: Option<bool>, neutral: Style| -> (Style, StyledText) {
            let Some(d) = delta else {
                return (
                    if reg == Some(true) {
                        Style::BoldRed
                    } else {
                        neutral
                    },
                    StyledText::styled(g.rule, Style::Dim),
                );
            };
            if d.abs() < 1e-9 {
                return (
                    if reg == Some(true) {
                        Style::BoldRed
                    } else {
                        neutral
                    },
                    StyledText::styled(g.rule, Style::Dim),
                );
            }
            let worse = reg.unwrap_or(d < 0.0);
            let after_st = if worse {
                Style::BoldRed
            } else if d > 0.0 {
                Style::BoldGreen
            } else {
                neutral
            };
            let d_st = if worse { Style::Red } else { Style::Green };
            (
                after_st,
                StyledText::styled(fmt_score(Some(d), true, &g), d_st),
            )
        };

    let env_st = if labelled {
        Style::BoldCyan
    } else {
        Style::Yellow
    };
    let ha = if a_head != "A" {
        format!("A {} {a_head}", g.sep)
    } else {
        "A".to_string()
    };
    let hb = if b_head != "B" {
        format!("B {} {b_head}", g.sep)
    } else {
        "B".to_string()
    };
    let headers = [
        StyledText::empty(),
        StyledText::styled(ha, Style::BoldCyan),
        StyledText::styled(hb, Style::BoldCyan),
    ];

    let mut meta_rows: Vec<Vec<StyledText>> = Vec::new();
    let add_env = |rows: &mut Vec<Vec<StyledText>>,
                   key: &str,
                   ta: StyledText,
                   tb: StyledText,
                   diff: bool,
                   style: Style| {
        if !diff {
            rows.push(vec![
                StyledText::styled(key, Style::Dim),
                ta,
                StyledText::styled("same", Style::Dim),
            ]);
        } else {
            rows.push(vec![
                StyledText::styled(key, style),
                ta,
                tb.with_override_style(style),
            ]);
        }
    };

    let add_cli = |rows: &mut Vec<Vec<StyledText>>,
                   key: &str,
                   va: Option<&str>,
                   vb: Option<&str>,
                   used: (bool, bool),
                   style: Style| {
        let va_eff = if used.0 {
            va.filter(|s| !s.is_empty())
        } else {
            None
        };
        let vb_eff = if used.1 {
            vb.filter(|s| !s.is_empty())
        } else {
            None
        };
        if va_eff.is_none() && vb_eff.is_none() {
            return;
        }
        let mk = |v: Option<&str>, u: bool| -> StyledText {
            if !u {
                StyledText::styled("none", Style::Dim)
            } else if let Some(ver) = v {
                StyledText::plain(ver)
            } else {
                StyledText::styled("unknown", Style::Dim)
            }
        };
        add_env(
            rows,
            key,
            mk(va_eff, used.0),
            mk(vb_eff, used.1),
            va_eff != vb_eff,
            style,
        );
    };

    let side = |mine: Option<&[String]>, theirs: Option<&[String]>| -> StyledText {
        let Some(m) = mine else {
            return StyledText::styled("not recorded", Style::Dim);
        };
        let other: BTreeSet<&str> = theirs.unwrap_or(&[]).iter().map(String::as_str).collect();
        let parts: Vec<StyledText> = m
            .iter()
            .map(|n| {
                let st = if !other.contains(n.as_str()) {
                    env_st
                } else {
                    Style::Default
                };
                StyledText::styled(n, st)
            })
            .collect();
        join_styled(parts, ", ", "none")
    };

    let run_id = |m: &RunMeta| -> StyledText {
        let mut t = StyledText::styled(
            m.timestamp.format("%Y-%m-%dT%H-%M-%SZ").to_string(),
            Style::Dim,
        );
        if m.interrupted {
            t.push("  interrupted", Style::Yellow);
        }
        t
    };

    meta_rows.push(vec![
        StyledText::styled("run", Style::Dim),
        run_id(a),
        run_id(b),
    ]);

    let (ea, eb, diff_eng, eng_st) = if comp.unknown_model {
        let mk = |run: &RunMeta| {
            let model = run
                .model
                .as_deref()
                .filter(|s| !s.is_empty())
                .or(Some("unknown model"));
            eng_parts(
                Some(run.backend.as_str()),
                model,
                run.effort.as_deref(),
                run.effort_source,
                &g,
            )
        };
        (mk(a), mk(b), true, Style::Yellow)
    } else {
        let diff = eng_from_meta(a, false, false, &g).plain_text()
            != eng_from_meta(b, false, false, &g).plain_text();
        (
            eng_from_meta(a, false, true, &g),
            eng_from_meta(b, false, true, &g),
            diff,
            Style::BoldCyan,
        )
    };
    add_env(&mut meta_rows, "engine", ea, eb, diff_eng, eng_st);
    add_cli(
        &mut meta_rows,
        "cli",
        a.cli_version.as_deref(),
        b.cli_version.as_deref(),
        (true, true),
        Style::Yellow,
    );

    let a_judged = comp.a_usage.judged_attempts > 0
        && a.judge_backend.as_deref().is_some_and(|s| !s.is_empty());
    let b_judged = comp.b_usage.judged_attempts > 0
        && b.judge_backend.as_deref().is_some_and(|s| !s.is_empty());
    if a_judged || b_judged {
        let ja = if a_judged {
            eng_from_meta(a, true, true, &g)
        } else {
            StyledText::styled("none", Style::Dim)
        };
        let jb = if b_judged {
            eng_from_meta(b, true, true, &g)
        } else {
            StyledText::styled("none", Style::Dim)
        };
        let j_st = if comp.judge_mismatch {
            Style::Yellow
        } else {
            Style::BoldCyan
        };
        let diff_j = ja.plain_text() != jb.plain_text();
        add_env(&mut meta_rows, "judge", ja, jb, diff_j, j_st);
        let cli_st = if a_judged && b_judged {
            Style::Yellow
        } else {
            j_st
        };
        add_cli(
            &mut meta_rows,
            "judge cli",
            a.judge_cli_version.as_deref(),
            b.judge_cli_version.as_deref(),
            (a_judged, b_judged),
            cli_st,
        );
    }

    if !comp.a_skills.is_empty() || !comp.b_skills.is_empty() {
        let sa_set: BTreeSet<&str> = comp.a_skills.iter().map(String::as_str).collect();
        let sb_set: BTreeSet<&str> = comp.b_skills.iter().map(String::as_str).collect();
        let same = sa_set == sb_set;
        let mut rhs = if same {
            StyledText::styled("same", Style::Dim)
        } else {
            side(Some(&comp.b_skills), Some(&comp.a_skills))
        };
        for r in &comp.skill_drift {
            let st = if r.source_kind == "git" {
                Style::Yellow
            } else {
                Style::Cyan
            };
            rhs.push(format!("  {} edited", r.name), st);
        }
        let key_cell = if same {
            StyledText::styled("skills", Style::Dim)
        } else {
            StyledText::styled("skills", env_st)
        };
        meta_rows.push(vec![
            key_cell,
            side(Some(&comp.a_skills), Some(&comp.b_skills)),
            rhs,
        ]);
    }

    let ma = a.mcp_servers.as_deref();
    let mb = b.mcp_servers.as_deref();
    if ma.is_some_and(|v| !v.is_empty())
        || mb.is_some_and(|v| !v.is_empty())
        || !a.ablated_servers().is_empty()
        || !b.ablated_servers().is_empty()
    {
        let ma_set: BTreeSet<&str> = ma.unwrap_or(&[]).iter().map(String::as_str).collect();
        let mb_set: BTreeSet<&str> = mb.unwrap_or(&[]).iter().map(String::as_str).collect();
        add_env(
            &mut meta_rows,
            "mcp",
            side(ma, mb),
            side(mb, ma),
            ma_set != mb_set,
            env_st,
        );
    }

    let sta = setup_text(a);
    let stb = setup_text(b);
    let diff_setup = sta.plain_text() != stb.plain_text();
    add_env(&mut meta_rows, "setup", sta, stb, diff_setup, Style::Yellow);

    sections.push(render_borderless_grid(Some(&headers), &meta_rows, 2, opts));
    sections.push(String::new());

    // Section 2: Main diff table
    let hdr = |top: &str, bottom: &str| -> StyledText {
        let mut t = StyledText::styled(format!("{top}\n"), Style::Dim);
        t.push(bottom, Style::BoldCyan);
        t
    };
    let (a_top, b_top) = if labelled {
        ("A", "B")
    } else {
        ("before", "after")
    };
    let cols = [
        TableColumn::left(hdr("", "Task")),
        TableColumn::left(hdr(a_top, a_head)),
        TableColumn::left(hdr(b_top, b_head)),
        TableColumn::right(hdr("", g.delta)),
    ];

    let mut rows: Vec<Vec<StyledText>> = Vec::with_capacity(comp.matched.len());
    for task in &comp.matched {
        if task.probe() {
            let probe = rate_cell(
                None,
                CellEvidence::Str("probe".to_string()),
                Some(Style::Default),
                &g,
            );
            rows.push(vec![
                StyledText::plain(&task.task_name),
                probe.clone(),
                probe,
                StyledText::styled(g.rule, Style::Dim),
            ]);
            continue;
        }
        let measured = task.a_score.is_some() && task.b_score.is_some();
        let base = if measured { Style::Default } else { Style::Dim };
        let (after, dp) = delta_pair(task.delta, Some(task.regression), Style::Default);
        let b_st = if measured { after } else { Style::Dim };
        let a_outs: Vec<Option<Outcome>> = task.a_outcomes.iter().copied().map(Some).collect();
        let b_outs: Vec<Option<Outcome>> = task.b_outcomes.iter().copied().map(Some).collect();
        let ca = rate_cell(
            task.a_score,
            CellEvidence::Styled(fmt_marks(&a_outs, a.k, &g)),
            Some(base),
            &g,
        );
        let cb = rate_cell(
            task.b_score,
            CellEvidence::Styled(fmt_marks(&b_outs, b.k, &g)),
            Some(b_st),
            &g,
        );
        rows.push(vec![StyledText::styled(&task.task_name, base), ca, cb, dp]);
    }

    let mut footer: Vec<Vec<StyledText>> = Vec::new();
    if !comp.comparable().is_empty() {
        let ca = overall_rate(
            Some(comp.a_matched_avg()),
            comp.a_pooled(),
            "",
            Style::Bold,
            &g,
        );
        let (b_st, dp) = delta_pair(Some(comp.aggregate_delta()), None, Style::Bold);
        let cb = overall_rate(Some(comp.b_matched_avg()), comp.b_pooled(), "", b_st, &g);
        footer.push(vec![StyledText::styled("Success", Style::Bold), ca, cb, dp]);
    } else {
        let na = rate_cell(None, CellEvidence::None, Some(Style::Default), &g);
        footer.push(vec![
            StyledText::styled("Success", Style::Bold),
            na.clone(),
            na,
            StyledText::styled("no task measured on both sides", Style::Dim),
        ]);
    }

    let (ua, ub) = (&comp.a_usage, &comp.b_usage);
    let cpair = |u: &UsageTotals, tok: bool, tool: bool| -> StyledText {
        let (v, e): (f64, Option<f64>) = if tool {
            (u.tool_seconds, u.tool_per_attempt())
        } else if tok {
            (
                u.total_tokens() as f64,
                u.tokens_per_attempt().map(|x| x as f64),
            )
        } else {
            (u.wall_seconds, u.wall_per_attempt())
        };
        let main = if tok { fmt_tokens(v) } else { fmt_duration(v) };
        let mut t = StyledText::plain(pad_left(&main, RATE_W));
        if let Some(each) = e {
            let et = if tok {
                fmt_tokens(each)
            } else {
                format!("{each:.1}s")
            };
            t.push(format!("  {et} each"), Style::Dim);
        }
        t
    };

    if ua.tokens_reported && ub.tokens_reported {
        let rel = fmt_relative(
            ua.total_tokens() as f64,
            ub.total_tokens() as f64,
            Some(&fmt_tokens),
            &g,
        );
        footer.push(vec![
            StyledText::styled("Tokens", Style::Bold),
            cpair(ua, true, false),
            cpair(ub, true, false),
            rel,
        ]);
    }
    let wall_rel = fmt_relative(ua.wall_seconds, ub.wall_seconds, Some(&fmt_duration), &g);
    footer.push(vec![
        StyledText::styled("Wall", Style::Bold),
        cpair(ua, false, false),
        cpair(ub, false, false),
        wall_rel,
    ]);
    if ua.tool_timed_attempts > 0 && ub.tool_timed_attempts > 0 {
        let tool_rel = fmt_relative(
            ua.tool_seconds,
            ub.tool_seconds,
            Some(&fmt_tool_duration),
            &g,
        );
        footer.push(vec![
            StyledText::styled("Tools", Style::Bold),
            cpair(ua, false, true),
            cpair(ub, false, true),
            tool_rel,
        ]);
    }

    sections.push(render_box_table(&cols, &rows, &footer, opts));

    // Section 3: Secondary metrics (verbose only)
    if verbose {
        sections.push(format_heading(
            "Secondary metrics",
            &format!("{a_head} {} {b_head} · from the same outcomes", g.to),
            opts,
        ));
        let sec_cols = [
            TableColumn::left("Task"),
            TableColumn::left("pass@k"),
            TableColumn::left("pass^k"),
        ];
        let sec_rows: Vec<Vec<StyledText>> = comp
            .matched
            .iter()
            .filter(|t| !t.probe())
            .map(|t| {
                let ac = t.a_counts();
                let bc = t.b_counts();
                let pa = format!(
                    "{} {} {}",
                    fmt_score(ac.pass_at_k(), false, &g),
                    g.to,
                    fmt_score(bc.pass_at_k(), false, &g)
                );
                let ph = format!(
                    "{} {} {}",
                    fmt_score(ac.pass_hat_k(), false, &g),
                    g.to,
                    fmt_score(bc.pass_hat_k(), false, &g)
                );
                vec![
                    StyledText::plain(&t.task_name),
                    StyledText::styled(pa, Style::Dim),
                    StyledText::styled(ph, Style::Dim),
                ]
            })
            .collect();
        sections.push(render_box_table(&sec_cols, &sec_rows, &[], opts));
    }

    // Section 4: Activation diff (conditional)
    let both = comp.activation_comparable();
    if let (Some(a_avg), Some(b_avg)) = (
        comp.a_matched_activation_avg(),
        comp.b_matched_activation_avg(),
    ) {
        let all_unchanged = both
            .iter()
            .all(|t| t.activation_delta.is_none_or(|d| d.abs() < 1e-12));
        if all_unchanged {
            sections.push(format_heading(
                "Activation",
                &format!(
                    "{} on both sides {} unchanged on {}",
                    fmt_score(Some(a_avg), false, &g),
                    g.sep,
                    plural(both.len(), "task")
                ),
                opts,
            ));
        } else {
            sections.push(format_heading(
                "Activation",
                "per task · a separate scoreboard from success",
                opts,
            ));
            let a_cols = [
                TableColumn::left("Task"),
                TableColumn::right(a_head),
                TableColumn::right(b_head),
                TableColumn::right(g.delta),
            ];
            let a_rows: Vec<Vec<StyledText>> = both
                .iter()
                .map(|t| {
                    let (st, dp) = delta_pair(
                        t.activation_delta,
                        Some(t.activation_regression),
                        Style::Default,
                    );
                    vec![
                        StyledText::plain(&t.task_name),
                        StyledText::plain(fmt_score(t.a_activation, false, &g)),
                        StyledText::styled(fmt_score(t.b_activation, false, &g), st),
                        dp,
                    ]
                })
                .collect();
            let (b_st, dt) = delta_pair(comp.aggregate_activation_delta(), None, Style::Bold);
            let a_foot = vec![vec![
                StyledText::styled("Activation", Style::Bold),
                StyledText::styled(fmt_score(Some(a_avg), false, &g), Style::Bold),
                StyledText::styled(fmt_score(Some(b_avg), false, &g), b_st),
                dt,
            ]];
            sections.push(render_box_table(&a_cols, &a_rows, &a_foot, opts));
        }
    }

    // Section 5: Comparison footnotes
    let mut notes: Vec<Note> = Vec::new();
    let regs = comp.regressions();
    if !regs.is_empty() {
        notes.push(Note {
            level: 0,
            glyph: g.down,
            label: plural(regs.len(), "regression"),
            body: StyledText::plain(regs.join(", ")),
            aside: String::new(),
        });
    }
    let act_regs = comp.activation_regressions();
    if !act_regs.is_empty() {
        notes.push(Note {
            level: 0,
            glyph: g.down,
            label: plural(act_regs.len(), "activation regression"),
            body: StyledText::plain(act_regs.join(", ")),
            aside: "the description stopped firing, not the body".to_string(),
        });
    }
    for w in &comp.warnings {
        let (h, tail) = match w.split_once(" — ") {
            Some((left, right)) => (left, right),
            None => (w.as_str(), ""),
        };
        let head = WARNING_HEADS
            .iter()
            .find_map(|&(prefix, short)| h.starts_with(prefix).then_some(short))
            .unwrap_or(h);
        notes.push(Note {
            level: 1,
            glyph: g.warn,
            label: head.to_string(),
            body: StyledText::empty(),
            aside: tail.to_string(),
        });
    }
    for d in &comp.skill_drift {
        if d.source_kind != "git" {
            notes.push(Note {
                level: 2,
                glyph: g.sep,
                label: format!("{} edited", d.name),
                body: StyledText::plain(format!("{} {} {}", d.a_ref, g.to, d.b_ref)),
                aside: "path source · the change under test".to_string(),
            });
        }
    }
    let unm = comp.unmeasured();
    if !unm.is_empty() {
        notes.push(Note {
            level: 1,
            glyph: g.unusable,
            label: format!("{} unmeasured", unm.len()),
            body: StyledText::plain(unm.join(", ")),
            aside: "excluded from the success average".to_string(),
        });
    }
    let mut sides: Vec<StyledText> = Vec::new();
    for (lbl, items) in [("A", &comp.unmatched_a), ("B", &comp.unmatched_b)] {
        if !items.is_empty() {
            let mut t = StyledText::styled(format!("only in {lbl}: "), Style::Dim);
            t.push(items.join(", "), Style::Default);
            sides.push(t);
        }
    }
    if !sides.is_empty() {
        notes.push(Note {
            level: 2,
            glyph: g.sep,
            label: "unmatched".to_string(),
            body: join_styled(sides, "   ", ""),
            aside: String::new(),
        });
    }

    if let Some(rendered_notes) = render_notes(notes, opts) {
        sections.push(rendered_notes);
    }

    sections.push(String::new());
    sections.join("\n")
}

/// Render a two-run comparison report using UTF-8 glyphs and the requested `color` mode.
pub fn format_comparison(comp: &RunComparison, verbose: bool, color: bool) -> String {
    format_comparison_with(comp, verbose, &RenderOptions::with_color(color))
}

/// Print a two-run comparison report to stdout.
pub fn print_comparison(comp: &RunComparison, verbose: bool) {
    let opts = RenderOptions::auto();
    print!("{}", format_comparison_with(comp, verbose, &opts));
}

// ---------------------------------------------------------------------------
// JSON serialization helpers
// ---------------------------------------------------------------------------

/// Serialize a [`RunComparison`] (including all computed fields) as 2-space indented JSON.
pub fn comparison_to_json(comp: &RunComparison) -> String {
    serde_json::to_string_pretty(comp).expect("RunComparison JSON serialization cannot fail")
}

/// Serialize a [`RunResults`] with top-level derived `"usage_totals"` as 2-space indented JSON.
pub fn report_to_json(results: &RunResults) -> String {
    let mut val = serde_json::to_value(results).expect("RunResults JSON serialization cannot fail");
    if let Some(map) = val.as_object_mut() {
        let usage = serde_json::to_value(results.usage()).expect("UsageTotals JSON serialization");
        map.insert("usage_totals".to_string(), usage);
    }
    serde_json::to_string_pretty(&val).expect("RunResults pretty JSON cannot fail")
}
