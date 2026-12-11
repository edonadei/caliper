//! `caliper run` subcommand: flag validation, live progress, Ctrl-C salvage, and login recovery.

use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once};

use caliper_core::{load_spec, spec_name, EvalSpec, Outcome, RunResults, TaskResult};
use caliper_harness::{
    choose_user_customizations, run as harness_run, AttemptEvent, HarnessBackend, HarnessError,
    Judge, RunError, RunOptions, UserCustomizationsSource,
};
use caliper_runtime::{cancel, RunStore, RunStoreError, SkillFetcher};
use clap::{ArgAction, Args};

use crate::commands::diagnosis::{render_diagnosis_to, CliError, CommandError, ExitCode};
use crate::commands::engine::{check_assert_python, check_judge_cli, resolve_engine, Engine};
use crate::reporter::{
    format_banner_with, format_results_with, ProgressReporter, RenderOptions, Style, StyledText,
    UNUSABLE_GLYPH,
};

/// Coding-agent environment markers that disable interactive login prompts.
pub const CODING_AGENT_MARKERS: &[&str] = &[
    "ANTIGRAVITY_AGENT",
    "CLAUDECODE",
    "CODEX_CI",
    "CODEX_SANDBOX",
    "OPENCODE",
];

static SIGINT_INSTALLED: Once = Once::new();
static RUN_ACTIVE: AtomicBool = AtomicBool::new(false);
static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

struct SigintGuard;

impl SigintGuard {
    fn activate() -> Self {
        SIGINT_INSTALLED.call_once(|| {
            let _ = ctrlc::set_handler(|| {
                if !RUN_ACTIVE.load(Ordering::SeqCst) {
                    std::process::exit(ExitCode::Interrupted.code());
                }
                if STOP_REQUESTED.swap(true, Ordering::SeqCst) {
                    // Second Ctrl-C exits immediately without saving.
                    std::process::exit(ExitCode::Interrupted.code());
                }
                eprintln!(
                    "\n{UNUSABLE_GLYPH} Stopping. Killing the attempts in flight and saving what already ran.\n  Ctrl-C again to quit without saving."
                );
                cancel::request();
            });
        });
        STOP_REQUESTED.store(false, Ordering::SeqCst);
        RUN_ACTIVE.store(true, Ordering::SeqCst);
        Self
    }
}

impl Drop for SigintGuard {
    fn drop(&mut self) {
        RUN_ACTIVE.store(false, Ordering::SeqCst);
        STOP_REQUESTED.store(false, Ordering::SeqCst);
    }
}

/// CLI arguments for `caliper run` (all 11 flags matching Python Caliper v0.26.0).
#[derive(Debug, Clone, Args)]
pub struct RunArgs {
    /// Path to .eval.yaml spec file
    pub spec_file: PathBuf,

    /// Attempts per task
    #[arg(long = "k", default_value_t = 3, allow_hyphen_values = true)]
    pub k: i64,

    /// Parallel attempts across tasks
    #[arg(long = "workers", default_value_t = 4, allow_hyphen_values = true)]
    pub workers: i64,

    /// Seconds per attempt
    #[arg(long = "timeout", default_value_t = 120, allow_hyphen_values = true)]
    pub timeout: i64,

    /// Stop a task after N consecutive infra_error/timeout attempts (0 disables; retries don't count)
    #[arg(long = "fail-fast", default_value_t = 0)]
    pub fail_fast: usize,

    /// Omit a declared skill or mcp: server (repeatable; qualify with skill:/mcp:)
    #[arg(long = "ablate", action = ArgAction::Append)]
    pub ablate: Vec<String>,

    /// Save JSON to path
    #[arg(long = "output")]
    pub output: Option<PathBuf>,

    /// Show reasoning
    #[arg(long = "verbose", short = 'v')]
    pub verbose: bool,

