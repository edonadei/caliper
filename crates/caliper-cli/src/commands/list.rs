//! `caliper list` subcommand for specs and saved runs.

use std::fs;
use std::io::{self, Write};
use std::path::Path;

use caliper_core::RunResults;
use caliper_runtime::RunStore;
use clap::Args;
use serde_json::{json, Value};

use crate::commands::diagnosis::{render_diagnosis_to, CliError, CommandError, ExitCode};
use crate::commands::report::OutputFormat;
use crate::reporter::{render_box_table, Glyphs, RenderOptions, Style, StyledText, TableColumn};

/// CLI arguments for `caliper list`.
#[derive(Debug, Clone, Args)]
pub struct ListArgs {
    /// Spec name to list runs for
    pub spec: Option<String>,

    /// Output format: table or json (json needs a spec)
    #[arg(long = "format", short = 'f', value_enum, default_value_t = OutputFormat::Table)]
    pub format: OutputFormat,
}

fn score_cell(results: &RunResults, g: &Glyphs) -> StyledText {
    let mut cell = if results.aggregate.measured() {
        StyledText::plain(format!("{:.1}%", results.aggregate.avg_score * 100.0))
    } else {
        StyledText::styled(g.rule, Style::Dim)
    };
    if results.run.interrupted {
        cell.push(" ", Style::Default);
        cell.push(g.unusable, Style::Yellow);
    }
    cell
}

fn try_load(path: &Path, out: &mut dyn Write, opts: &RenderOptions) -> Option<RunResults> {
    match RunStore::load(path) {
        Ok(res) => Some(res),
        Err(exc) => {
            let mut line = StyledText::styled("Skipping unreadable run:", Style::Yellow);
            line.push(" ", Style::Default);
            line.push(exc.to_string(), Style::Dim);
            let _ = writeln!(out, "{}", line.render(opts.color));
            None
        }
    }
}

fn print_table(
    cols: &[TableColumn],
    rows: &[Vec<StyledText>],
    loaded: &[Option<RunResults>],
    out: &mut dyn Write,
    opts: &RenderOptions,
) {
    let g = opts.glyphs();
    let _ = writeln!(out, "{}", render_box_table(cols, rows, &[], opts));
    let valid: Vec<&RunResults> = loaded.iter().flatten().collect();

    if valid.iter().any(|r| r.run.interrupted) {
        let mut line = StyledText::plain(" ");
        line.push(g.unusable, Style::Yellow);
        line.push(
            " stopped early: scored over fewer attempts than its k",
            Style::Dim,
        );
        let _ = writeln!(out, "{}", line.render(opts.color));
    }

    let unmeasured: Vec<&RunResults> = valid
        .into_iter()
        .filter(|r| !r.aggregate.measured())
        .collect();
    if !unmeasured.is_empty() {
        let mut reasons: Vec<&str> = Vec::new();
        if unmeasured.iter().any(|r| r.trigger_only()) {
            reasons.push("no execution checks");
        }
        if unmeasured.iter().any(|r| !r.trigger_only()) {
            reasons.push("no usable attempts");
        }
        let legend =
            StyledText::styled(format!(" {} {}", g.rule, reasons.join(" or ")), Style::Dim);
        let _ = writeln!(out, "{}", legend.render(opts.color));
    }
}

