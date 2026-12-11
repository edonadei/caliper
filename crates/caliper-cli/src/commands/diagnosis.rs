//! Exit-code contract and failure diagnosis for all CLI commands (README → Exit codes).

use std::fmt;
use std::io::{self, Write};

use caliper_core::SpecError;
use caliper_domain::{IncomparableRunsError, SpendingCapReached};
use caliper_harness::{EnvironmentError, HarnessError, RunAborted, RunError};
use caliper_runtime::{AblationError, SkillResolutionError, UnreadableRun, UnusableResultsRoot};
use thiserror::Error;

use crate::reporter::{render_panel, RenderOptions, Style, StyledText};

/// Standardized Caliper CLI exit codes (README → Exit codes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(i32)]
pub enum ExitCode {
    Ok = 0,
    BadInput = 1,
    CannotRun = 2,
    /// Reserved for a pre-registered bar.
    BarNotMet = 3,
    Interrupted = 130,
}

impl ExitCode {
    pub const fn code(self) -> i32 {
        self as i32
    }
}

impl From<ExitCode> for i32 {
    fn from(value: ExitCode) -> Self {
        value.code()
    }
}

impl From<ExitCode> for std::process::ExitCode {
    fn from(value: ExitCode) -> Self {
        std::process::ExitCode::from(value.code() as u8)
    }
}

impl fmt::Display for ExitCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.code())
    }
}

/// Explicit CLI command failure carrying its exit code and optional panel title.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{body}")]
pub struct CommandError {
    pub code: ExitCode,
    pub body: String,
    pub title: Option<String>,
}

impl CommandError {
    pub fn bad_input(body: impl Into<String>) -> Self {
        Self {
            code: ExitCode::BadInput,
            body: body.into(),
            title: None,
        }
    }

    pub fn bad_input_titled(body: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            code: ExitCode::BadInput,
            body: body.into(),
            title: Some(title.into()),
        }
    }

    pub fn cannot_run(body: impl Into<String>) -> Self {
        Self {
            code: ExitCode::CannotRun,
            body: body.into(),
            title: None,
        }
    }

    pub fn cannot_run_titled(body: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            code: ExitCode::CannotRun,
            body: body.into(),
            title: Some(title.into()),
        }
    }

    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }
}

/// Diagnosed CLI error ready for terminal rendering and exit-code mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnosis {
    pub body: String,
    pub code: ExitCode,
    pub title: Option<String>,
}

impl Diagnosis {
    pub fn new(body: impl Into<String>, code: ExitCode, title: Option<String>) -> Self {
        Self {
            body: body.into(),
            code,
            title,
        }
    }
}

