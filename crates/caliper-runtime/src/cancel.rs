//! Process-global cooperative cancellation for in-flight runs and subprocesses.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use sysinfo::{Pid, ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System, UpdateKind};

/// Environment variable tagging subprocesses belonging to one tracked step/attempt.
pub const PROCESS_TAG: &str = "CALIPER_PROCESS_TAG";

static NEXT_HANDLE_ID: AtomicU64 = AtomicU64::new(1);

struct StopSignal {
    flag: AtomicBool,
    lock: Mutex<bool>,
    condvar: Condvar,
}

impl StopSignal {
    fn new() -> Self {
        Self {
            flag: AtomicBool::new(false),
            lock: Mutex::new(false),
            condvar: Condvar::new(),
        }
    }

    fn is_set(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    fn set(&self) {
        let mut guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        *guard = true;
        self.flag.store(true, Ordering::SeqCst);
        self.condvar.notify_all();
    }

    fn clear(&self) {
        let mut guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        *guard = false;
        self.flag.store(false, Ordering::SeqCst);
    }

    fn wait_timeout(&self, seconds: f64) -> bool {
        if self.is_set() {
            return true;
        }
        if !seconds.is_finite() || seconds <= 0.0 {
            return false;
        }
        let duration = Duration::from_secs_f64(seconds);
        let deadline = Instant::now() + duration;
        let mut guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        while !*guard {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (next, _) = self
                .condvar
                .wait_timeout(guard, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            guard = next;
        }
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct TrackedProc {
    pid: u32,
    start_time: u64,
}

struct LiveEntry {
    handle: ProcessHandle,
    descendants: HashSet<TrackedProc>,
    tag: Option<String>,
}

#[derive(Default)]
struct Registry {
    killed: HashSet<u64>,
    live: HashMap<u64, LiveEntry>,
}

static STOP: LazyLock<StopSignal> = LazyLock::new(StopSignal::new);
static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(|| Mutex::new(Registry::default()));

/// Unique identity for one spawned subprocess (prevents PID-reuse false positives).
#[derive(Debug, Clone)]
pub struct ProcessHandle {
    id: u64,
    pid: u32,
    start_time: Option<u64>,
    exited: Arc<AtomicBool>,
}

impl ProcessHandle {
    /// Create a fresh handle for a live OS process `pid`.
    pub fn new(pid: u32) -> Self {
        let id = NEXT_HANDLE_ID.fetch_add(1, Ordering::Relaxed);
        let start_time = query_start_time(pid);
        Self {
            id,
            pid,
            start_time,
            exited: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Create a fresh handle for a `std::process::Child`.
    pub fn for_child(child: &std::process::Child) -> Self {
        Self::new(child.id())
    }

    /// Unique tracking ID of this process instance.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// OS process ID.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Mark the process as having already exited (after `wait`/`try_wait` reaped it).
    pub fn mark_exited(&self) {
        self.exited.store(true, Ordering::SeqCst);
    }

    /// Return `true` while this process instance is still running (excluding zombies/reused PIDs).
    pub fn is_alive(&self) -> bool {
        if self.exited.load(Ordering::SeqCst) {
            return false;
        }
        process_is_running(self.pid, self.start_time)
    }

    /// Return `true` if `cancel` killed this process instance while it was running.
    pub fn was_killed(&self) -> bool {
        was_killed(self.id)
    }
}

/// Return whether cooperative cancellation has been requested.
pub fn requested() -> bool {
    STOP.is_set()
}

/// Sleep up to `seconds`, waking early if cancellation is requested.
///
/// Returns `true` if cancellation was requested before the timeout elapsed.
pub fn sleep_unless_stopped(seconds: f64) -> bool {
    STOP.wait_timeout(seconds)
}

/// Clear the cancellation flag and all tracked/killed registries.
pub fn reset() {
    STOP.clear();
    let mut reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    reg.killed.clear();
    reg.live.clear();
}

/// Request cooperative cancellation and kill every currently tracked process.
pub fn request() {
    STOP.set();
    let live_handles: Vec<ProcessHandle> = {
        let reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
        reg.live.values().map(|e| e.handle.clone()).collect()
    };
    for handle in live_handles {
        kill_handle(&handle);
    }
}

/// RAII guard that keeps a subprocess registered with `cancel` and runs its 20ms tree watcher.
///
/// Dropping the guard stops the watcher and removes the process from live/descendants/tags
/// registries while preserving its `was_killed` record.
pub struct TrackGuard {
    handle: ProcessHandle,
    stopped: Arc<(Mutex<bool>, Condvar)>,
    watcher: Option<JoinHandle<()>>,
}

impl TrackGuard {
    /// Return the tracked [`ProcessHandle`].
    pub fn handle(&self) -> &ProcessHandle {
        &self.handle
    }

    /// Return the unique tracking ID of the tracked process.
    pub fn id(&self) -> u64 {
        self.handle.id()
    }
}

impl Drop for TrackGuard {
    fn drop(&mut self) {
        {
            let (lock, cvar) = &*self.stopped;
            let mut flag = lock.lock().unwrap_or_else(|e| e.into_inner());
            *flag = true;
            cvar.notify_all();
        }
        if let Some(watcher) = self.watcher.take() {
            let _ = watcher.join();
        }
        let mut reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
        reg.live.remove(&self.handle.id);
    }
}

/// Track `pid` by creating a new [`ProcessHandle`].
pub fn track(pid: u32, cancel_if_requested: bool, process_tag: Option<&str>) -> TrackGuard {
    let handle = ProcessHandle::new(pid);
    track_handle(&handle, cancel_if_requested, process_tag)
}

/// Track an existing [`ProcessHandle`] until the returned [`TrackGuard`] is dropped.
pub fn track_handle(
    handle: &ProcessHandle,
    cancel_if_requested: bool,
    process_tag: Option<&str>,
) -> TrackGuard {
    let tracked = handle.clone();
    {
        let mut reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
        reg.live.insert(
            tracked.id,
            LiveEntry {
                handle: tracked.clone(),
                descendants: HashSet::new(),
                tag: process_tag.map(str::to_string),
            },
        );
    }

    let stopped = Arc::new((Mutex::new(false), Condvar::new()));
    let watch_stopped = Arc::clone(&stopped);
    let watch_handle = tracked.clone();

    let watcher = thread::Builder::new()
        .name("caliper-process-tree".to_string())
        .spawn(move || {
            let mut sys = System::new();
            let (lock, cvar) = &*watch_stopped;
            loop {
                {
                    let flag = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if *flag {
                        return;
                    }
                }
                let children = collect_descendants(&mut sys, watch_handle.pid);
                {
                    let mut reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(entry) = reg.live.get_mut(&watch_handle.id) {
                        entry.descendants.extend(children);
                    } else {
                        return;
                    }
                }
                if !watch_handle.is_alive() {
                    return;
                }
                let flag = lock.lock().unwrap_or_else(|e| e.into_inner());
                if *flag {
                    return;
                }
                let (next, _) = cvar
                    .wait_timeout(flag, Duration::from_millis(20))
                    .unwrap_or_else(|e| e.into_inner());
                if *next {
                    return;
                }
            }
        })
        .ok();

    let guard = TrackGuard {
        handle: tracked.clone(),
        stopped,
        watcher,
    };

    if cancel_if_requested && requested() {
        kill_handle(&tracked);
    }

    guard
}

/// Return `true` if `cancel` killed the process with tracking `id` while it was still running.
pub fn was_killed(id: u64) -> bool {
    let reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    reg.killed.contains(&id)
}

/// Kill a tracked process by its tracking `id`, along with all descendants and tagged tools.
pub fn kill(id: u64) {
    let handle = {
        let reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
        reg.live.get(&id).map(|e| e.handle.clone())
    };
    if let Some(handle) = handle {
        kill_handle(&handle);
    }
}

/// Kill a process by [`ProcessHandle`], whether or not it is currently inside a [`TrackGuard`].
pub fn kill_handle(handle: &ProcessHandle) {
    let (mut desc, tag): (HashSet<TrackedProc>, Option<String>) = {
        let reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
        match reg.live.get(&handle.id) {
            Some(entry) => (entry.descendants.clone(), entry.tag.clone()),
            None => (HashSet::new(), None),
        }
    };

    let mut sys = System::new();
    desc.extend(collect_descendants(&mut sys, handle.pid));
    if let Some(ref tag_val) = tag {
        desc.extend(
            tagged_processes(tag_val)
                .into_iter()
                .filter(|c| c.pid != handle.pid),
        );
    }

    let running_desc: Vec<TrackedProc> = filter_running(&mut sys, desc);
    let proc_alive = handle.is_alive();
    if proc_alive {
        let mut reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
        reg.killed.insert(handle.id);
    } else if running_desc.is_empty() {
        return;
    }

    kill_all(&running_desc);
    kill_process_group_or_pid(handle.pid, proc_alive);
    wait_procs(&running_desc, Duration::from_secs(1));

    if let Some(ref tag_val) = tag {
        let late: Vec<TrackedProc> = tagged_processes(tag_val)
            .into_iter()
            .filter(|c| c.pid != handle.pid)
            .collect();
        kill_all(&late);
    }
}

/// Kill a process by raw OS `pid`, delegating to tracked metadata if registered.
pub fn kill_pid(pid: u32) {
    let tracked: Vec<ProcessHandle> = {
        let reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
        reg.live
            .values()
            .filter(|e| e.handle.pid == pid)
            .map(|e| e.handle.clone())
            .collect()
    };
    if !tracked.is_empty() {
        for handle in tracked {
            kill_handle(&handle);
        }
        return;
    }
    let handle = ProcessHandle::new(pid);
    kill_handle(&handle);
}

/// Number of currently tracked live processes (for tests/diagnostics).
pub fn live_count() -> usize {
    let reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    reg.live.len()
}

/// PIDs of remembered descendants for tracked process `id` (for tests/diagnostics).
pub fn descendants_of(id: u64) -> Vec<u32> {
    let reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    let mut pids: Vec<u32> = reg
        .live
        .get(&id)
        .map(|entry| entry.descendants.iter().map(|c| c.pid).collect())
        .unwrap_or_default();
    pids.sort_unstable();
    pids
}

/// Return `true` if tracked process `id` currently has a registered `CALIPER_PROCESS_TAG`.
pub fn has_tag(id: u64) -> bool {
    let reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    reg.live.get(&id).is_some_and(|entry| entry.tag.is_some())
}

/// Number of tracked processes currently holding a `CALIPER_PROCESS_TAG` (for tests).
pub fn tag_count() -> usize {
    let reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    reg.live.values().filter(|e| e.tag.is_some()).count()
}

fn query_start_time(pid: u32) -> Option<u64> {
    let mut sys = System::new();
    let target = Pid::from_u32(pid);
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[target]),
        true,
        ProcessRefreshKind::nothing(),
    );
    sys.process(target).map(|p| p.start_time())
}

fn is_active_status(status: ProcessStatus) -> bool {
    !matches!(status, ProcessStatus::Zombie | ProcessStatus::Dead)
}

fn process_is_running(pid: u32, expected_start: Option<u64>) -> bool {
    let mut sys = System::new();
    let target = Pid::from_u32(pid);
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[target]),
        true,
        ProcessRefreshKind::nothing(),
    );
    match sys.process(target) {
        Some(proc) => {
            if !is_active_status(proc.status()) {
                return false;
            }
            if let Some(expected) = expected_start {
                if proc.start_time() != expected {
                    return false;
                }
            }
            true
        }
        None => false,
    }
}

fn collect_descendants(sys: &mut System, root_pid: u32) -> Vec<TrackedProc> {
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing());
    let mut children_map: HashMap<u32, Vec<TrackedProc>> = HashMap::new();
    for (pid, proc) in sys.processes() {
        if let Some(parent) = proc.parent() {
            children_map
                .entry(parent.as_u32())
                .or_default()
                .push(TrackedProc {
                    pid: pid.as_u32(),
                    start_time: proc.start_time(),
                });
        }
    }
    let mut found = Vec::new();
    let mut visited = HashSet::new();
    visited.insert(root_pid);
    let mut queue = VecDeque::new();
    queue.push_back(root_pid);
    while let Some(curr) = queue.pop_front() {
        if let Some(kids) = children_map.get(&curr) {
            for &kid in kids {
                if visited.insert(kid.pid) {
                    found.push(kid);
                    queue.push_back(kid.pid);
                }
            }
        }
    }
    found
}

fn tagged_processes(tag: &str) -> Vec<TrackedProc> {
    let mut sys = System::new();
    sys.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing().with_environ(UpdateKind::Always),
    );
    let needle = OsString::from(format!("{PROCESS_TAG}={tag}"));
    let mut matches = Vec::new();
    for (pid, proc) in sys.processes() {
        if is_active_status(proc.status()) && proc.environ().iter().any(|entry| entry == &needle) {
            matches.push(TrackedProc {
                pid: pid.as_u32(),
                start_time: proc.start_time(),
            });
        }
    }
    matches
}

