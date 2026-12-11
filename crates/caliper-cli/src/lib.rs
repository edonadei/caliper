//! Caliper CLI commands, rich terminal reporter, and anonymous opt-out telemetry.

pub mod cli;
pub mod commands;
pub mod reporter;
pub mod svg;
pub mod telemetry;

pub use cli::{dispatch, exit_code_for_clap_error, parse_from, run_from, Cli, Commands};
pub use commands::diagnosis::{
    diagnose, render_diagnosis, CliError, CommandError, Diagnosis, ExitCode,
};
pub use commands::engine::{check_assert_python, check_judge_cli, resolve_engine, Engine};