    /// Override skill <backend>:<model> (e.g. codex:gpt-5-codex or claude-sonnet-4-6)
    #[arg(long = "model", short = 'm')]
    pub model: Option<String>,

    /// Judge <backend>:<model> (default: --model backend on its CLI default)
    #[arg(long = "judge-model")]
    pub judge_model: Option<String>,

    /// Load user skills/plugins/rules/settings/connectors alongside spec (omitted: spec's user_customizations, else on; --no-user-customizations isolates)
    #[arg(
        long = "user-customizations",
        overrides_with = "no_user_customizations"
    )]
    pub user_customizations_on: bool,

    /// Isolate attempts from user customizations
    #[arg(
        long = "no-user-customizations",
        overrides_with = "user_customizations_on"
    )]
    pub no_user_customizations: bool,
}

impl RunArgs {
    /// Resolve tri-state `--user-customizations` / `--no-user-customizations`.
    pub fn user_customizations(&self) -> Option<bool> {
        if self.user_customizations_on {
            Some(true)
        } else if self.no_user_customizations {
            Some(false)
        } else {
            None
        }
    }
}

/// Payload passed into an injectable runner seam for offline testing of `caliper run`.
pub struct RunInvocation<'a> {
    pub spec: &'a EvalSpec,
    pub spec_path: &'a Path,
    pub engine: &'a Engine,
    pub harness: &'a dyn HarnessBackend,
    pub judge: &'a dyn Judge,
    pub k: usize,
    pub workers: usize,
    pub timeout: u64,
    pub fail_fast_unusable: usize,
    pub ablate: &'a [String],
    pub user_customizations: Option<bool>,
    pub on_warning: &'a (dyn Fn(&str) + Send + Sync),
    pub on_attempt_done: &'a (dyn Fn(AttemptEvent) + Send + Sync),
    pub on_task_done: &'a (dyn Fn(&TaskResult) + Send + Sync),
    pub before_attempts: &'a mut dyn FnMut() -> Result<(), CommandError>,
}

