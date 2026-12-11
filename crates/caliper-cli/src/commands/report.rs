//! `caliper report` subcommand and shared run-resolution helper.

use std::io::{self, Write};
use std::path::PathBuf;

use caliper_runtime::RunStore;
use clap::{Args, ValueEnum};

use crate::commands::diagnosis::{render_diagnosis_to, CliError, CommandError, ExitCode};
use crate::reporter::{format_results_with, report_to_json, RenderOptions};

/// Output format shared by `report`, `compare`, and `list`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum OutputFormat {
    #[default]
    Table,
    Json,
}

/// CLI arguments for `caliper report`.
#[derive(Debug, Clone, Args)]
pub struct ReportArgs {
    /// Spec name or path to results JSON
    pub spec_or_file: String,

    /// Specific run timestamp
    #[arg(long = "run")]
    pub run: Option<String>,

    /// Output format: table or json
    #[arg(long = "format", short = 'f', value_enum, default_value_t = OutputFormat::Table)]
    pub format: OutputFormat,

    /// Show reasoning and full outputs
    #[arg(long = "verbose", short = 'v')]
    pub verbose: bool,
}

/// Resolve a spec name or JSON path to an existing saved-run file in `store`.
pub fn resolve_run(
    store: &RunStore,
    reference: &str,
    run: Option<&str>,
    check: bool,
) -> Result<PathBuf, CliError> {
    if let Some(path) = store.resolve(reference, run) {
        return Ok(path);
    }
    if check {
        store.check()?;
    }
    Err(CommandError::bad_input(store.no_results(reference)).into())
}

/// Execute `caliper report` with explicit store, writer, and render options.
pub fn report_with(
    args: &ReportArgs,
    store: &RunStore,
    out: &mut dyn Write,
    opts: &RenderOptions,
) -> ExitCode {
    let run_result = (|| -> Result<(), CliError> {
        let path = resolve_run(store, &args.spec_or_file, args.run.as_deref(), true)?;
        let res = RunStore::load(&path)?;
        match args.format {
            OutputFormat::Json => {
                let _ = writeln!(out, "{}", report_to_json(&res));
            }
            OutputFormat::Table => {
                let _ = write!(out, "{}", format_results_with(&res, args.verbose, opts));
            }
        }
        Ok(())
    })();

    match run_result {
        Ok(()) => ExitCode::Ok,
        Err(err) => render_diagnosis_to(&err, out, opts),
    }
}

/// Entrypoint for `caliper report`.
pub fn report_cmd(args: &ReportArgs) -> ExitCode {
    let store = RunStore::discover(None);
    let mut stdout = io::stdout();
    report_with(args, &store, &mut stdout, &RenderOptions::auto())
}
