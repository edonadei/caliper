//! Fresh per-attempt workdir and lifecycle/assertion step runner (docs/adr/0029, docs/adr/0046).

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Child;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use caliper_core::StepResult;
use thiserror::Error;
use uuid::Uuid;

use crate::cancel::{self, ProcessHandle};
use crate::fs_util::resolve_path;

/// Default per-phase step timeouts in seconds.
pub const STEP_TIMEOUTS: &[(&str, u64)] = &[
    ("setup", 600),
    ("cleanup", 600),
    ("assert", 30),
    ("check", 30),
];

const MAX_TAIL_BYTES: usize = 16_000;

/// Raised when a lifecycle or assertion step is killed by cooperative cancellation.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{phase}")]
pub struct StepCancelled {
    pub phase: String,
}

/// Errors produced while preparing or running a step in an [`AttemptWorkdir`].
#[derive(Debug, Error)]
pub enum WorkdirError {
    #[error(transparent)]
    Cancelled(#[from] StepCancelled),
    #[error("unknown step phase: {0}")]
    UnknownPhase(String),
    #[error("Python 3 is required to run assertion scripts ({0}).")]
    PythonUnavailable(String),
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Per-attempt temporary home directory (`caliper-*`) containing a fresh `work/` subdirectory.
///
/// The temporary directory is created on [`AttemptWorkdir::enter`] (or lazily on first use of
/// [`AttemptWorkdir::home`] / step execution) and removed automatically on [`Drop`].
pub struct AttemptWorkdir {
    spec_dir: PathBuf,
    root: OnceLock<PathBuf>,
    timeouts: HashMap<String, u64>,
    python: Option<String>,
}

impl AttemptWorkdir {
    /// Construct an attempt workdir associated with `spec_dir`.
    pub fn new(spec_dir: impl AsRef<Path>) -> Self {
        let timeouts = STEP_TIMEOUTS
            .iter()
            .map(|&(k, v)| (k.to_string(), v))
            .collect();
        Self {
            spec_dir: resolve_path(spec_dir.as_ref()),
            root: OnceLock::new(),
            timeouts,
            python: None,
        }
    }

    /// Override the Python executable used by [`AttemptWorkdir::run_python`].
    pub fn with_python(mut self, exe: impl Into<String>) -> Self {
        self.python = Some(exe.into());
        self
    }

    /// Override the timeout (in seconds) for a given phase (e.g. `"assert"`, `"setup"`).
    pub fn with_timeout(mut self, phase: impl Into<String>, seconds: u64) -> Self {
        self.timeouts.insert(phase.into(), seconds);
        self
    }

    /// Mutably override the timeout (in seconds) for a given phase.
    pub fn set_timeout(&mut self, phase: impl Into<String>, seconds: u64) {
        self.timeouts.insert(phase.into(), seconds);
    }

    /// Eagerly create the `caliper-*` temp directory and its empty `work/` subdirectory.
    pub fn enter(&self) -> io::Result<&Path> {
        if let Some(existing) = self.root.get() {
            return Ok(existing.as_path());
        }
        let dir = tempfile::Builder::new()
            .prefix("caliper-")
            .tempdir()?
            .keep();
        fs::create_dir(dir.join("work"))?;
        match self.root.set(dir) {
            Ok(()) => {}
            Err(extra) => {
                let _ = fs::remove_dir_all(extra);
            }
        }
        Ok(self.root.get().expect("root initialized").as_path())
    }

    /// Return the resolved spec directory path.
    pub fn spec_dir(&self) -> &Path {
        &self.spec_dir
    }

    /// Return the isolated attempt home directory, entering lazily if not yet entered.
    pub fn home(&self) -> &Path {
        self.enter().expect("failed to create AttemptWorkdir")
    }

    /// Return the `work/` directory inside [`AttemptWorkdir::home`].
    pub fn path(&self) -> PathBuf {
        self.home().join("work")
    }

    /// Run a shell command in `work/` under the timeout for `phase`.
    pub fn run_shell(&self, phase: &str, cmd: &str) -> Result<StepResult, WorkdirError> {
        let limit = self.phase_timeout(phase)?;
        self.run_shell_with_timeout(phase, cmd, limit)
    }

    /// Run a shell command in `work/` with an explicit timeout in seconds.
    pub fn run_shell_with_timeout(
        &self,
        phase: &str,
        cmd: &str,
        timeout_secs: u64,
    ) -> Result<StepResult, WorkdirError> {
        self.run_inner(phase, StepCommand::Shell(cmd), timeout_secs)
    }

    /// Run inline Python code from a temporary script in `home/` under the timeout for `phase`.
    pub fn run_python(&self, phase: &str, code: &str) -> Result<StepResult, WorkdirError> {
        let limit = self.phase_timeout(phase)?;
        self.run_python_with_timeout(phase, code, limit)
    }

    /// Run inline Python code from a temporary script in `home/` with an explicit timeout.
    pub fn run_python_with_timeout(
        &self,
        phase: &str,
        code: &str,
        timeout_secs: u64,
    ) -> Result<StepResult, WorkdirError> {
        let home = self.enter()?;
        let script = home.join(format!("step-{}.py", Uuid::new_v4().simple()));
        fs::write(&script, code)?;
        let _cleanup = UnlinkGuard(script.clone());
        self.run_python_script(phase, &script, timeout_secs)
    }

    fn run_python_script(
        &self,
        phase: &str,
        script: &Path,
        limit: u64,
    ) -> Result<StepResult, WorkdirError> {
        let (primary, allow_fallback) = match self.python.as_deref() {
            Some(exe) => (exe, false),
            None => (python_executable(), true),
        };
        match self.run_inner(phase, StepCommand::Python(primary, script), limit) {
            Ok(step) if !step.ok() && step.timed_out_after.is_none() => {
                // Reject Windows Store / macOS Xcode CLT stubs that exit nonzero without Python 3.
                if let Err(reason) = verify_python_executable(primary) {
                    if allow_fallback {
                        if let Ok(fallback) = find_python() {
                            if fallback != primary {
                                return self.run_inner(
                                    phase,
                                    StepCommand::Python(&fallback, script),
                                    limit,
                                );
                            }
                        }
                    }
                    return Err(WorkdirError::PythonUnavailable(reason));
                }
                Ok(step)
            }
            Err(WorkdirError::Io(ref err)) if err.kind() == io::ErrorKind::NotFound => {
                if allow_fallback {
                    match find_python() {
                        Ok(fallback) if fallback != primary => {
                            return self.run_inner(
                                phase,
                                StepCommand::Python(&fallback, script),
                                limit,
                            );
                        }
                        Ok(_) => {}
                        Err(reason) => return Err(WorkdirError::PythonUnavailable(reason)),
                    }
                }
                Err(WorkdirError::PythonUnavailable(format!(
                    "`{primary}` not found on PATH"
                )))
            }
            other => other,
        }
    }

    fn phase_timeout(&self, phase: &str) -> Result<u64, WorkdirError> {
        self.timeouts
            .get(phase)
            .copied()
            .ok_or_else(|| WorkdirError::UnknownPhase(phase.to_string()))
    }

    fn run_inner(
        &self,
        phase: &str,
        spec: StepCommand<'_>,
        limit: u64,
    ) -> Result<StepResult, WorkdirError> {
        let workdir = self.enter()?.join("work");
        let tag = Uuid::new_v4().simple().to_string();

        let mut command = match spec {
            StepCommand::Shell(cmd) => {
                #[cfg(windows)]
                {
                    use std::os::windows::process::CommandExt;
                    // /S strips one outer quote pair so cmd.exe keeps inner quotes verbatim.
                    let mut c = Command::new("cmd");
                    c.args(["/S", "/C"]).raw_arg(format!("\"{cmd}\""));
                    c
                }
                #[cfg(not(windows))]
                {
                    let mut c = Command::new("sh");
                    c.args(["-c", cmd]);
                    c
                }
            }
            StepCommand::Python(exe, script) => {
                let mut c = Command::new(exe);
                c.arg(script);
                c.env_remove("PYTHONOPTIMIZE");
                c
            }
        };

        command
            .current_dir(&workdir)
            .env("CALIPER_WORKDIR", &workdir)
            .env("CALIPER_SPEC_DIR", &self.spec_dir)
            .env(cancel::PROCESS_TAG, &tag);

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // SAFETY: setsid is async-signal-safe and puts the step in its own session/pgrp.
            unsafe {
                command.pre_exec(|| {
                    if libc::setsid() == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }

        let mut tail = Vec::new();
        let (finished, status, handle) = spawn_and_drain(
            &mut command,
            &mut tail,
            Duration::from_secs(limit),
            phase != "cleanup",
            &tag,
        )?;

        let output = String::from_utf8_lossy(&tail).trim().to_string();
        let exit_code = exit_code_of(status);

        if finished {
            if cancel::was_killed(handle.id()) {
                return Err(WorkdirError::Cancelled(StepCancelled {
                    phase: phase.to_string(),
                }));
            }
            return Ok(StepResult {
                exit_code,
                output,
                timed_out_after: None,
            });
        }

        let note = format!("[caliper: {phase} timed out after {limit}s]");
        let combined = if output.is_empty() {
            note
        } else {
            format!("{output}\n{note}")
        };
        Ok(StepResult {
            exit_code,
            output: combined,
            timed_out_after: Some(limit),
        })
    }
}

impl Drop for AttemptWorkdir {
    fn drop(&mut self) {
        if let Some(root) = self.root.get() {
            let _ = fs::remove_dir_all(root);
        }
    }
}

enum StepCommand<'a> {
    Shell(&'a str),
    Python(&'a str, &'a Path),
}

struct UnlinkGuard(PathBuf);

impl Drop for UnlinkGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Primary Python 3 executable name for the current platform.
pub fn python_executable() -> &'static str {
    #[cfg(windows)]
    {
        "python"
    }
    #[cfg(not(windows))]
    {
        "python3"
    }
}

fn python_candidates() -> &'static [&'static str] {
    #[cfg(windows)]
    {
        &["python", "python3"]
    }
    #[cfg(not(windows))]
    {
        &["python3", "python"]
    }
}

/// Verify `exe` launches a real Python 3 interpreter, rejecting missing binaries and OS stubs.
pub fn verify_python_executable(exe: &str) -> Result<(), String> {
    let output = match Command::new(exe)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
    {
        Ok(out) => out,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(format!("`{exe}` not found on PATH"));
        }
        Err(err) => return Err(format!("could not run `{exe}`: {err}")),
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let has_py3 = stdout
        .lines()
        .chain(stderr.lines())
        .any(|line| line.trim().starts_with("Python 3."));
    if output.status.success() && has_py3 {
        return Ok(());
    }
    if !output.status.success() {
        return Err(format!(
            "`{exe} --version` exited {} (stub or unusable Python)",
            exit_code_of(output.status)
        ));
    }
    let reported = stdout
        .lines()
        .chain(stderr.lines())
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("unknown version");
    Err(format!("`{exe}` is not Python 3 ({reported})"))
}

/// Locate a working Python 3 executable on `PATH`, rejecting OS stubs and Python 2.
pub fn find_python() -> Result<String, String> {
    let mut reasons = Vec::new();
    for &candidate in python_candidates() {
        match verify_python_executable(candidate) {
            Ok(()) => return Ok(candidate.to_string()),
            Err(reason) => reasons.push(reason),
        }
    }
    Err(reasons.join("; "))
}

fn push_tail(tail: &mut Vec<u8>, chunk: &[u8]) {
    tail.extend_from_slice(chunk);
    if tail.len() > MAX_TAIL_BYTES {
        let excess = tail.len() - MAX_TAIL_BYTES;
        tail.drain(..excess);
    }
}

fn exit_code_of(status: ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return -sig;
        }
    }
    -1
}