pub type HarnessFactory = Box<dyn FnOnce(&Engine) -> Result<Box<dyn HarnessBackend>, HarnessError>>;
pub type JudgeFactory = Box<dyn FnOnce(&Engine) -> Box<dyn Judge>>;
pub type RunnerFn = Box<dyn FnOnce(RunInvocation<'_>) -> Result<RunResults, RunError>>;
pub type JudgeMissingCheck = Box<dyn FnOnce(&Engine, &EvalSpec) -> Result<(), CommandError>>;
pub type PythonMissingCheck = Box<dyn FnOnce(&EvalSpec) -> Result<(), CommandError>>;
pub type SaveOverrideFn = Box<dyn Fn(&RunStore, &RunResults) -> Result<PathBuf, RunStoreError>>;
pub type LoginExecFn = Box<dyn Fn(&[String]) -> io::Result<i32>>;
pub type ReexecFn = Box<dyn Fn(&[String]) -> ExitCode>;

/// Injectable dependencies for [`run_with`], enabling full offline CLI testing.
pub struct RunServices {
    pub store: RunStore,
    pub opts: RenderOptions,
    pub interactive_progress: bool,
    pub install_sigint: bool,
    pub interactive_login: Option<bool>,
    pub harness_factory: Option<HarnessFactory>,
    pub judge_factory: Option<JudgeFactory>,
    pub runner: Option<RunnerFn>,
    pub check_judge_cli: Option<JudgeMissingCheck>,
    pub check_assert_python: Option<PythonMissingCheck>,
    pub save_override: Option<SaveOverrideFn>,
    pub login_exec: Option<LoginExecFn>,
    pub reexec: Option<ReexecFn>,
    pub argv: Vec<String>,
}

impl RunServices {
    /// Construct production services using live terminal detection, SIGINT handling, and `RunStore::discover`.
    pub fn production() -> Self {
        Self {
            store: RunStore::discover(None),
            opts: RenderOptions::auto(),
            interactive_progress: io::stderr().is_terminal(),
            install_sigint: true,
            interactive_login: None,
            harness_factory: None,
            judge_factory: None,
            runner: None,
            check_judge_cli: None,
            check_assert_python: None,
            save_override: None,
            login_exec: None,
            reexec: None,
            argv: std::env::args().collect(),
        }
    }

    /// Construct deterministic test services rooted at `store` with no live TTY or signal handlers.
    pub fn for_test(store: RunStore) -> Self {
        Self {
            store,
            opts: RenderOptions::plain(),
            interactive_progress: false,
            install_sigint: false,
            interactive_login: Some(false),
            harness_factory: None,
            judge_factory: None,
            runner: None,
            check_judge_cli: None,
            check_assert_python: None,
            save_override: None,
            login_exec: None,
            reexec: None,
            argv: Vec::new(),
        }
    }
}

/// Testable terminal-interactivity gate matching Python `caliper.commands.run._interactive`.
pub fn is_interactive_with<F>(
    env_present: F,
    stdin_tty: bool,
    stdout_tty: bool,
    foreground_pg: Option<bool>,
) -> bool
where
    F: Fn(&str) -> bool,
{
    let blocked = env_present("CI") || CODING_AGENT_MARKERS.iter().any(|var| env_present(var));
    if blocked || !(stdin_tty && stdout_tty) {
        return false;
    }
    foreground_pg.unwrap_or(true)
}

#[cfg(unix)]
fn foreground_pgrp_matches() -> Option<bool> {
    // SAFETY: POSIX `tcgetpgrp` and `getpgrp` are read-only queries on STDIN_FILENO.
    unsafe {
        let fg = libc::tcgetpgrp(libc::STDIN_FILENO);
        if fg < 0 {
            None
        } else {
            Some(fg == libc::getpgrp())
        }
    }
}

#[cfg(not(unix))]
fn foreground_pgrp_matches() -> Option<bool> {
    None
}

/// Return `true` when it is safe to prompt a human on the foreground terminal.
pub fn is_interactive() -> bool {
    is_interactive_with(
        |name| std::env::var_os(name).is_some(),
        io::stdin().is_terminal(),
        io::stdout().is_terminal(),
        foreground_pgrp_matches(),
    )
}

/// POSIX shell quoting matching `shlex.join` for login-recovery prompts.
pub fn shell_join(args: &[String]) -> String {
    args.iter()
        .map(|arg| {
            if arg.is_empty() {
                "''".to_string()
            } else if arg.bytes().all(|b| {
                b.is_ascii_alphanumeric()
                    || matches!(
                        b,
                        b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-'
                    )
            }) {
                arg.clone()
            } else {
                format!("'{}'", arg.replace('\'', "'\"'\"'"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn read_confirm(prompt: &str, stdin: &mut dyn BufRead, out: &mut dyn Write) -> bool {
    loop {
        let _ = write!(out, "{prompt} [y/N]: ");
        let _ = out.flush();
        let mut line = String::new();
        match stdin.read_line(&mut line) {
            Ok(0) | Err(_) => return false,
            Ok(_) => match line.trim().to_ascii_lowercase().as_str() {
                "" | "n" | "no" => return false,
                "y" | "yes" => return true,
                _ => {
                    let _ = writeln!(out, "Error: invalid input");
                }
            },
        }
    }
}

fn default_exec_login(cmd: &[String]) -> io::Result<i32> {
    let status = Command::new(&cmd[0]).args(&cmd[1..]).status()?;
    Ok(status.code().unwrap_or(1))
}

fn default_reexec(argv: &[String]) -> ExitCode {
    let Ok(exe) = std::env::current_exe() else {
        return ExitCode::CannotRun;
    };
    let args = if argv.len() > 1 { &argv[1..] } else { &[] };
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let _ = Command::new(&exe).args(args).exec();
        ExitCode::CannotRun
    }
    #[cfg(not(unix))]
    {
        match Command::new(&exe).args(args).status() {
            Ok(status) => match status.code().unwrap_or(1) {
                0 => ExitCode::Ok,
                1 => ExitCode::BadInput,
                2 => ExitCode::CannotRun,
                3 => ExitCode::BarNotMet,
                130 => ExitCode::Interrupted,
                _ => ExitCode::CannotRun,
            },
            Err(_) => ExitCode::CannotRun,
        }
    }
}

fn save_and_report(
    res: &RunResults,
    output: Option<&Path>,
    verbose: bool,
    services: &RunServices,
    out: &mut dyn Write,
) -> bool {
    if !res.task_results.iter().any(|t| !t.attempts.is_empty()) && res.run.hook_failures.is_empty()
    {
        let msg = StyledText::styled("Nothing ran — no results saved.", Style::Dim);
        let _ = writeln!(out, "{}", msg.render(services.opts.color));
        return true;
    }

    let payload =
        serde_json::to_string_pretty(res).expect("RunResults JSON serialization cannot fail");

    let save_res = match &services.save_override {
        Some(f) => f(&services.store, res),
        None => services.store.save(res),
    };

    let (saved_path, not_saved): (PathBuf, Option<String>) = match save_res {
        Ok(path) => (path, None),
        Err(exc) => {
            let pfx = format!("caliper-{}-", res.run.spec);
            let fallback = tempfile::Builder::new()
                .prefix(&pfx)
                .suffix(".json")
                .tempfile()
                .and_then(|mut file| {
                    file.write_all(payload.as_bytes())?;
                    file.flush()?;
                    file.keep().map(|(_, path)| path).map_err(|e| e.error)
                });
            let path = fallback.unwrap_or_else(|_| PathBuf::from("<unavailable>"));
            (path, Some(exc.to_string()))
        }
    };

    if let Some(out_path) = output {
        let write_res = (|| -> io::Result<()> {
            if let Some(parent) = out_path.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)?;
                }
            }
            fs::write(out_path, &payload)
        })();
        if let Err(exc) = write_res {
            let err = StyledText::styled(
                format!("Could not write --output {}: {exc}", out_path.display()),
                Style::Yellow,
            );
            let _ = writeln!(out, "{}", err.render(services.opts.color));
        }
    }

    let _ = write!(out, "{}", format_results_with(res, verbose, &services.opts));

    if let Some(err_str) = not_saved {
        let msg = format!(
            "Could not save the run under the results root: {err_str}\n\nIt was written to {} instead.",
            saved_path.display()
        );
        let err = CommandError::cannot_run_titled(msg, "Run not saved").into();
        render_diagnosis_to(&err, out, &services.opts);
        return false;
    }

    let msg = StyledText::styled(
        format!("Results saved to {}", saved_path.display()),
        Style::Dim,
    );
    let _ = writeln!(out, "{}", msg.render(services.opts.color));
    true
}

fn stop_after_error(
    err: &CliError,
    services: &RunServices,
    stdin: &mut dyn BufRead,
    out: &mut dyn Write,
) -> ExitCode {
    let code = render_diagnosis_to(err, out, &services.opts);
    let Some((backend, cmd)) = err.login_required() else {
        return code;
    };
    let interactive = services.interactive_login.unwrap_or_else(is_interactive);
    if !interactive {
        return code;
    }

    let joined = shell_join(cmd);
    let prompt = format!("Log in to {backend} now with `{joined}`?");
    if !read_confirm(&prompt, stdin, out) {
        return code;
    }

    let login_res = match &services.login_exec {
        Some(f) => f(cmd),
        None => default_exec_login(cmd),
    };

    match login_res {
        Err(io_err) => {
            let _ = writeln!(out, "Could not run `{joined}`: {io_err}");
            code
        }
        Ok(0) => {
            let _ = writeln!(out, "Logged in. Rerunning the eval.");
            match &services.reexec {
                Some(f) => f(&services.argv),
                None => default_reexec(&services.argv),
            }
        }
        Ok(_) => {
            let _ = writeln!(out, "`{joined}` did not complete the login.");
            code
        }
    }
}

/// Execute `caliper run` with injectable services, stdin, and stdout.
pub fn run_with(
    args: &RunArgs,
    mut services: RunServices,
    stdin: &mut dyn BufRead,
    out: &mut dyn Write,
) -> ExitCode {
    let checks = [
        (
            args.k < 1,
            format!(
                "--k must be at least 1, got {}: the run would measure nothing.",
                args.k
            ),
        ),
        (
            args.workers < 1,
            format!("--workers must be at least 1, got {}.", args.workers),
        ),
        (
            args.timeout < 1,
            format!(
                "--timeout must be at least 1 second, got {}: every attempt would time out before the agent started.",
                args.timeout
            ),
        ),
        (
            !args.spec_file.exists(),
            format!("File not found: {}", args.spec_file.display()),
        ),
    ];
    for (bad, msg) in checks {
        if bad {
            let err = CommandError::bad_input(msg).into();
            return render_diagnosis_to(&err, out, &services.opts);
        }
    }

    let k = args.k as usize;
    let workers = args.workers as usize;
    let timeout = args.timeout as u64;
    let user_customizations = args.user_customizations();

    let init = (|| -> Result<(EvalSpec, Engine), CliError> {
        let spec = load_spec(&args.spec_file)?;
        let engine = resolve_engine(args.model.as_deref(), args.judge_model.as_deref())?;
        services.store.check()?;
        Ok((spec, engine))
    })();

    let (spec, engine) = match init {
        Ok(pair) => pair,
        Err(err) => return render_diagnosis_to(&err, out, &services.opts),
    };

    let _ = writeln!(
        out,
        "{}",
        format_banner_with(
            &spec_name(&args.spec_file),
            k,
            &engine.backend,
            engine.model.as_deref(),
            engine.effort.as_deref(),
            &services.opts,
        )
    );

    let harness_res = match services.harness_factory.take() {
        Some(f) => f(&engine),
        None => engine.harness(),
    };
    let harness = match harness_res {
        Ok(h) => h,
        Err(err) => return stop_after_error(&CliError::Harness(err), &services, stdin, out),
    };
    let judge: Box<dyn Judge> = match services.judge_factory.take() {
        Some(f) => f(&engine),
        None => Box::new(engine.judge()),
    };

    // Non-interactive notice for loaded user customizations (docs/adr/0027, docs/adr/0028).
    let choice = choose_user_customizations(user_customizations, &spec, harness.as_ref());
    let g = services.opts.glyphs();
    if choice.load {
        let what =
            "this machine's user customizations (skills, plugins, rules, settings and connectors)";
        let msg = if choice.explicit() {
            let src = if choice.source == UserCustomizationsSource::Flag {
                "--user-customizations"
            } else {
                "user_customizations: true (spec)"
            };
            let mut text = StyledText::styled(format!("{} {src}:", g.warn), Style::Yellow);
            text.push(
                format!(
                    " attempts get {what}. The score depends on this setup, and attempts can act on those accounts without asking."
                ),
                Style::Default,
            );
            if user_customizations.is_none() {
                text.push("\n  --no-user-customizations runs it isolated.", Style::Dim);
            }
            text
        } else {
            StyledText::styled(
                format!(
                    "Loading {what}; attempts can use them without asking.\n  --no-user-customizations to isolate."
                ),
                Style::Dim,
            )
        };
        let _ = writeln!(out, "{}", msg.render(services.opts.color));
    }

    let task_names: Vec<String> = spec.tasks.iter().map(|t| t.name.clone()).collect();
    let names: HashMap<String, String> = spec
        .tasks
        .iter()
        .enumerate()
        .map(|(idx, t)| {
            let id = if t.id.is_empty() {
                format!("task-{:03}", idx + 1)
            } else {
                t.id.clone()
            };
            (id, t.name.clone())
        })
        .collect();

    let progress = Arc::new(Mutex::new(ProgressReporter::new(
        &task_names,
        k,
        services.interactive_progress,
        services.opts,
    )));
    let seen_map: Arc<Mutex<HashMap<String, HashMap<usize, Outcome>>>> = Arc::new(Mutex::new(
        names
            .keys()
            .map(|id| (id.clone(), HashMap::new()))
            .collect(),
    ));

    let color = services.opts.color;
    let prog_warn = Arc::clone(&progress);
    let warn_cb = move |msg: &str| {
        let line = StyledText::styled(format!("{} {msg}", g.warn), Style::Yellow);
        let p = prog_warn.lock().unwrap_or_else(|e| e.into_inner());
        p.println(&line.render(color));
    };

    let prog_fetch = Arc::clone(&progress);
    let mut fetcher = SkillFetcher::new().with_on_warning(move |msg: &str| {
        let line = StyledText::styled(format!("{} {msg}", g.warn), Style::Yellow);
        let p = prog_fetch.lock().unwrap_or_else(|e| e.into_inner());
        p.println(&line.render(color));
    });

    let prog_attempt = Arc::clone(&progress);
    let seen_attempt = Arc::clone(&seen_map);
    let names_attempt = names.clone();
    let on_attempt = move |ev: AttemptEvent| {
        let Some(name) = names_attempt.get(&ev.task_id) else {
            return;
        };
        let mut p = prog_attempt.lock().unwrap_or_else(|e| e.into_inner());
        if ev.outcome.is_execution_noise() {
            let mut line = StyledText::styled(g.unusable, Style::Yellow);
            line.push(format!(" {name} "), Style::Default);
            line.push(
                format!("{} attempt {} {}", g.sep, ev.attempt, g.sep),
                Style::Dim,
            );
            line.push(" ", Style::Default);
            line.push(ev.outcome.as_str(), Style::Yellow);
            p.println(&line.render(color));
        }
        let mut seen = seen_attempt.lock().unwrap_or_else(|e| e.into_inner());
        let att = seen.entry(ev.task_id).or_default();
        att.insert(ev.attempt, ev.outcome);
        p.update(name, None, false, Some(att));
    };

    let prog_task = Arc::clone(&progress);
    let on_task = move |res: &TaskResult| {
        if res.attempts.len() < k {
            let att: HashMap<usize, Outcome> = res
                .attempts
                .iter()
                .map(|a| (a.attempt, a.outcome))
                .collect();
            let mut p = prog_task.lock().unwrap_or_else(|e| e.into_inner());
            p.update(&res.task_name, None, true, Some(&att));
        }
    };

    let mut judge_check_fn = services.check_judge_cli.take();
    let mut python_check_fn = services.check_assert_python.take();
    let before_err: Arc<Mutex<Option<CommandError>>> = Arc::new(Mutex::new(None));

    let (stopped, results): (Option<CliError>, Option<RunResults>) = {
        let _sigint_guard = services.install_sigint.then(SigintGuard::activate);

        let run_res = match services.runner.take() {
            Some(custom_runner) => {
                let before_err_cb = Arc::clone(&before_err);
                let mut before_fn = || -> Result<(), CommandError> {
                    let judge_res = match judge_check_fn.take() {
                        Some(check) => check(&engine, &spec),
                        None => check_judge_cli(&engine, &spec),
                    };
                    let res = judge_res.and_then(|()| match python_check_fn.take() {
                        Some(check) => check(&spec),
                        None => check_assert_python(&spec),
                    });
                    if let Err(ref err) = res {
                        *before_err_cb.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some(err.clone());
                    }
                    res
                };
                let invocation = RunInvocation {
                    spec: &spec,
                    spec_path: &args.spec_file,
                    engine: &engine,
                    harness: harness.as_ref(),
                    judge: judge.as_ref(),
                    k,
                    workers,
                    timeout,
                    fail_fast_unusable: args.fail_fast,
                    ablate: &args.ablate,
                    user_customizations,
                    on_warning: &warn_cb,
                    on_attempt_done: &on_attempt,
                    on_task_done: &on_task,
                    before_attempts: &mut before_fn,
                };
                custom_runner(invocation)
            }
            None => {
                let before_err_cb = Arc::clone(&before_err);
                let spec_ref = &spec;
                let engine_ref = &engine;
                let run_opts = RunOptions {
                    k,
                    workers,
                    timeout,
                    ablate: args.ablate.clone(),
                    fail_fast_unusable: args.fail_fast,
                    user_customizations,
                    fetcher: Some(&mut fetcher),
                    on_warning: Some(Box::new(&warn_cb)),
                    on_attempt_done: Some(Box::new(&on_attempt)),
                    on_task_done: Some(Box::new(&on_task)),
                    before_attempts: Some(Box::new(move || {
                        let judge_res = match judge_check_fn.take() {
                            Some(check) => check(engine_ref, spec_ref),
                            None => check_judge_cli(engine_ref, spec_ref),
                        };
                        let check_res = judge_res.and_then(|()| match python_check_fn.take() {
                            Some(check) => check(spec_ref),
                            None => check_assert_python(spec_ref),
                        });
                        if let Err(err) = check_res {
                            *before_err_cb.lock().unwrap_or_else(|e| e.into_inner()) = Some(err);
                            cancel::request();
                        }
                    })),
                    ..RunOptions::default()
                };
                harness_run(
                    &spec,
                    &args.spec_file,
                    harness.as_ref(),
                    judge.as_ref(),
                    run_opts,
                )
            }
        };

        progress
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .finish_and_clear();

        if let Some(cmd_err) = before_err.lock().unwrap_or_else(|e| e.into_inner()).take() {
            (Some(CliError::Command(cmd_err)), None)
        } else {
            match run_res {
                Ok(res) => (None, Some(res)),
                Err(RunError::Aborted(aborted)) => {
                    let aborted = *aborted;
                    (
                        Some(CliError::AbortedCause(aborted.cause)),
                        Some(aborted.results),
                    )
                }
                Err(RunError::Environment(env_err)) => (Some(CliError::from(env_err)), None),
                Err(RunError::InvalidInput(msg)) => {
                    (Some(CliError::Command(CommandError::bad_input(msg))), None)
                }
            }
        }
    };

    let saved = match &results {
        None => true,
        Some(res) => save_and_report(res, args.output.as_deref(), args.verbose, &services, out),
    };

    if let Some(stop_err) = stopped {
        return stop_after_error(&stop_err, &services, stdin, out);
    }

    let Some(res) = results else {
        return ExitCode::CannotRun;
    };
    if !saved {
        return ExitCode::CannotRun;
    }
    if res.run.interrupted {
        return ExitCode::Interrupted;
    }

    let attempts: usize = res.task_results.iter().map(|t| t.attempts.len()).sum();
    let counts = res.noise_counts();
    let noise_total: usize = counts.values().sum();
    if attempts > 0 && noise_total >= attempts {
        let detail = counts
            .iter()
            .map(|(outcome, n)| format!("{n} {}", outcome.as_str()))
            .collect::<Vec<_>>()
            .join(", ");
        let msg = format!("No attempt was usable ({detail}) — the run measured nothing.");
        let err = CommandError::cannot_run(msg).into();
        return render_diagnosis_to(&err, out, &services.opts);
    }

    if !res.run.hook_failures.is_empty() {
        return ExitCode::CannotRun;
    }

    ExitCode::Ok
}

/// Entrypoint for `caliper run`.
pub fn run_cmd(args: &RunArgs) -> ExitCode {
    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout();
    run_with(args, RunServices::production(), &mut stdin, &mut stdout)
}