/// Unified CLI error envelope covering every diagnosable failure across all commands.
#[derive(Debug, Error)]
pub enum CliError {
    #[error(transparent)]
    Command(#[from] CommandError),

    #[error(transparent)]
    RunAborted(#[from] Box<RunAborted>),

    /// Cause extracted from an already-unpacked [`RunAborted`] (avoiding cloning `RunResults`).
    #[error("{0}")]
    AbortedCause(HarnessError),

    #[error(transparent)]
    SkillResolution(#[from] SkillResolutionError),

    #[error(transparent)]
    Ablation(#[from] AblationError),

    #[error(transparent)]
    Spec(#[from] SpecError),

    #[error(transparent)]
    IncomparableRuns(#[from] IncomparableRunsError),

    #[error(transparent)]
    UnusableResultsRoot(#[from] UnusableResultsRoot),

    #[error(transparent)]
    UnreadableRun(#[from] UnreadableRun),

    #[error(transparent)]
    SpendingCap(#[from] SpendingCapReached),

    #[error(transparent)]
    Harness(#[from] HarnessError),

    #[error("{0}")]
    Unexpected(String),
}

impl From<RunAborted> for CliError {
    fn from(value: RunAborted) -> Self {
        Self::RunAborted(Box::new(value))
    }
}

impl From<EnvironmentError> for CliError {
    fn from(value: EnvironmentError) -> Self {
        match value {
            EnvironmentError::Skill(err) => Self::SkillResolution(err),
            EnvironmentError::Ablation(err) => Self::Ablation(err),
            EnvironmentError::Spec(err) => Self::Spec(err),
            EnvironmentError::Harness(err) => Self::Harness(err),
        }
    }
}

impl From<RunError> for CliError {
    fn from(value: RunError) -> Self {
        match value {
            RunError::InvalidInput(msg) => Self::Command(CommandError::bad_input(msg)),
            RunError::Environment(err) => Self::from(err),
            RunError::Aborted(aborted) => Self::RunAborted(aborted),
        }
    }
}

impl CliError {
    /// Extract login-recovery details when this error (or an aborted run's cause) is `LoginRequired`.
    pub fn login_required(&self) -> Option<(&str, &[String])> {
        let harness = match self {
            Self::Harness(err) | Self::AbortedCause(err) => err,
            Self::RunAborted(aborted) => &aborted.cause,
            _ => return None,
        };
        match harness {
            HarnessError::LoginRequired {
                backend,
                command: Some(cmd),
                ..
            } if !cmd.is_empty() => Some((backend.as_str(), cmd.as_slice())),
            _ => None,
        }
    }
}

fn diagnose_harness(err: &HarnessError) -> Diagnosis {
    // Order matters: LoginRequired and SpendingCap are distinct from generic Configuration.
    match err {
        HarnessError::SpendingCap(cap) => Diagnosis::new(
            cap.to_string(),
            ExitCode::CannotRun,
            Some("Spending cap reached".to_string()),
        ),
        HarnessError::LoginRequired { message, .. } => Diagnosis::new(
            message.clone(),
            ExitCode::CannotRun,
            Some("Not logged in".to_string()),
        ),
        HarnessError::Configuration(msg) => Diagnosis::new(
            msg.clone(),
            ExitCode::CannotRun,
            Some("Backend configuration error".to_string()),
        ),
        HarnessError::Cancelled(err) => Diagnosis::new(
            err.to_string(),
            ExitCode::CannotRun,
            Some("Unexpected error".to_string()),
        ),
        HarnessError::PreflightInterrupted(err) => Diagnosis::new(
            err.to_string(),
            ExitCode::CannotRun,
            Some("Unexpected error".to_string()),
        ),
    }
}

/// Map any Caliper CLI error to its structured [`Diagnosis`] in exact Python rule order.
pub fn diagnose(err: &CliError) -> Diagnosis {
    match err {
        CliError::RunAborted(aborted) => {
            let cause = diagnose_harness(&aborted.cause);
            let suffix = cause.title.as_deref().unwrap_or("failed");
            Diagnosis::new(
                cause.body,
                cause.code,
                Some(format!("Run stopped: {suffix}")),
            )
        }
        CliError::AbortedCause(cause_err) => {
            let cause = diagnose_harness(cause_err);
            let suffix = cause.title.as_deref().unwrap_or("failed");
            Diagnosis::new(
                cause.body,
                cause.code,
                Some(format!("Run stopped: {suffix}")),
            )
        }
        CliError::Command(cmd) => Diagnosis::new(cmd.body.clone(), cmd.code, cmd.title.clone()),
        CliError::SkillResolution(skill) => Diagnosis::new(
            skill.to_string(),
            ExitCode::BadInput,
            Some(
                skill
                    .title
                    .clone()
                    .unwrap_or_else(|| "Invalid skills".to_string()),
            ),
        ),
        CliError::Ablation(ablation) => Diagnosis::new(
            ablation.to_string(),
            ExitCode::BadInput,
            Some(ablation.title().to_string()),
        ),
        CliError::Spec(SpecError::Validation(msg)) => Diagnosis::new(
            msg.clone(),
            ExitCode::BadInput,
            Some("Validation failed".to_string()),
        ),
        CliError::IncomparableRuns(inc) => Diagnosis::new(
            inc.to_string(),
            ExitCode::BadInput,
            Some("Refusing to compare".to_string()),
        ),
        CliError::UnusableResultsRoot(root) => Diagnosis::new(
            root.to_string(),
            ExitCode::CannotRun,
            Some("Cannot save runs".to_string()),
        ),
        CliError::UnreadableRun(run) => Diagnosis::new(
            format!("Error parsing results: {run}"),
            ExitCode::BadInput,
            None,
        ),
        CliError::Spec(SpecError::Unreadable(msg)) => {
            Diagnosis::new(format!("Invalid spec: {msg}"), ExitCode::BadInput, None)
        }
        CliError::SpendingCap(cap) => Diagnosis::new(
            cap.to_string(),
            ExitCode::CannotRun,
            Some("Spending cap reached".to_string()),
        ),
        CliError::Harness(harness) => diagnose_harness(harness),
        CliError::Unexpected(msg) => Diagnosis::new(
            msg.clone(),
            ExitCode::CannotRun,
            Some("Unexpected error".to_string()),
        ),
    }
}

/// Format a [`Diagnosis`] as either a red-bordered panel (titled) or single `Error:` line.
///
/// Treats `diagnosis.body` strictly as literal text so user strings containing `[...]` never break.
pub fn format_diagnosis(diagnosis: &Diagnosis, opts: &RenderOptions) -> String {
    if let Some(ref title) = diagnosis.title {
        let styled_title = StyledText::styled(format!(" {title} "), Style::BoldRed);
        let body = StyledText::plain(&diagnosis.body);
        render_panel(&body, Some(&styled_title), Style::Red, opts)
    } else {
        let mut line = StyledText::styled("Error:", Style::BoldRed);
        line.push(" ", Style::Default);
        line.push(&diagnosis.body, Style::Default);
        line.render(opts.color)
    }
}

/// Render a [`Diagnosis`] to `out` and return its [`ExitCode`].
pub fn render_diagnosis_to(err: &CliError, out: &mut dyn Write, opts: &RenderOptions) -> ExitCode {
    let d = diagnose(err);
    let _ = writeln!(out, "{}", format_diagnosis(&d, opts));
    d.code
}

/// Render a [`CliError`] to stdout with auto-detected terminal options and return its [`ExitCode`].
pub fn render_diagnosis(err: &CliError) -> ExitCode {
    let mut stdout = io::stdout();
    render_diagnosis_to(err, &mut stdout, &RenderOptions::auto())
}

/// Format a string matching Python's `repr(str)` (single-quoted unless it contains `'` only).
pub(crate) fn py_repr(value: &str) -> String {
    let has_single = value.contains('\'');
    let has_double = value.contains('"');
    let quote = if has_single && !has_double { '"' } else { '\'' };
    let mut out = String::with_capacity(value.len() + 2);
    out.push(quote);
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}