fn filter_running(sys: &mut System, candidates: HashSet<TrackedProc>) -> Vec<TrackedProc> {
    if candidates.is_empty() {
        return Vec::new();
    }
    let pids: Vec<Pid> = candidates.iter().map(|c| Pid::from_u32(c.pid)).collect();
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&pids),
        true,
        ProcessRefreshKind::nothing(),
    );
    candidates
        .into_iter()
        .filter(|c| {
            sys.process(Pid::from_u32(c.pid))
                .is_some_and(|p| is_active_status(p.status()) && p.start_time() == c.start_time)
        })
        .collect()
}

fn kill_all(procs: &[TrackedProc]) {
    if procs.is_empty() {
        return;
    }
    let mut sys = System::new();
    let pids: Vec<Pid> = procs.iter().map(|c| Pid::from_u32(c.pid)).collect();
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&pids),
        true,
        ProcessRefreshKind::nothing(),
    );
    for c in procs {
        if let Some(proc) = sys.process(Pid::from_u32(c.pid)) {
            if proc.start_time() == c.start_time && is_active_status(proc.status()) {
                let _ = proc.kill();
            }
        }
    }
}

fn kill_process_group_or_pid(pid: u32, proc_alive: bool) {
    #[cfg(unix)]
    {
        let raw = pid as libc::pid_t;
        if raw > 0 {
            // SAFETY: killpg / kill are standard POSIX syscalls with a positive pid.
            unsafe {
                let _ = libc::killpg(raw, libc::SIGKILL);
                if proc_alive {
                    let _ = libc::kill(raw, libc::SIGKILL);
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        if proc_alive {
            let mut sys = System::new();
            let target = Pid::from_u32(pid);
            sys.refresh_processes_specifics(
                ProcessesToUpdate::Some(&[target]),
                true,
                ProcessRefreshKind::nothing(),
            );
            if let Some(proc) = sys.process(target) {
                let _ = proc.kill();
            }
        }
    }
}

fn wait_procs(procs: &[TrackedProc], timeout: Duration) {
    if procs.is_empty() {
        return;
    }
    let deadline = Instant::now() + timeout;
    let mut sys = System::new();
    let pids: Vec<Pid> = procs.iter().map(|c| Pid::from_u32(c.pid)).collect();
    loop {
        sys.refresh_processes_specifics(
            ProcessesToUpdate::Some(&pids),
            true,
            ProcessRefreshKind::nothing(),
        );
        let any_alive = procs.iter().any(|c| {
            sys.process(Pid::from_u32(c.pid))
                .is_some_and(|p| is_active_status(p.status()) && p.start_time() == c.start_time)
        });
        if !any_alive || Instant::now() >= deadline {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
}