/// Execute `caliper list` with explicit store, writer, and render options.
pub fn list_with(
    args: &ListArgs,
    store: &RunStore,
    out: &mut dyn Write,
    opts: &RenderOptions,
) -> ExitCode {
    let g = opts.glyphs();
    let run_result = (|| -> Result<(), CliError> {
        store.check()?;

        if args.format == OutputFormat::Json && args.spec.is_none() {
            return Err(CommandError::bad_input(
                "JSON lists one spec's runs: caliper list <spec> --format json",
            )
            .into());
        }

        let Some(ref raw_spec) = args.spec else {
            let specs = store.specs()?;
            if specs.is_empty() {
                let mut line = StyledText::styled(
                    format!(
                        "No evaluation results under {}. Run ",
                        store.root().display()
                    ),
                    Style::Dim,
                );
                line.push("caliper run", Style::Bold);
                line.push(" first.", Style::Dim);
                let _ = writeln!(out, "{}", line.render(opts.color));
                return Ok(());
            }

            let mut rows: Vec<Vec<StyledText>> = Vec::new();
            let mut loaded: Vec<Option<RunResults>> = Vec::new();
            for name in specs {
                let s_runs = store.runs(&name);
                let Some(latest) = s_runs.last() else {
                    continue;
                };
                let res = try_load(latest, out, opts);
                let row = match &res {
                    None => {
                        let stem = latest
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("")
                            .to_string();
                        vec![
                            StyledText::plain(&name),
                            StyledText::plain(s_runs.len().to_string()),
                            StyledText::plain(stem),
                            StyledText::plain("?"),
                        ]
                    }
                    Some(r) => {
                        let stamp = r.run.timestamp.format("%Y-%m-%d %H:%M").to_string();
                        vec![
                            StyledText::plain(&name),
                            StyledText::plain(s_runs.len().to_string()),
                            StyledText::plain(stamp),
                            score_cell(r, &g),
                        ]
                    }
                };
                loaded.push(res);
                rows.push(row);
            }
            let cols = [
                TableColumn::left("Spec"),
                TableColumn::right("Runs"),
                TableColumn::left("Latest run"),
                TableColumn::right("success"),
            ];
            print_table(&cols, &rows, &loaded, out, opts);
            return Ok(());
        };

        let spec_name = RunStore::spec_ref(raw_spec);
        if !store.has_spec(&spec_name) {
            return Err(CommandError::bad_input(store.no_results(&spec_name)).into());
        }
        let runs = store.runs(&spec_name);

        if args.format == OutputFormat::Json {
            let mut data: Vec<Value> = Vec::with_capacity(runs.len());
            for path in runs {
                let stem = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string();
                let resolved = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                let path_str = resolved.to_string_lossy().into_owned();
                match RunStore::load(&path) {
                    Ok(res) => {
                        let sc = res.aggregate.measured().then_some(res.aggregate.avg_score);
                        data.push(json!({
                            "run": stem,
                            "path": path_str,
                            "k": res.run.k,
                            "tasks": res.task_results.len(),
                            "score": sc,
                            "ablated": res.run.ablated,
                            "interrupted": res.run.interrupted,
                        }));
                    }
                    Err(exc) => {
                        data.push(json!({
                            "run": stem,
                            "path": path_str,
                            "k": Value::Null,
                            "tasks": Value::Null,
                            "score": Value::Null,
                            "ablated": Value::Null,
                            "interrupted": Value::Null,
                            "error": exc.cause,
                        }));
                    }
                }
            }
            let rendered =
                serde_json::to_string_pretty(&data).expect("list JSON serialization cannot fail");
            let _ = writeln!(out, "{rendered}");
            return Ok(());
        }

        if runs.is_empty() {
            let msg = StyledText::styled(format!("No runs for {spec_name}."), Style::Dim);
            let _ = writeln!(out, "{}", msg.render(opts.color));
            return Ok(());
        }

        let loaded: Vec<Option<RunResults>> = runs.iter().map(|p| try_load(p, out, opts)).collect();
        let mut rows: Vec<Vec<StyledText>> = Vec::with_capacity(runs.len());
        for (path, res) in runs.iter().zip(loaded.iter()) {
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
            let row = match res {
                None => vec![
                    StyledText::plain("?"),
                    StyledText::plain("?"),
                    StyledText::plain("?"),
                    StyledText::styled("", Style::Yellow),
                    StyledText::styled(stem, Style::Dim),
                ],
                Some(r) => vec![
                    StyledText::plain(r.run.k.to_string()),
                    StyledText::plain(r.task_results.len().to_string()),
                    score_cell(r, &g),
                    StyledText::styled(r.run.ablated.join(", "), Style::Yellow),
                    StyledText::styled(stem, Style::Dim),
                ],
            };
            rows.push(row);
        }
        let cols = [
            TableColumn::right("k"),
            TableColumn::right("Tasks"),
            TableColumn::right("success"),
            TableColumn::left("ablated"),
            TableColumn::left("Run"),
        ];
        print_table(&cols, &rows, &loaded, out, opts);
        Ok(())
    })();

    match run_result {
        Ok(()) => ExitCode::Ok,
        Err(err) => render_diagnosis_to(&err, out, opts),
    }
}

/// Entrypoint for `caliper list`.
pub fn list_cmd(args: &ListArgs) -> ExitCode {
    let store = RunStore::discover(None);
    let mut stdout = io::stdout();
    list_with(args, &store, &mut stdout, &RenderOptions::auto())
}
