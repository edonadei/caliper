use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{LazyLock, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use caliper_runtime::cancel::{self, ProcessHandle, TrackGuard};
use caliper_runtime::fs_util::write_private;
use caliper_runtime::workdir::{
    find_python, verify_python_executable, AttemptWorkdir, StepCancelled, WorkdirError,
};
use proptest::prelude::*;
use sysinfo::{Pid, ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System};
use tempfile::TempDir;

/// Serializes tests that touch process-global `cancel` state or process env vars.
static GLOBAL_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

fn lock_global() -> std::sync::MutexGuard<'static, ()> {
    let guard = GLOBAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    cancel::reset();
    guard
}

fn pid_alive(pid: u32) -> bool {
    let mut sys = System::new();
    let target = Pid::from_u32(pid);
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[target]),
        true,
        ProcessRefreshKind::nothing(),
    );
    sys.process(target)
        .is_some_and(|p| !matches!(p.status(), ProcessStatus::Zombie | ProcessStatus::Dead))
}

fn wait_for_text(path: &Path, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(text) = fs::read_to_string(path) {
            if !text.is_empty() {
                return text;
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    String::new()
}

fn wait_for_dead(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !pid_alive(pid) {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    !pid_alive(pid)
}

fn kill_raw(pid: u32) {
    #[cfg(unix)]
    unsafe {
        let _ = libc::kill(pid as libc::pid_t, libc::SIGKILL);
    }
    #[cfg(not(unix))]
    {
        cancel::kill_pid(pid);
    }
}

fn python_cmd() -> &'static str {
    #[cfg(windows)]
    {
        "python"
    }
    #[cfg(not(windows))]
    {
        "python3"
    }
}

fn spawn_new_session(cmd: &mut Command) -> Child {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    cmd.spawn().expect("spawn child")
}

// ---------------------------------------------------------------------------
// fs_util::write_private tests
// ---------------------------------------------------------------------------

#[test]
fn write_private_creates_parents_writes_atomically_and_sets_mode_0600() {
    let tmp = TempDir::new().unwrap();
    let target = tmp.path().join("nested").join("secret.json");
    write_private(&target, "{\"token\": \"abc\"}\n").unwrap();

    assert_eq!(
        fs::read_to_string(&target).unwrap(),
        "{\"token\": \"abc\"}\n"
    );
    // No leftover temp files in directory.
    let entries: Vec<_> = fs::read_dir(target.parent().unwrap())
        .unwrap()
        .flatten()
        .collect();
    assert_eq!(entries.len(), 1);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // Overwrite existing file atomically.
    write_private(&target, "updated").unwrap();
    assert_eq!(fs::read_to_string(&target).unwrap(), "updated");
}

#[test]
fn write_private_cleans_up_temp_file_when_target_is_directory() {
    let tmp = TempDir::new().unwrap();
    let dir_target = tmp.path().join("is-a-dir");
    fs::create_dir(&dir_target).unwrap();

    let err = write_private(&dir_target, "data");
    assert!(err.is_err());

    // No temp file left behind in parent directory.
    let entries: Vec<_> = fs::read_dir(tmp.path())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["is-a-dir"]);
}

// ---------------------------------------------------------------------------
// cancel.rs tests (from tests/test_cancel.py)
// ---------------------------------------------------------------------------

#[test]
fn sleep_unless_stopped_wakes_promptly_on_request() {
    let _g = lock_global();
    assert!(!cancel::requested());
    assert!(!cancel::sleep_unless_stopped(0.02));

    let started = Instant::now();
    let t = thread::spawn(|| {
        thread::sleep(Duration::from_millis(40));
        cancel::request();
    });
    assert!(cancel::sleep_unless_stopped(5.0));
    t.join().unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(cancel::requested());
    cancel::reset();
    assert!(!cancel::requested());
}

#[test]
fn cancelling_a_finished_agent_with_exited_tools_keeps_its_attempt() {
    let _g = lock_global();
    let agent = "import subprocess, sys; subprocess.run([sys.executable, '-c', 'import time; time.sleep(0.3)'])";
    let mut proc = Command::new(python_cmd())
        .args(["-c", agent])
        .spawn()
        .unwrap();
    let handle = ProcessHandle::for_child(&proc);
    {
        let _guard = cancel::track_handle(&handle, true, None);
        let status = proc.wait().unwrap();
        assert!(status.success());
        assert!(
            !cancel::descendants_of(handle.id()).is_empty(),
            "the watcher never saw the tool"
        );
        cancel::kill(handle.id());
        assert!(!cancel::was_killed(handle.id()));
    }
    assert_eq!(cancel::live_count(), 0);
    cancel::reset();
}

#[test]
fn killed_process_does_not_match_reused_pid() {
    let _g = lock_global();
    let mut cmd = Command::new(python_cmd());
    cmd.args(["-c", "import time; time.sleep(30)"]);
    let mut proc = spawn_new_session(&mut cmd);
    let handle = ProcessHandle::for_child(&proc);

    cancel::kill_handle(&handle);
    let _ = proc.wait();

    assert!(cancel::was_killed(handle.id()));
    let reused = ProcessHandle::new(handle.pid());
    assert!(!cancel::was_killed(reused.id()));
    cancel::reset();
}

#[test]
fn stopping_kills_tools_in_their_own_process_groups() {
    for mode in ["cancel", "timeout"] {
        let _g = lock_global();
        let tmp = TempDir::new().unwrap();
        let pid_file = tmp.path().join("tool-pids");
        let tool = "import os, pathlib, subprocess, sys; \
            leaf = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(30)'], \
            start_new_session=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL); \
            pathlib.Path(sys.argv[1]).write_text(f'{os.getpid()} {leaf.pid}'); \
            leaf.wait()";
        let agent = "import subprocess, sys; \
            tool = subprocess.Popen([sys.executable, '-c', sys.argv[2], sys.argv[1]], \
            start_new_session=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL); \
            tool.wait()";
        let tag = format!("caliper-test-pgrp-{mode}-{}", std::process::id());
        let mut cmd = Command::new(python_cmd());
        cmd.args(["-c", agent, pid_file.to_str().unwrap(), tool])
            .env(cancel::PROCESS_TAG, &tag)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut proc = spawn_new_session(&mut cmd);
        let handle = ProcessHandle::for_child(&proc);
        let guard = cancel::track_handle(&handle, true, Some(&tag));

        let text = wait_for_text(&pid_file, Duration::from_secs(5));
        assert!(!text.is_empty(), "agent did not start its tools");
        let pids: Vec<u32> = text
            .split_whitespace()
            .map(|s| s.parse::<u32>().unwrap())
            .collect();
        assert_eq!(pids.len(), 2);
        assert!(pids.iter().all(|&p| pid_alive(p)));

        if mode == "cancel" {
            cancel::request();
        } else {
            cancel::kill(guard.id());
        }

        let _ = proc.wait();
        drop(guard);
        assert!(cancel::was_killed(handle.id()));
        for pid in pids {
            assert!(
                wait_for_dead(pid, Duration::from_secs(5)),
                "agent tool {pid} survived ({mode})"
            );
        }
        cancel::reset();
    }
}

#[test]
fn stopping_reaches_a_tool_after_its_agent_exits() {
    for mode in ["cancel", "timeout"] {
        let _g = lock_global();
        let tmp = TempDir::new().unwrap();
        let pid_file = tmp.path().join("pids");
        let trigger = tmp.path().join("spawn-leaf");
        let leaf_pid_file = tmp.path().join("leaf-pid");

        let tool = concat!(
            "import pathlib, subprocess, sys, time\n",
            "while not pathlib.Path(sys.argv[1]).exists():\n",
            "    time.sleep(0.005)\n",
            "leaf = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(10)'], ",
            "start_new_session=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)\n",
            "pathlib.Path(sys.argv[2]).write_text(str(leaf.pid))\n",
            "leaf.wait()\n",
        );
        let agent = "import os, pathlib, subprocess, sys; \
            tool = subprocess.Popen([sys.executable, '-c', sys.argv[2], sys.argv[3], sys.argv[4]], \
                start_new_session=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL); \
            pathlib.Path(sys.argv[1]).write_text(f'{os.getpid()} {tool.pid}')";

        let tag = format!("caliper-test-orphan-{mode}-{}", std::process::id());
        let mut cmd = Command::new(python_cmd());
        cmd.args([
            "-c",
            agent,
            pid_file.to_str().unwrap(),
            tool,
            trigger.to_str().unwrap(),
            leaf_pid_file.to_str().unwrap(),
        ])
        .env(cancel::PROCESS_TAG, &tag)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
        let mut proc = spawn_new_session(&mut cmd);
        let handle = ProcessHandle::for_child(&proc);
        let guard = cancel::track_handle(&handle, true, Some(&tag));

        let text = wait_for_text(&pid_file, Duration::from_secs(5));
        assert!(!text.is_empty(), "agent did not start tool");
        let parts: Vec<u32> = text
            .split_whitespace()
            .map(|s| s.parse::<u32>().unwrap())
            .collect();
        let (agent_pid, tool_pid) = (parts[0], parts[1]);

        let _ = proc.wait();
        assert!(wait_for_dead(agent_pid, Duration::from_secs(5)));
        assert!(pid_alive(tool_pid));
        assert!(!leaf_pid_file.exists());

        fs::write(&trigger, "").unwrap();
        let leaf_text = wait_for_text(&leaf_pid_file, Duration::from_secs(5));
        assert!(!leaf_text.is_empty(), "detached tool did not spawn leaf");
        let leaf_pid: u32 = leaf_text.trim().parse().unwrap();
        assert!(pid_alive(leaf_pid));

        if mode == "cancel" {
            cancel::request();
        } else {
            cancel::kill(guard.id());
        }
        drop(guard);

        // Agent already exited on its own before kill -> must NOT be marked killed!
        assert!(!cancel::was_killed(handle.id()));
        assert!(
            wait_for_dead(tool_pid, Duration::from_secs(5)),
            "detached tool survived"
        );
        assert!(
            wait_for_dead(leaf_pid, Duration::from_secs(5)),
            "leaf tool survived"
        );
        cancel::reset();
    }
}

#[test]
fn kill_pid_reaches_untracked_and_tracked_processes() {
    let _g = lock_global();
    let mut cmd = Command::new(python_cmd());
    cmd.args(["-c", "import time; time.sleep(30)"]);
    let mut child = spawn_new_session(&mut cmd);
    let pid = child.id();

    cancel::kill_pid(pid);
    let _ = child.wait();
    assert!(wait_for_dead(pid, Duration::from_secs(5)));

    let mut cmd2 = Command::new(python_cmd());
    cmd2.args(["-c", "import time; time.sleep(30)"]);
    let mut child2 = spawn_new_session(&mut cmd2);
    let guard = cancel::track(child2.id(), true, None);
    let id = guard.id();

    cancel::kill_pid(child2.id());
    let _ = child2.wait();
    drop(guard);
    assert!(cancel::was_killed(id));
    cancel::reset();
}

// ---------------------------------------------------------------------------
// TestTrackedProcess state machine (mirroring tests/test_state_machines.py)
// ---------------------------------------------------------------------------

const STATE_MACHINE_AGENT: &str = "import subprocess, sys; \
    tool = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(60)'], \
        stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, start_new_session=True); \
    print(tool.pid, flush=True); \
    sys.exit(int(sys.stdin.read() or 0))";

#[derive(Debug, Clone)]
enum ProcAction {
    Spawn { tagged: bool, cleanup: bool },
    ExitsOnItsOwn { slot: usize, code: u8 },
    TimesOut { slot: usize },
    StopIsRequested,
    LeavesTrack { slot: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AgentState {
    Live,
    Finished,
    Killed,
}

struct TrackedAgent {
    child: Child,
    handle: ProcessHandle,
    tool_pid: u32,
    tag: Option<String>,
    guard: Option<TrackGuard>,
    state: AgentState,
    tool_alive: bool,
}

impl TrackedAgent {
    fn move_to(&mut self, next: AgentState) {
        let legal = matches!(
            (self.state, next),
            (AgentState::Live, AgentState::Finished)
                | (AgentState::Live, AgentState::Killed)
                | (AgentState::Finished, AgentState::Finished)
        );
        assert!(legal, "illegal transition {:?} -> {:?}", self.state, next);
        self.state = next;
    }
}

fn action_strategy() -> impl Strategy<Value = ProcAction> {
    prop_oneof![
        (any::<bool>(), any::<bool>())
            .prop_map(|(tagged, cleanup)| ProcAction::Spawn { tagged, cleanup }),
        (0usize..6, 0u8..=3).prop_map(|(slot, code)| ProcAction::ExitsOnItsOwn { slot, code }),
        (0usize..6).prop_map(|slot| ProcAction::TimesOut { slot }),
        Just(ProcAction::StopIsRequested),
        (0usize..6).prop_map(|slot| ProcAction::LeavesTrack { slot }),
    ]
}

fn apply_kill_expectation(agent: &mut TrackedAgent) {
    match agent.state {
        AgentState::Live => {
            agent.move_to(AgentState::Killed);
            agent.tool_alive = false;
            let _ = agent.child.wait();
            agent.handle.mark_exited();
        }
        AgentState::Finished => {
            agent.move_to(AgentState::Finished);
            if agent.guard.is_some() || agent.tag.is_some() {
                agent.tool_alive = false;
            }
        }
        AgentState::Killed => {}
    }
}

fn assert_state_machine_invariants(agents: &[TrackedAgent], stop_requested: bool) {
    // 1. was_killed names ONLY agents killed while Live.
    for agent in agents {
        assert_eq!(
            cancel::was_killed(agent.handle.id()),
            agent.state == AgentState::Killed,
            "was_killed mismatch for pid {} in state {:?}",
            agent.handle.pid(),
            agent.state
        );
    }
    // 2. A kill reaches the reparented tool.
    for agent in agents {
        if !agent.tool_alive {
            assert!(
                wait_for_dead(agent.tool_pid, Duration::from_secs(5)),
                "tool {} survived kill (agent state {:?})",
                agent.tool_pid,
                agent.state
            );
        } else {
            assert!(
                pid_alive(agent.tool_pid),
                "tool {} died unexpectedly",
                agent.tool_pid
            );
        }
    }
    // 3. Only tracked agents are registered.
    let tracked_count = agents.iter().filter(|a| a.guard.is_some()).count();
    let tagged_count = agents
        .iter()
        .filter(|a| a.guard.is_some() && a.tag.is_some())
        .count();
    assert_eq!(cancel::live_count(), tracked_count);
    assert_eq!(cancel::tag_count(), tagged_count);
    for agent in agents {
        assert_eq!(
            cancel::has_tag(agent.handle.id()),
            agent.guard.is_some() && agent.tag.is_some()
        );
    }
    assert_eq!(cancel::requested(), stop_requested);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(12))]
    #[test]
    fn tracked_process_state_machine(actions in prop::collection::vec(action_strategy(), 1..10)) {
        let _g = lock_global();
        let mut agents: Vec<TrackedAgent> = Vec::new();
        let mut active_indices: Vec<usize> = Vec::new();
        let mut stop_requested = false;

        let run_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            for action in actions {
                match action {
                    ProcAction::Spawn { tagged, cleanup } => {
                        if active_indices.len() >= 3 {
                            continue;
                        }
                        let tag = tagged.then(|| {
                            format!("caliper-sm-{}-{}", std::process::id(), agents.len())
                        });
                        let mut cmd = Command::new(python_cmd());
                        cmd.args(["-c", STATE_MACHINE_AGENT])
                            .stdin(Stdio::piped())
                            .stdout(Stdio::piped())
                            .stderr(Stdio::null());
                        if let Some(ref t) = tag {
                            cmd.env(cancel::PROCESS_TAG, t);
                        }
                        let mut child = spawn_new_session(&mut cmd);
                        let stdout = child.stdout.take().unwrap();
                        let mut line = String::new();
                        BufReader::new(stdout).read_line(&mut line).unwrap();
                        let tool_pid: u32 = line.trim().parse().expect("tool pid");

                        let handle = ProcessHandle::for_child(&child);
                        let guard = cancel::track_handle(&handle, !cleanup, tag.as_deref());
                        let (state, tool_alive) = if stop_requested && !cleanup {
                            let _ = child.wait();
                            handle.mark_exited();
                            (AgentState::Killed, false)
                        } else {
                            // Wait until watcher sees the tool (matching _until_the_watcher_sees).
                            let deadline = Instant::now() + Duration::from_secs(10);
                            while Instant::now() < deadline {
                                if cancel::descendants_of(handle.id()).contains(&tool_pid) {
                                    break;
                                }
                                thread::sleep(Duration::from_millis(10));
                            }
                            assert!(
                                cancel::descendants_of(handle.id()).contains(&tool_pid),
                                "watcher never saw tool {tool_pid}"
                            );
                            (AgentState::Live, true)
                        };
                        let idx = agents.len();
                        agents.push(TrackedAgent {
                            child,
                            handle,
                            tool_pid,
                            tag,
                            guard: Some(guard),
                            state,
                            tool_alive,
                        });
                        active_indices.push(idx);
                    }
                    ProcAction::ExitsOnItsOwn { slot, code } => {
                        if active_indices.is_empty() {
                            continue;
                        }
                        let idx = active_indices[slot % active_indices.len()];
                        let agent = &mut agents[idx];
                        if agent.state != AgentState::Live {
                            continue;
                        }
                        if let Some(mut stdin) = agent.child.stdin.take() {
                            let _ = write!(stdin, "{code}");
                        }
                        let status = agent.child.wait().unwrap();
                        agent.handle.mark_exited();
                        assert_eq!(status.code(), Some(i32::from(code)));
                        agent.move_to(AgentState::Finished);
                    }
                    ProcAction::TimesOut { slot } => {
                        if active_indices.is_empty() {
                            continue;
                        }
                        let idx = active_indices[slot % active_indices.len()];
                        let agent = &mut agents[idx];
                        cancel::kill_handle(&agent.handle);
                        apply_kill_expectation(agent);
                    }
                    ProcAction::StopIsRequested => {
                        cancel::request();
                        stop_requested = true;
                        for &idx in &active_indices {
                            apply_kill_expectation(&mut agents[idx]);
                        }
                    }
                    ProcAction::LeavesTrack { slot } => {
                        if active_indices.is_empty() {
                            continue;
                        }
                        let pos = slot % active_indices.len();
                        let idx = active_indices.remove(pos);
                        let guard = agents[idx].guard.take();
                        drop(guard);
                    }
                }
                assert_state_machine_invariants(&agents, stop_requested);
            }
        }));

        // Always clean up spawned processes and guards.
        for agent in &mut agents {
            drop(agent.guard.take());
        }
        let leftover_live = cancel::live_count();
        let leftover_tags = cancel::tag_count();
        for agent in &mut agents {
            kill_raw(agent.tool_pid);
            let _ = agent.child.kill();
            let _ = agent.child.wait();
        }
        cancel::reset();

        if let Err(payload) = run_result {
            std::panic::resume_unwind(payload);
        }
        assert_eq!(leftover_live, 0);
        assert_eq!(leftover_tags, 0);
    }
}

