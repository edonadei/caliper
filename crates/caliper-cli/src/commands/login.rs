//! `caliper login` and `caliper logout` subcommands for ChatGPT plan auth (docs/backends.md).

use std::io::{self, Write};

use caliper_runtime::{chatgpt_account, ChatGPTAccount};
use clap::{Args, ValueEnum};

use crate::commands::diagnosis::{render_diagnosis_to, CommandError, ExitCode};
use crate::reporter::RenderOptions;

/// Supported login providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Provider {
    Chatgpt,
}

/// CLI arguments for `caliper login`.
#[derive(Debug, Clone, Args)]
pub struct LoginArgs {
    /// What to sign in to
    #[arg(value_enum)]
    pub provider: Provider,
}

/// CLI arguments for `caliper logout`.
#[derive(Debug, Clone, Args)]
pub struct LogoutArgs {
    /// What to sign out of
    #[arg(value_enum)]
    pub provider: Provider,
}

/// Execute `caliper login` with an explicit [`ChatGPTAccount`] and browser opener.
pub fn login_with<F>(
    provider: Provider,
    account: &ChatGPTAccount,
    mut open_url: F,
    out: &mut dyn Write,
    opts: &RenderOptions,
) -> ExitCode
where
    F: FnMut(&str),
{
    match provider {
        Provider::Chatgpt => {
            let result = account.sign_in(|url| {
                let _ = writeln!(
                    out,
                    "Opening your browser to sign in with ChatGPT.\nIf it doesn't open, visit:"
                );
                let _ = writeln!(out, "  {url}");
                let _ = out.flush();
                open_url(url);
            });
            match result {
                Ok(email) => {
                    let _ = writeln!(
                        out,
                        "Signed in as {email}. Codex runs now use your ChatGPT plan."
                    );
                    ExitCode::Ok
                }
                Err(exc) => {
                    let err = CommandError::cannot_run(exc.to_string()).into();
                    render_diagnosis_to(&err, out, opts)
                }
            }
        }
    }
}

/// Execute `caliper logout` with an explicit [`ChatGPTAccount`].
pub fn logout_with(
    provider: Provider,
    account: &ChatGPTAccount,
    out: &mut dyn Write,
    opts: &RenderOptions,
) -> ExitCode {
    match provider {
        Provider::Chatgpt => {
            if !account.signed_in() {
                let _ = writeln!(out, "Not signed in to ChatGPT.");
                return ExitCode::Ok;
            }
            match account.sign_out() {
                Ok(true) => {
                    let _ = writeln!(
                        out,
                        "Signed out of ChatGPT. Codex runs use your Codex CLI login again."
                    );
                    ExitCode::Ok
                }
                Ok(false) => {
                    let _ = writeln!(
                        out,
                        "Signed out here, but OpenAI did not confirm it revoked the session. Disconnect Caliper in your ChatGPT settings to be sure. Codex runs use your Codex CLI login again."
                    );
                    ExitCode::Ok
                }
                Err(exc) => {
                    let err = CommandError::cannot_run(exc.to_string()).into();
                    render_diagnosis_to(&err, out, opts)
                }
            }
        }
    }
}

/// Entrypoint for `caliper login`.
pub fn login_cmd(args: &LoginArgs) -> ExitCode {
    let account = chatgpt_account();
    let mut stdout = io::stdout();
    login_with(
        args.provider,
        &account,
        |url| {
            let _ = webbrowser::open(url);
        },
        &mut stdout,
        &RenderOptions::auto(),
    )
}

/// Entrypoint for `caliper logout`.
pub fn logout_cmd(args: &LogoutArgs) -> ExitCode {
    let account = chatgpt_account();
    let mut stdout = io::stdout();
    logout_with(args.provider, &account, &mut stdout, &RenderOptions::auto())
}
