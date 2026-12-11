//! Top-level `clap` CLI definition, exit-code contract, and telemetry dispatch.

use std::ffi::OsString;
use std::time::Instant;

use clap::error::ErrorKind;
use clap::{Parser, Subcommand};

use crate::commands::compare::{compare_cmd, CompareArgs};
use crate::commands::diagnosis::ExitCode;
use crate::commands::engine::resolve_engine;
use crate::commands::list::{list_cmd, ListArgs};
use crate::commands::login::{login_cmd, logout_cmd, LoginArgs, LogoutArgs};
use crate::commands::report::{report_cmd, ReportArgs};
use crate::commands::run::{run_cmd, RunArgs};
use crate::commands::telemetry::{telemetry_cmd, TelemetryArgs};
use crate::commands::validate::{validate_cmd, ValidateArgs};
use crate::telemetry;

/// Top-level `caliper` CLI parser.
#[derive(Debug, Parser)]
#[command(
    name = "caliper",
    version,
    about = "caliper — evaluate AI skills with confidence",
    subcommand_required = true,
    arg_required_else_help = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

/// All registered `caliper` subcommands.
#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Run an evaluation spec
    Run(RunArgs),

    /// Render saved evaluation results
    Report(ReportArgs),

    /// Diff two saved runs of the same eval (A vs B)
    Compare(CompareArgs),

    /// List evaluation specs and past runs
    List(ListArgs),

    /// Validate an evaluation spec file
    Validate(ValidateArgs),

    /// Sign in to ChatGPT so codex runs use your plan
    Login(LoginArgs),

    /// Sign out of ChatGPT
    Logout(LogoutArgs),

    /// Control anonymous CLI usage metrics (on by default; opt out here).
    Telemetry(TelemetryArgs),
}

/// Map a [`clap::Error`] kind to Caliper's exit-code contract.
///
/// Help/version exit `0`, bare `caliper` / `caliper telemetry` (`no_args_is_help`) exit `2`
/// matching Click's `NoArgsIsHelpError`, and all other usage/parse errors exit `1` (`BadInput`).
pub fn exit_code_for_clap_error(kind: ErrorKind) -> ExitCode {
    match kind {
        ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => ExitCode::Ok,
        ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand => ExitCode::CannotRun,
        _ => ExitCode::BadInput,
    }
}

/// Parse CLI arguments, rendering clap output and mapping exit codes per Caliper's contract.
pub fn parse_from<I, T>(args: I) -> Result<Cli, ExitCode>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    match Cli::try_parse_from(args) {
        Ok(cli) => Ok(cli),
        Err(err) => {
            let code = exit_code_for_clap_error(err.kind());
            let _ = err.print();
            Err(code)
        }
    }
}

/// Resolve the privacy-safe telemetry backend name for `run --model <target>`.
pub fn telemetry_backend_for_run(model: Option<&str>) -> Option<String> {
    resolve_engine(model, None).ok().map(|eng| eng.backend)
}

/// Dispatch a parsed [`Cli`] command, recording anonymous telemetry for all product commands.
pub fn dispatch(cli: Cli) -> ExitCode {
    match cli.command {
        // Opt-out controls never emit telemetry themselves.
        Commands::Telemetry(args) => telemetry_cmd(&args),
        other => {
            let started = Instant::now();
            let (name, model_arg, code) = match other {
                Commands::Run(args) => {
                    let model = args.model.clone();
                    let code = run_cmd(&args);
                    ("run", model, code)
                }
                Commands::Report(args) => ("report", None, report_cmd(&args)),
                Commands::Compare(args) => ("compare", None, compare_cmd(&args)),
                Commands::List(args) => ("list", None, list_cmd(&args)),
                Commands::Validate(args) => ("validate", None, validate_cmd(&args)),
                Commands::Login(args) => ("login", None, login_cmd(&args)),
                Commands::Logout(args) => ("logout", None, logout_cmd(&args)),
                Commands::Telemetry(_) => unreachable!(),
            };
            let elapsed = started.elapsed().as_secs_f64();
            let outcome = telemetry::outcome_from_exit_code(code.code());
            let backend = if name == "run" {
                telemetry_backend_for_run(model_arg.as_deref())
            } else {
                None
            };
            telemetry::record(name, outcome, elapsed, backend.as_deref(), None);
            code
        }
    }
}

/// Parse arguments and execute the CLI, returning Caliper's [`ExitCode`].
pub fn run_from<I, T>(args: I) -> ExitCode
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    match parse_from(args) {
        Ok(cli) => dispatch(cli),
        Err(code) => code,
    }
}