// ---------------------------------------------------------------------------
// workdir.rs tests (from tests/test_workdir.py)
// ---------------------------------------------------------------------------

#[test]
fn entering_makes_empty_workdir_beside_home_and_leaving_removes_both() {
    let tmp = TempDir::new().unwrap();
    let root_path;
    {
        let wd = AttemptWorkdir::new(tmp.path());
        wd.enter().unwrap();
        let entries: Vec<_> = fs::read_dir(wd.path()).unwrap().collect();
        assert!(entries.is_empty());
        assert_eq!(wd.path().parent().unwrap(), wd.home());
        assert!(wd
            .home()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("caliper-"));
        root_path = wd.home().to_path_buf();
    }
    assert!(!root_path.exists());
}

fn canon(path: &Path) -> std::path::PathBuf {
    let p = fs::canonicalize(path).unwrap();
    #[cfg(windows)]
    if let Some(raw) = p.to_str() {
        if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
            return std::path::PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = raw.strip_prefix(r"\\?\") {
            return std::path::PathBuf::from(rest);
        }
    }
    p
}

#[test]
fn steps_run_in_workdir_with_both_dirs_in_environment() {
    let _g = lock_global();
    let tmp = TempDir::new().unwrap();
    let expected_spec = canon(tmp.path());
    let script = format!(
        "import os, pathlib\n\
         assert pathlib.Path.cwd().resolve() == pathlib.Path(os.environ['CALIPER_WORKDIR']).resolve()\n\
         assert os.environ['CALIPER_SPEC_DIR'] == {:?}\n",
        expected_spec.to_string_lossy()
    );
    let wd = AttemptWorkdir::new(tmp.path());
    let step = wd.run_python("assert", &script).unwrap();
    assert!(step.ok(), "{}", step.output);
    // Ensure temporary step-*.py was cleaned up.
    let leftover_scripts: Vec<_> = fs::read_dir(wd.home())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("step-"))
        .collect();
    assert!(leftover_scripts.is_empty());
}