#[cfg(unix)]
fn spawn_and_drain(
    command: &mut Command,
    tail: &mut Vec<u8>,
    limit: Duration,
    cancel_if_requested: bool,
    tag: &str,
) -> io::Result<(bool, ExitStatus, ProcessHandle)> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    let mut fds = [0 as libc::c_int; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let write_stdout = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    let dup_raw = unsafe { libc::fcntl(write_stdout.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if dup_raw < 0 {
        return Err(io::Error::last_os_error());
    }
    let write_stderr = unsafe { OwnedFd::from_raw_fd(dup_raw) };
    unsafe {
        libc::fcntl(read_fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(write_stdout.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
    }

    command
        .stdout(Stdio::from(write_stdout))
        .stderr(Stdio::from(write_stderr));

    let mut child = command.spawn()?;
    let handle = ProcessHandle::for_child(&child);
    let _guard = cancel::track_handle(&handle, cancel_if_requested, Some(tag));

    let deadline = Instant::now() + limit;
    let (finished, maybe_status) = drain_unix(&mut child, read_fd.as_raw_fd(), tail, deadline)?;
    let status = if finished {
        handle.mark_exited();
        match maybe_status {
            Some(st) => st,
            None => child.wait()?,
        }
    } else {
        cancel::kill_handle(&handle);
        let st = child.wait()?;
        handle.mark_exited();
        st
    };
    Ok((finished, status, handle))
}

#[cfg(unix)]
fn drain_unix(
    child: &mut Child,
    fd: libc::c_int,
    tail: &mut Vec<u8>,
    deadline: Instant,
) -> io::Result<(bool, Option<ExitStatus>)> {
    let mut exit_status: Option<ExitStatus> = None;

    loop {
        if let Some(status) = child.try_wait()? {
            exit_status = Some(status);
            break;
        }
        if Instant::now() > deadline {
            return Ok((false, None));
        }
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut pfd, 1, 100) };
        if ready > 0
            && (pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0
            && !read_chunk_unix(fd, tail)
        {
            // Pipe hit EOF; wait for the process to exit until deadline.
            while Instant::now() <= deadline {
                if let Some(status) = child.try_wait()? {
                    exit_status = Some(status);
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            if exit_status.is_some() {
                break;
            }
            return Ok((false, None));
        }
    }

    // Drain up to 128 immediately readable chunks so a continuous background writer cannot hang us.
    for _ in 0..128 {
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut pfd, 1, 0) };
        if ready <= 0 || !read_chunk_unix(fd, tail) {
            break;
        }
    }

    Ok((true, exit_status))
}

#[cfg(unix)]
fn read_chunk_unix(fd: libc::c_int, tail: &mut Vec<u8>) -> bool {
    let mut buf = [0u8; 8192];
    loop {
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
        if n > 0 {
            push_tail(tail, &buf[..n as usize]);
            return true;
        }
        if n == 0 {
            return false;
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return false;
    }
}

#[cfg(not(unix))]
fn spawn_and_drain(
    command: &mut Command,
    tail: &mut Vec<u8>,
    limit: Duration,
    cancel_if_requested: bool,
    tag: &str,
) -> io::Result<(bool, ExitStatus, ProcessHandle)> {
    use std::io::Read;
    use std::sync::{Arc, Mutex};

    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn()?;
    let handle = ProcessHandle::for_child(&child);
    let _guard = cancel::track_handle(&handle, cancel_if_requested, Some(tag));

    let shared_tail = Arc::new(Mutex::new(Vec::<u8>::new()));
    let mut readers = Vec::new();
    if let Some(mut stdout) = child.stdout.take() {
        let dst = Arc::clone(&shared_tail);
        readers.push(std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            while let Ok(n) = stdout.read(&mut buf) {
                if n == 0 {
                    break;
                }
                if let Ok(mut t) = dst.lock() {
                    push_tail(&mut t, &buf[..n]);
                }
            }
        }));
    }
    if let Some(mut stderr) = child.stderr.take() {
        let dst = Arc::clone(&shared_tail);
        readers.push(std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            while let Ok(n) = stderr.read(&mut buf) {
                if n == 0 {
                    break;
                }
                if let Ok(mut t) = dst.lock() {
                    push_tail(&mut t, &buf[..n]);
                }
            }
        }));
    }

    let deadline = Instant::now() + limit;
    let mut finished = false;
    let mut status = None;
    while Instant::now() <= deadline {
        if let Some(st) = child.try_wait()? {
            finished = true;
            status = Some(st);
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    let final_status = if finished {
        handle.mark_exited();
        status.unwrap()
    } else {
        cancel::kill_handle(&handle);
        let st = child.wait()?;
        handle.mark_exited();
        st
    };

    for reader in readers {
        let _ = reader.join();
    }
    if let Ok(buf) = shared_tail.lock() {
        tail.extend_from_slice(&buf);
    }

    Ok((finished, final_status, handle))
}
