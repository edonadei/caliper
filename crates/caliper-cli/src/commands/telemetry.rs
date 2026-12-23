//! Opt-in controls (`caliper telemetry status|enable|disable`).
//!
//! These commands never emit telemetry themselves.

use std::io::{self, Write};
use std::path::PathBuf;

use caliper_core::config_home;
use clap::{Args, Subcommand};

use crate::commands::diagnosis::{render_diagnosis_to, CommandError, ExitCode};
use crate::reporter::RenderOptions;
use crate::telemetry;

/// CLI arguments for `caliper telemetry`.
#[derive(Debug, Clone, Args)]
#[command(
    about = "Control anonymous CLI usage metrics (off by default; opt in here).",
    subcommand_required = true,
    arg_required_else_help = true
)]
pub struct TelemetryArgs {
    #[command(subcommand)]
    pub command: TelemetryCommand,
}

/// Subcommands of `caliper telemetry`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Subcommand)]
pub enum TelemetryCommand {
    /// Show the saved preference, environment overrides, and delivery status.
    Status,
    /// Opt in to share command, version, OS, backend, outcome and duration buckets.
    Enable,
    /// Disable telemetry. No telemetry requests are made while disabled.
    Disable,
}

/// Injectable environment for deterministic, offline testing of `caliper telemetry`.
#[derive(Debug, Clone)]
pub struct TelemetryEnv {
    pub config_dir: PathBuf,
    pub forced_off: bool,
    pub in_ci: bool,
    pub destination: Option<(String, String)>,
}

impl TelemetryEnv {
    pub fn from_system() -> Self {
        Self {
            config_dir: config_home(),
            forced_off: telemetry::forced_off(),
            in_ci: telemetry::in_ci(),
            destination: telemetry::destination(),
        }
    }
}

fn write_status(env: &TelemetryEnv, out: &mut dyn Write) -> ExitCode {
    let pref = telemetry::preference_in(&env.config_dir);
    let saved = match pref {
        None => "none yet",
        Some(true) => "enabled",
        Some(false) => "disabled",
    };
    let _ = writeln!(out, "Saved preference: {saved}");

    let msg = if env.forced_off {
        "Collection disabled by CALIPER_TELEMETRY_DISABLED or DO_NOT_TRACK.".to_string()
    } else if pref == Some(false) {
        "Collection disabled. Opt in with: caliper telemetry enable".to_string()
    } else if pref.is_none() {
        if env.in_ci {
            "Collection disabled by default in CI. Opt in with: caliper telemetry enable"
                .to_string()
        } else {
            "Collection disabled by default. Opt in with: caliper telemetry enable".to_string()
        }
    } else if let Some((ref host, _)) = env.destination {
        format!("Collection enabled. Destination: https://{host}")
    } else {
        "Collection inactive: no valid PostHog project is configured.".to_string()
    };

    let _ = writeln!(out, "{msg}");
    ExitCode::Ok
}

fn set_preference(
    env: &TelemetryEnv,
    enabled: bool,
    msg: &str,
    out: &mut dyn Write,
    opts: &RenderOptions,
) -> Result<(), ExitCode> {
    if telemetry::set_enabled_in(&env.config_dir, enabled).is_err() {
        let err = CommandError::cannot_run(
            "Cannot save telemetry preference in Caliper's config directory. Set CALIPER_TELEMETRY_DISABLED=1 or DO_NOT_TRACK=1 to disable collection.",
        )
        .into();
        return Err(render_diagnosis_to(&err, out, opts));
    }
    let _ = writeln!(out, "{msg}");
    Ok(())
}

/// Execute `caliper telemetry <subcommand>` with an explicit [`TelemetryEnv`].
pub fn telemetry_with(
    cmd: TelemetryCommand,
    env: &TelemetryEnv,
    out: &mut dyn Write,
    opts: &RenderOptions,
) -> ExitCode {
    match cmd {
        TelemetryCommand::Status => write_status(env, out),
        TelemetryCommand::Enable => {
            let msg = "Enabled anonymous CLI usage metrics sent to PostHog.\nOnly command, Caliper version, OS family, backend, outcome and duration bucket are sent.\nNo prompts, outputs, paths, arguments, error text or installation ID are sent.";
            if let Err(code) = set_preference(env, true, msg, out, opts) {
                return code;
            }
            write_status(env, out)
        }
        TelemetryCommand::Disable => {
            if let Err(code) = set_preference(env, false, "Telemetry disabled.", out, opts) {
                return code;
            }
            ExitCode::Ok
        }
    }
}

/// Entrypoint for `caliper telemetry`.
pub fn telemetry_cmd(args: &TelemetryArgs) -> ExitCode {
    let env = TelemetryEnv::from_system();
    let mut stdout = io::stdout();
    telemetry_with(args.command, &env, &mut stdout, &RenderOptions::auto())
}
