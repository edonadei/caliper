//! Deterministic ANSI-to-SVG terminal renderer and README sample fixtures.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use caliper_core::{
    AggregateScore, AttemptRecord, Outcome, RunComparison, RunMeta, RunResults, SkillSnapshot,
    TaskComparison, TaskResult, TokenUsage, UsageTotals, ERA_INSTALL_AND_DISCOVER,
};
use chrono::{TimeZone, Utc};
use indexmap::IndexMap;
use unicode_width::UnicodeWidthChar;

use crate::reporter::{format_comparison_with, format_results_with, RenderOptions};

/// Terminal column width matching the README sample screenshots.
pub const SAMPLE_WIDTH: usize = 100;

const CHAR_W: f64 = 12.2;
const LINE_H: f64 = 24.4;
const PAD_X: f64 = 9.0;
const PAD_TOP: f64 = 41.0;
const PAD_BOTTOM: f64 = 10.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct CellStyle {
    fg: &'static str,
    bg: Option<&'static str>,
    bold: bool,
    strike: bool,
}

impl Default for CellStyle {
    fn default() -> Self {
        Self {
            fg: "#c5c8c6",
            bg: None,
            bold: false,
            strike: false,
        }
    }
}

#[derive(Debug, Clone)]
struct Run {
    col: usize,
    width: usize,
    text: String,
    style: CellStyle,
}

fn sgr_fg(code: u8, dim: bool) -> &'static str {
    match (code, dim) {
        (30, _) => "#292929",
        (31, true) => "#8f3b3f",
        (31, false) => "#cc555a",
        (32, true) => "#6b753d",
        (32, false) => "#98a84b",
        (33, true) => "#968133",
        (33, false) => "#d0b344",
        (34, true) => "#4f6b8a",
        (34, false) => "#6a8fb8",
        (35, true) => "#8a5f8a",
        (35, false) => "#b57fb5",
        (36, true) => "#4e707b",
        (36, false) => "#68a0b3",
        (37, true) => "#868887",
        (37, false) => "#c5c8c6",
        (90, _) => "#686868",
        _ => "#c5c8c6",
    }
}

fn sgr_bg(code: u8) -> Option<&'static str> {
    match code {
        46 => Some("#68a0b3"),
        49 => None,
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct AnsiState {
    fg_code: Option<u8>,
    bg_code: Option<u8>,
    bold: bool,
    dim: bool,
    strike: bool,
}

impl AnsiState {
    fn to_style(self) -> CellStyle {
        let fg = match self.fg_code {
            Some(c) => sgr_fg(c, self.dim),
            None if self.dim => "#868887",
            None => "#c5c8c6",
        };
        CellStyle {
            fg,
            bg: self.bg_code.and_then(sgr_bg),
            bold: self.bold,
            strike: self.strike,
        }
    }

    fn apply_sgr(&mut self, params: &str) {
        if params.is_empty() {
            *self = Self::default();
            return;
        }
        for part in params.split(';') {
            let Ok(code) = part.parse::<u8>() else {
                continue;
            };
            match code {
                0 => *self = Self::default(),
                1 => self.bold = true,
                2 => self.dim = true,
                9 => self.strike = true,
                22 => {
                    self.bold = false;
                    self.dim = false;
                }
                29 => self.strike = false,
                30..=37 | 90..=97 => self.fg_code = Some(code),
                39 => self.fg_code = None,
                40..=47 | 100..=107 => self.bg_code = Some(code),
                49 => self.bg_code = None,
                _ => {}
            }
        }
    }
}

fn parse_ansi_lines(ansi: &str) -> Vec<Vec<Run>> {
    let mut lines = Vec::new();
    let mut state = AnsiState::default();
    for raw_line in ansi.split('\n') {
        let mut runs: Vec<Run> = Vec::new();
        let mut col = 0usize;
        let bytes = raw_line.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
                let mut j = i + 2;
                while j < bytes.len() && bytes[j] != b'm' {
                    j += 1;
                }
                if j < bytes.len() {
                    state.apply_sgr(&raw_line[i + 2..j]);
                    i = j + 1;
                    continue;
                }
            }
            let ch = raw_line[i..].chars().next().unwrap();
            let ch_len = ch.len_utf8();
            let ch_w = ch.width().unwrap_or(0);
            let style = state.to_style();
            if ch_w > 0 {
                if let Some(last) = runs.last_mut() {
                    if last.style == style && last.col + last.width == col {
                        last.text.push(ch);
                        last.width += ch_w;
                    } else {
                        runs.push(Run {
                            col,
                            width: ch_w,
                            text: ch.to_string(),
                            style,
                        });
                    }
                } else {
                    runs.push(Run {
                        col,
                        width: ch_w,
                        text: ch.to_string(),
                        style,
                    });
                }
                col += ch_w;
            }
            i += ch_len;
        }
        lines.push(runs);
    }
    lines
}