#[cfg(unix)]
#[test]
fn hook_with_background_child_returns_after_its_shell_exits() {
    let _g = lock_global();
    let tmp = TempDir::new().unwrap();
    let pid_file = tmp.path().join("background.pid");
    let started = Instant::now();

    let wd = AttemptWorkdir::new(tmp.path());
    let cmd = format!(
        "sleep 5 & echo $! > '{}'; echo setup broke >&2; exit 7",
        pid_file.display()
    );
    let step = wd.run_shell("setup", &cmd).unwrap();

    if let Ok(text) = fs::read_to_string(&pid_file) {
        if let Ok(pid) = text.trim().parse::<u32>() {
            kill_raw(pid);
        }
    }

    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(step.exit_code, 7);
    assert_eq!(step.output, "setup broke");
}

#[cfg(unix)]
#[test]
fn successful_hook_with_continuous_background_writer_returns() {
    let _g = lock_global();
    let tmp = TempDir::new().unwrap();
    let pid_file = tmp.path().join("writer.pid");
    let started = Instant::now();

    let wd = AttemptWorkdir::new(tmp.path());
    let cmd = format!("yes heartbeat & echo $! > '{}'", pid_file.display());
    let step = wd.run_shell("setup", &cmd).unwrap();

    if let Ok(text) = fs::read_to_string(&pid_file) {
        if let Ok(pid) = text.trim().parse::<u32>() {
            kill_raw(pid);
        }
    }

    assert!(step.ok());
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[test]
fn noisy_hook_keeps_only_diagnostic_tail() {
    let _g = lock_global();
    let tmp = TempDir::new().unwrap();
    let script =
        r#"import sys; print('x' * 1000000); print('last line', file=sys.stderr); sys.exit(7)"#;
    let cmd = format!("{} -c \"{}\"", python_cmd(), script);

    let wd = AttemptWorkdir::new(tmp.path());
    let step = wd.run_shell("setup", &cmd).unwrap();

    assert_eq!(step.exit_code, 7);
    assert!(step.output.ends_with("last line"), "got: {}", step.output);
    assert!(step.output.len() <= 16_000);
}

#[test]
fn failed_assertion_keeps_the_traceback_tail() {
    let _g = lock_global();
    let tmp = TempDir::new().unwrap();
    let code = "print('noise ' * 2000)\nassert 1 == 2, 'the real reason'\n";
    let wd = AttemptWorkdir::new(tmp.path());
    let step = wd.run_python("assert", code).unwrap();

    assert!(!step.ok());
    assert!(step.output.ends_with("AssertionError: the real reason"));
}

#[test]
fn assertion_still_fails_under_callers_python_optimize() {
    let _g = lock_global();
    let tmp = TempDir::new().unwrap();
    let prev = std::env::var_os("PYTHONOPTIMIZE");

    for level in ["1", "2"] {
        std::env::set_var("PYTHONOPTIMIZE", level);
        let wd = AttemptWorkdir::new(tmp.path());
        let step = wd
            .run_python("check", "assert False, 'must fail'\n")
            .unwrap();
        assert!(!step.ok(), "PYTHONOPTIMIZE={level} stripped assert!");
        assert!(step.output.ends_with("AssertionError: must fail"));
    }

    match prev {
        Some(v) => std::env::set_var("PYTHONOPTIMIZE", v),
        None => std::env::remove_var("PYTHONOPTIMIZE"),
    }
}

#[test]
fn step_past_its_limit_is_killed_and_says_so() {
    let _g = lock_global();
    let tmp = TempDir::new().unwrap();
    let started = Instant::now();
    let wd = AttemptWorkdir::new(tmp.path()).with_timeout("assert", 1);
    let step = wd
        .run_python("assert", "import time\ntime.sleep(30)\n")
        .unwrap();

    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(step.timed_out_after, Some(1));
    assert!(!step.ok());
    assert!(step
        .output
        .ends_with("[caliper: assert timed out after 1s]"));
}

#[cfg(unix)]
#[test]
fn hanging_hook_is_killed_at_its_limit() {
    let _g = lock_global();
    let tmp = TempDir::new().unwrap();
    let started = Instant::now();
    let mut wd = AttemptWorkdir::new(tmp.path());
    wd.set_timeout("setup", 1);
    let step = wd.run_shell("setup", "echo preparing; sleep 30").unwrap();

    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(step.timed_out_after, Some(1));
    assert!(step.output.starts_with("preparing"));
    assert!(step.output.ends_with("[caliper: setup timed out after 1s]"));
}

#[test]
fn cancelled_run_cancels_its_assertions() {
    let _g = lock_global();
    let tmp = TempDir::new().unwrap();
    cancel::request();
    let wd = AttemptWorkdir::new(tmp.path());
    let err = wd
        .run_python("assert", "import time\ntime.sleep(30)\n")
        .unwrap_err();
    assert!(matches!(
        err,
        WorkdirError::Cancelled(StepCancelled { ref phase }) if phase == "assert"
    ));
    cancel::reset();
}

#[test]
fn cleanup_still_runs_after_the_run_was_cancelled() {
    let _g = lock_global();
    let tmp = TempDir::new().unwrap();
    cancel::request();
    let wd = AttemptWorkdir::new(tmp.path());
    let step = wd.run_python("cleanup", "print('tidied')\n").unwrap();

    assert!(step.ok());
    assert_eq!(step.output, "tidied");
    cancel::reset();
}

#[test]
fn missing_and_stub_python_return_python_unavailable_while_real_failure_stays_step_result() {
    let _g = lock_global();
    let tmp = TempDir::new().unwrap();

    // Real Python 3 is present in test/CI environments.
    assert!(find_python().is_ok());

    // Missing executable -> WorkdirError::PythonUnavailable (naming the missing binary).
    let missing_wd =
        AttemptWorkdir::new(tmp.path()).with_python("caliper-nonexistent-python-binary-9f8e7d");
    let missing_err = missing_wd
        .run_python("assert", "assert True\n")
        .unwrap_err();
    match missing_err {
        WorkdirError::PythonUnavailable(detail) => {
            assert!(detail.contains("caliper-nonexistent-python-binary-9f8e7d"));
        }
        other => panic!("expected PythonUnavailable, got {other:?}"),
    }

    // Fake OS stub (Windows MS Store exit 9009 / macOS Xcode CLT exit 1) -> PythonUnavailable.
    #[cfg(unix)]
    let (stub_path, py2_path) = {
        use std::os::unix::fs::PermissionsExt;
        let stub = tmp.path().join("fake-python-stub.sh");
        fs::write(
            &stub,
            "#!/bin/sh\necho 'xcode-select: note: No developer tools were found' >&2\nexit 1\n",
        )
        .unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();

        let py2 = tmp.path().join("fake-python2.sh");
        fs::write(&py2, "#!/bin/sh\necho 'Python 2.7.18'\nexit 0\n").unwrap();
        fs::set_permissions(&py2, fs::Permissions::from_mode(0o755)).unwrap();
        (stub, py2)
    };
    #[cfg(windows)]
    let (stub_path, py2_path) = {
        let stub = tmp.path().join("fake-python-stub.cmd");
        fs::write(
            &stub,
            "@echo off\r\necho Python was not found; run without arguments to install from the Microsoft Store\r\nexit /b 9009\r\n",
        )
        .unwrap();

        let py2 = tmp.path().join("fake-python2.cmd");
        fs::write(&py2, "@echo off\r\necho Python 2.7.18\r\nexit /b 0\r\n").unwrap();
        (stub, py2)
    };

    let stub_wd = AttemptWorkdir::new(tmp.path()).with_python(stub_path.to_string_lossy());
    let stub_err = stub_wd.run_python("assert", "assert True\n").unwrap_err();
    assert!(
        matches!(stub_err, WorkdirError::PythonUnavailable(_)),
        "expected PythonUnavailable for OS stub, got {stub_err:?}"
    );

    // Python 2 is explicitly rejected by verify_python_executable.
    let py2_err = verify_python_executable(&py2_path.to_string_lossy()).unwrap_err();
    assert!(
        py2_err.contains("not Python 3"),
        "expected Python 2 rejection, got: {py2_err}"
    );

    // Real Python 3 assertion failure still returns Ok(StepResult) with nonzero exit.
    let real_wd = AttemptWorkdir::new(tmp.path());
    let fail = real_wd
        .run_python("assert", "assert False, 'genuine failure'\n")
        .unwrap();
    assert!(!fail.ok());
    assert!(fail.output.contains("genuine failure"));
}
