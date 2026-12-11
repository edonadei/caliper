//! `caliper compare` subcommand (diffing two saved runs A vs B).

use std::fs;
use std::io::{self, Write};

use caliper_domain::diff_runs;
use caliper_runtime::RunStore;
use clap::Args;

use crate::commands::diagnosis::{py_repr, render_diagnosis_to, CliError, CommandError, ExitCode};
use crate::commands::report::{resolve_run, OutputFormat};
use crate::reporter::{comparison_to_json, format_comparison_with, RenderOptions};

/// CLI arguments for `caliper compare`.
#[derive(Debug, Clone, Args)]
pub struct CompareArgs {
    /// Run A: spec name or results JSON
    pub a: String,

    /// Run B: spec name or results JSON
    pub b: String,

    /// Output format: table or json
    #[arg(long = "format", short = 'f', value_enum, default_value_t = OutputFormat::Table)]
    pub format: OutputFormat,

    /// Show pass@k/pass^k
    #[arg(long = "verbose", short = 'v')]
    pub verbose: bool,
}

/// Execute `caliper compare` with explicit store, writer, and render options.
pub fn compare_with(
    args: &CompareArgs,
    store: &RunStore,
    out: &mut dyn Write,
    opts: &RenderOptions,
) -> ExitCode {
    let run_result = (|| -> Result<(), CliError> {
        let a_path = resolve_run(store, &args.a, None, false)?;
        let b_path = resolve_run(store, &args.b, None, false)?;

        let a_canon = fs::canonicalize(&a_path).unwrap_or_else(|_| a_path.clone());
        let b_canon = fs::canonicalize(&b_path).unwrap_or_else(|_| b_path.clone());
        if a_canon == b_canon {
            // Hard stop on self-diff (docs/adr/0014).
            let ex = store.spec_dir("<spec>").join("<timestamp>.json");
            let stem = a_path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            let msg = format!(
                "{} and {} are the same run ({stem}).\n\nA bare spec name always resolves to that spec's latest run, so naming one twice diffs a run against itself — every delta zero, nothing flagged. Name two distinct runs; address the older side by its path:\n  caliper compare {} {}",
                py_repr(&args.a),
                py_repr(&args.b),
                ex.display(),
                args.b,
            );
            return Err(CommandError::bad_input_titled(msg, "Refusing to compare").into());
        }

        let res_a = RunStore::load(&a_path)?;
        let res_b = RunStore::load(&b_path)?;
        let comp = diff_runs(&res_a, &res_b)?;

        match args.format {
            OutputFormat::Json => {
                let _ = writeln!(out, "{}", comparison_to_json(&comp));
            }
            OutputFormat::Table => {
                let _ = write!(out, "{}", format_comparison_with(&comp, args.verbose, opts));
            }
        }
        Ok(())
    })();

    match run_result {
        Ok(()) => ExitCode::Ok,
        Err(err) => render_diagnosis_to(&err, out, opts),
    }
}

/// Entrypoint for `caliper compare`.
pub fn compare_cmd(args: &CompareArgs) -> ExitCode {
    let store = RunStore::discover(None);
    let mut stdout = io::stdout();
    compare_with(args, &store, &mut stdout, &RenderOptions::auto())
}