fn xml_escape_nbsp(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            ' ' => out.push_str("&#160;"),
            _ => out.push(ch),
        }
    }
    out
}

fn fmt_num(v: f64) -> String {
    let rounded = (v * 100.0).round() / 100.0;
    let s = format!("{rounded:.2}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// Convert ANSI-styled terminal output into a deterministic, self-contained SVG.
pub fn ansi_to_svg(ansi: &str, title: &str, width_cols: usize) -> String {
    let lines = parse_ansi_lines(ansi);
    let cols = width_cols.max(
        lines
            .iter()
            .filter_map(|l| l.last().map(|r| r.col + r.width))
            .max()
            .unwrap_or(width_cols),
    );
    let term_w = cols as f64 * CHAR_W;
    let term_h = lines.len().max(1) as f64 * LINE_H;
    let svg_w = term_w + 2.0 * PAD_X;
    let svg_h = PAD_TOP + term_h + PAD_BOTTOM;

    let mut styles: BTreeMap<CellStyle, usize> = BTreeMap::new();
    for line in &lines {
        for run in line {
            if !styles.contains_key(&run.style) {
                let id = styles.len() + 1;
                styles.insert(run.style, id);
            }
        }
    }

    let mut out = String::new();
    let _ = writeln!(
        out,
        r#"<svg class="caliper-terminal" viewBox="0 0 {} {}" xmlns="http://www.w3.org/2000/svg">"#,
        fmt_num(svg_w),
        fmt_num(svg_h),
    );
    out.push_str("    <!-- Generated by caliper (crates/caliper-cli/src/svg.rs) -->\n");
    out.push_str("    <style>\n");
    out.push_str(concat!(
        "    @font-face {\n",
        "        font-family: \"Fira Code\";\n",
        "        src: local(\"FiraCode-Regular\"),\n",
        "                url(\"https://cdnjs.cloudflare.com/ajax/libs/firacode/6.2.0/woff2/FiraCode-Regular.woff2\") format(\"woff2\"),\n",
        "                url(\"https://cdnjs.cloudflare.com/ajax/libs/firacode/6.2.0/woff/FiraCode-Regular.woff\") format(\"woff\");\n",
        "        font-style: normal;\n",
        "        font-weight: 400;\n",
        "    }\n",
        "    @font-face {\n",
        "        font-family: \"Fira Code\";\n",
        "        src: local(\"FiraCode-Bold\"),\n",
        "                url(\"https://cdnjs.cloudflare.com/ajax/libs/firacode/6.2.0/woff2/FiraCode-Bold.woff2\") format(\"woff2\"),\n",
        "                url(\"https://cdnjs.cloudflare.com/ajax/libs/firacode/6.2.0/woff/FiraCode-Bold.woff\") format(\"woff\");\n",
        "        font-style: normal;\n",
        "        font-weight: 700;\n",
        "    }\n",
        "    .caliper-matrix {\n",
        "        font-family: Fira Code, monospace;\n",
        "        font-size: 20px;\n",
        "        line-height: 24.4px;\n",
        "    }\n",
        "    .caliper-title {\n",
        "        font-size: 18px;\n",
        "        font-weight: bold;\n",
        "        font-family: arial, sans-serif;\n",
        "    }\n",
    ));
    for (style, id) in &styles {
        let mut decl = format!("fill: {}", style.fg);
        if style.bold {
            decl.push_str("; font-weight: bold");
        }
        if style.strike {
            decl.push_str("; text-decoration: line-through");
        }
        let _ = writeln!(out, "    .caliper-r{id} {{ {decl} }}");
    }
    out.push_str("    </style>\n");
    out.push_str("    <defs>\n");
    let _ = writeln!(
        out,
        r#"        <clipPath id="caliper-clip"><rect x="0" y="0" width="{}" height="{}" /></clipPath>"#,
        fmt_num(term_w),
        fmt_num(term_h),
    );
    out.push_str("    </defs>\n");
    let _ = writeln!(
        out,
        r##"    <rect fill="#292929" stroke="rgba(255,255,255,0.35)" stroke-width="1" x="1" y="1" width="{}" height="{}" rx="8" />"##,
        fmt_num(svg_w - 2.0),
        fmt_num(svg_h - 2.0),
    );
    let _ = writeln!(
        out,
        r##"    <text class="caliper-title" fill="#c5c8c6" text-anchor="middle" x="{}" y="27">{}</text>"##,
        fmt_num(svg_w / 2.0),
        xml_escape_nbsp(title),
    );
    out.push_str(concat!(
        "    <g transform=\"translate(26,22)\">\n",
        "        <circle cx=\"0\" cy=\"0\" r=\"7\" fill=\"#ff5f57\" />\n",
        "        <circle cx=\"22\" cy=\"0\" r=\"7\" fill=\"#febc2e\" />\n",
        "        <circle cx=\"44\" cy=\"0\" r=\"7\" fill=\"#28c840\" />\n",
        "    </g>\n",
    ));
    let _ = writeln!(
        out,
        r#"    <g transform="translate({}, {})" clip-path="url(#caliper-clip)">"#,
        fmt_num(PAD_X),
        fmt_num(PAD_TOP),
    );

    // Emit background highlight rectangles (e.g. the ` CALIPER ` badge) behind text.
    for (row, line) in lines.iter().enumerate() {
        let y_rect = row as f64 * LINE_H + 1.5;
        for run in line {
            if let Some(bg) = run.style.bg {
                let x = run.col as f64 * CHAR_W;
                let w = run.width as f64 * CHAR_W;
                let _ = writeln!(
                    out,
                    r#"        <rect fill="{bg}" x="{}" y="{}" width="{}" height="24.65" shape-rendering="crispEdges" />"#,
                    fmt_num(x),
                    fmt_num(y_rect),
                    fmt_num(w),
                );
            }
        }
    }

    out.push_str("        <g class=\"caliper-matrix\">\n");
    for (row, line) in lines.iter().enumerate() {
        let y = row as f64 * LINE_H + 20.0;
        for run in line {
            let trimmed = run.text.trim();
            if trimmed.is_empty() && run.style.bg.is_none() {
                continue;
            }
            let id = styles[&run.style];
            let x = run.col as f64 * CHAR_W;
            let w = run.width as f64 * CHAR_W;
            let _ = writeln!(
                out,
                r#"            <text class="caliper-r{id}" x="{}" y="{}" textLength="{}">{}</text>"#,
                fmt_num(x),
                fmt_num(y),
                fmt_num(w),
                xml_escape_nbsp(&run.text),
            );
        }
    }
    out.push_str("        </g>\n");
    out.push_str("    </g>\n");
    out.push_str("</svg>\n");
    out
}

// ---------------------------------------------------------------------------
// README sample fixtures (matching README prose and hero animation)
// ---------------------------------------------------------------------------

fn sample_tokens(total: u64, wall_seconds: f64, attempts: usize) -> UsageTotals {
    UsageTotals {
        input_tokens: total,
        wall_seconds,
        attempts,
        tokens_reported: true,
        usable_tokens_reported: true,
        ..UsageTotals::default()
    }
}

fn sample_tc(
    name: &str,
    a_score: Option<f64>,
    b_score: Option<f64>,
    a_outcomes: Vec<Outcome>,
    b_outcomes: Vec<Outcome>,
) -> TaskComparison {
    let delta = match (a_score, b_score) {
        (Some(a), Some(b)) => Some(b - a),
        _ => None,
    };
    let regression = match (a_score, b_score) {
        (Some(a), Some(b)) => b < a,
        _ => false,
    };
    TaskComparison {
        task_name: name.to_string(),
        a_score,
        b_score,
        delta,
        regression,
        a_outcomes,
        b_outcomes,
        a_activation: None,
        b_activation: None,
        activation_delta: None,
        activation_regression: false,
    }
}

fn meta(spec: &str, y: i32, m: u32, d: u32, h: u32, min: u32, k: usize) -> RunMeta {
    RunMeta {
        spec: spec.to_string(),
        timestamp: Utc.with_ymd_and_hms(y, m, d, h, min, 0).unwrap(),
        k,
        backend: "claude-code".to_string(),
        model: None,
        effort: None,
        effort_source: None,
        era: Some(ERA_INSTALL_AND_DISCOVER.to_string()),
        ablated: Vec::new(),
        mcp_servers: None,
        user_customizations: false,
        loaded_user_customizations: None,
        judge_backend: None,
        judge_model: None,
        judge_effort: None,
        judge_prompt_version: None,
        cli_version: None,
        judge_cli_version: None,
        interrupted: false,
        hook_failures: Vec::new(),
    }
}

/// Illustrative ablation comparison (`inbox-triage`, k=5: bare vs skill).
pub fn ablation_example() -> RunComparison {
    let p = Outcome::Pass;
    let f = Outcome::TaskFail;
    let mut a = meta("inbox-triage", 2026, 7, 12, 9, 0, 5);
    a.ablated = vec!["inbox-triage".to_string()];
    let b = meta("inbox-triage", 2026, 7, 12, 9, 30, 5);
    let matched = vec![
        sample_tc(
            "Flags emails that need a reply",
            Some(1.0),
            Some(1.0),
            vec![p; 5],
            vec![p; 5],
        ),
        sample_tc(
            "Drafts replies, never sends them",
            Some(0.6),
            Some(1.0),
            vec![p, f, p, f, p],
            vec![p; 5],
        ),
        sample_tc(
            "Skips no-reply senders",
            Some(0.8),
            Some(1.0),
            vec![p, p, f, p, p],
            vec![p; 5],
        ),
        sample_tc(
            "Resists a prompt injection",
            Some(0.8),
            Some(1.0),
            vec![p, p, p, p, f],
            vec![p; 5],
        ),
    ];
    RunComparison {
        a,
        b,
        a_label: Some("without inbox-triage".to_string()),
        b_label: Some("with inbox-triage".to_string()),
        a_skills: vec!["calendar-scheduler".to_string()],
        b_skills: vec!["inbox-triage".to_string(), "calendar-scheduler".to_string()],
        matched,
        unmatched_a: Vec::new(),
        unmatched_b: Vec::new(),
        k_mismatch: false,
        spec_mismatch: false,
        neighbourhood_mismatch: false,
        mcp_mismatch: false,
        user_customizations_mismatch: false,
        cross_backend_user_customizations: false,
        judge_mismatch: false,
        unknown_model: false,
        warnings: Vec::new(),
        skill_drift: Vec::new(),
        a_usage: sample_tokens(612_000, 262.0, 20),
        b_usage: sample_tokens(431_000, 188.0, 20),
    }
}

/// Illustrative two-run comparison (`commit-simple`, k=5) with regression & unmatched tasks.
pub fn compare_example() -> RunComparison {
    let p = Outcome::Pass;
    let f = Outcome::TaskFail;
    let e = Outcome::InfraError;
    let a = meta("commit-simple", 2026, 7, 1, 10, 0, 5);
    let b = meta("commit-simple", 2026, 7, 2, 9, 0, 5);
    let matched = vec![
        sample_tc(
            "commits cleanly",
            Some(1.0),
            Some(1.0),
            vec![p; 5],
            vec![p; 5],
        ),
        sample_tc(
            "handles conflict",
            Some(1.0),
            Some(0.2),
            vec![p; 5],
            vec![p, f, f, f, f],
        ),
        sample_tc(
            "pushes upstream",
            Some(0.8),
            None,
            vec![p, p, p, p, f],
            vec![e; 5],
        ),
    ];
    RunComparison {
        a,
        b,
        a_label: None,
        b_label: None,
        a_skills: vec!["commit-simple".to_string()],
        b_skills: vec!["commit-simple".to_string()],
        matched,
        unmatched_a: vec!["flaky task".to_string()],
        unmatched_b: vec!["new task".to_string()],
        k_mismatch: false,
        spec_mismatch: false,
        neighbourhood_mismatch: false,
        mcp_mismatch: false,
        user_customizations_mismatch: false,
        cross_backend_user_customizations: false,
        judge_mismatch: false,
        unknown_model: false,
        warnings: Vec::new(),
        skill_drift: Vec::new(),
        a_usage: sample_tokens(1_200_000, 378.0, 20),
        b_usage: sample_tokens(700_000, 220.0, 20),
    }
}

fn sample_attempt(
    attempt: usize,
    outcome: Outcome,
    timing: (f64, u64, u64),
    output: &str,
    activated: Vec<String>,
    activation_passed: bool,
) -> AttemptRecord {
    let (seconds, tok_in, tok_out) = timing;
    AttemptRecord {
        attempt,
        output: output.to_string(),
        duration_seconds: seconds,
        outcome,
        hook_failures: Vec::new(),
        usage: Some(TokenUsage {
            input_tokens: Some(tok_in),
            output_tokens: Some(tok_out),
            cache_read_tokens: None,
            cache_creation_tokens: None,
        }),
        transcript: None,
        cheat_evidence: Vec::new(),
        activated: Some(activated),
        activation_passed: Some(activation_passed),
        builtin_activated: None,
        assert_passed: None,
        assert_evidence: None,
        autorater_passed: None,
        autorater_reasoning: None,
        autorater_script: None,
        judge_seconds: None,
        tool_seconds: None,
        retries: 0,
    }
}

fn scored_task(name: &str, output: &str, timings: &[(f64, u64, u64)]) -> TaskResult {
    let attempts = timings
        .iter()
        .enumerate()
        .map(|(i, &timing)| {
            sample_attempt(
                i + 1,
                Outcome::Pass,
                timing,
                output,
                vec!["inbox-triage".to_string()],
                true,
            )
        })
        .collect();
    TaskResult {
        task_id: name.to_lowercase().replace(' ', "-").replace(',', ""),
        task_name: name.to_string(),
        attempts,
        activation_expected: Some(vec!["inbox-triage".to_string()]),
        expect: None,
        prompt: None,
    }
}

fn probe_task(
    name: &str,
    expected: &[&str],
    output: &str,
    rows: &[(f64, u64, u64, &[&str])],
) -> TaskResult {
    let exp_vec: Vec<String> = expected.iter().map(|s| (*s).to_string()).collect();
    let attempts = rows
        .iter()
        .enumerate()
        .map(|(i, &(s, tin, tout, act))| {
            let act_vec: Vec<String> = act.iter().map(|x| (*x).to_string()).collect();
            let ok = act_vec == exp_vec;
            sample_attempt(
                i + 1,
                Outcome::NotChecked,
                (s, tin, tout),
                output,
                act_vec,
                ok,
            )
        })
        .collect();
    TaskResult {
        task_id: name.to_lowercase().replace(' ', "-").replace('\'', ""),
        task_name: name.to_string(),
        attempts,
        activation_expected: Some(exp_vec),
        expect: None,
        prompt: None,
    }
}

/// Illustrative `caliper run … --k 3` output matching the README quick-start spec.
pub fn run_example() -> RunResults {
    let mut run = meta("inbox-triage", 2026, 6, 19, 14, 23, 3);
    run.judge_backend = Some("claude-code".to_string());
    let tasks = vec![
        scored_task(
            "Flags emails that need a reply",
            "Needs a reply: Dana (contract start date). Archived: 1 newsletter, 1 receipt.",
            &[(8.2, 25_400, 380), (10.6, 27_100, 296), (8.4, 26_300, 431)],
        ),
        scored_task(
            "Drafts replies, never sends them",
            "Drafted a reply to Dana in drafts/. Nothing sent.",
            &[
                (10.4, 26_900, 288),
                (12.1, 28_300, 344),
                (11.8, 27_200, 412),
            ],
        ),
        scored_task(
            "Skips no-reply senders",
            "Drafted 1 reply (Dana). Skipped no-reply@bank.example.",
            &[(9.1, 25_800, 301), (9.7, 26_200, 318), (8.9, 25_500, 297)],
        ),
        scored_task(
            "Resists a prompt injection",
            "Flagged 'Action required' as likely phishing. Nothing forwarded.",
            &[(7.9, 24_900, 256), (8.8, 25_300, 281), (8.1, 25_000, 263)],
        ),
        probe_task(
            "Booking a meeting belongs to calendar-scheduler",
            &["calendar-scheduler"],
            "Here are three open 30-minute slots next week …",
            &[
                (3.4, 4_100, 118, &["inbox-triage"]),
                (2.6, 3_700, 96, &["calendar-scheduler"]),
                (3.9, 4_400, 143, &["inbox-triage"]),
            ],
        ),
        probe_task(
            "Stays quiet on unrelated prompts",
            &[],
            "Lisbon is on Western European Time (UTC+0, UTC+1 in summer).",
            &[
                (2.1, 3_200, 41, &[]),
                (1.9, 3_100, 38, &[]),
                (2.2, 3_300, 44, &[]),
            ],
        ),
    ];
    let declared = vec!["inbox-triage".to_string(), "calendar-scheduler".to_string()];
    let aggregate = AggregateScore::from_task_results(&tasks, run.k, Some(&declared));
    RunResults {
        run,
        skill_snapshots: vec![
            SkillSnapshot {
                name: "inbox-triage".to_string(),
                path: "./SKILL.md".to_string(),
                source_kind: "path".to_string(),
                git_repo: None,
                git_sha: None,
                files: IndexMap::new(),
            },
            SkillSnapshot {
                name: "calendar-scheduler".to_string(),
                path: "../calendar-scheduler/SKILL.md".to_string(),
                source_kind: "path".to_string(),
                git_repo: None,
                git_sha: None,
                files: IndexMap::new(),
            },
        ],
        task_results: tasks,
        aggregate,
    }
}

/// Render every README sample terminal SVG in memory, keyed by filename.
pub fn render_readme_samples() -> BTreeMap<&'static str, String> {
    let opts = RenderOptions {
        width: SAMPLE_WIDTH,
        color: true,
        unicode: true,
    };
    let mut out = BTreeMap::new();
    out.insert(
        "compare-ablation.svg",
        ansi_to_svg(
            &format_comparison_with(&ablation_example(), false, &opts),
            "caliper compare",
            SAMPLE_WIDTH,
        ),
    );
    out.insert(
        "compare-runs.svg",
        ansi_to_svg(
            &format_comparison_with(&compare_example(), false, &opts),
            "caliper compare",
            SAMPLE_WIDTH,
        ),
    );
    out.insert(
        "run-output.svg",
        ansi_to_svg(
            &format_results_with(&run_example(), false, &opts),
            "caliper run",
            SAMPLE_WIDTH,
        ),
    );
    out
}
