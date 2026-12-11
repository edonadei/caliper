//! Evaluation runner: attempt scheduling, hooks, cancellation, and result assembly.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::path::Path;
use std::sync::Mutex;
use std::thread;

use caliper_core::{
    spec_name, AggregateScore, AttemptResult, EffortSource, EvalSpec, HookFailure, HookPhase,
    Outcome, RunMeta, RunResults, TaskResult, TaskSpec, ERA_INSTALL_AND_DISCOVER,
};
use caliper_domain::activation::ActivationDetector;
use caliper_domain::attempt::{assemble_attempt, AssembledAttempt, AttemptEnded, SetupFailed};
use caliper_domain::retry::invoke_with_retry;
use caliper_domain::sandbox::SpecSandbox;
use caliper_runtime::{cancel, snapshot_skill, AttemptWorkdir, SkillFetcher, WorkdirError};
use chrono::Utc;
use thiserror::Error;

use crate::base::{HarnessBackend, HarnessError};
use crate::environment::{resolve_environment, EnvironmentError};
use crate::judge::{Judge, JudgeAdapter, WorkdirAdapter};
use crate::path_util::{resolve_path, tail_chars};

fn is_fail_fast_outcome(outcome: Outcome) -> bool {
    matches!(outcome, Outcome::InfraError | Outcome::Timeout)
}

/// Fatal abort raised after stopping the run while preserving all finished attempts.
#[derive(Debug)]
pub struct RunAborted {
    pub cause: HarnessError,
    pub results: RunResults,
}

impl fmt::Display for RunAborted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.cause)
    }
}

impl std::error::Error for RunAborted {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.cause)
    }
}

/// Error returned by [`run`].
#[derive(Debug, Error)]
pub enum RunError {
    #[error("{0}")]
    InvalidInput(String),
    #[error(transparent)]
    Environment(#[from] EnvironmentError),
    #[error(transparent)]
    Aborted(Box<RunAborted>),
}

impl RunError {
    pub fn aborted(&self) -> Option<&RunAborted> {
        match self {
            Self::Aborted(a) => Some(a),
            _ => None,
        }
    }

    pub fn into_aborted(self) -> Option<RunAborted> {
        match self {
            Self::Aborted(a) => Some(*a),
            _ => None,
        }
    }
}

/// Event emitted each time one attempt finishes and is recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptEvent {
    pub task_id: String,
    pub attempt: usize,
    pub outcome: Outcome,
}

/// Callback fired whenever an individual attempt finishes.
pub type AttemptDoneCallback<'a> = Box<dyn Fn(AttemptEvent) + Send + Sync + 'a>;

/// Callback fired whenever all attempts for a task finish.
pub type TaskDoneCallback<'a> = Box<dyn Fn(&TaskResult) + Send + Sync + 'a>;

/// Callback receiving non-fatal run warnings.
pub type WarningCallback<'a> = Box<dyn Fn(&str) + Send + Sync + 'a>;

/// Callback fired once after environment resolution and before spawning attempts.
pub type BeforeAttemptsCallback<'a> = Box<dyn FnOnce() + 'a>;

/// Configuration and callbacks for [`run`].
pub struct RunOptions<'a> {
    pub k: usize,
    pub workers: usize,
    pub timeout: u64,
    pub ablate: Vec<String>,
    pub fail_fast_unusable: usize,
    pub user_customizations: Option<bool>,
    pub step_timeouts: BTreeMap<String, u64>,
    pub fetcher: Option<&'a mut SkillFetcher>,
    pub on_attempt_done: Option<AttemptDoneCallback<'a>>,
    pub on_task_done: Option<TaskDoneCallback<'a>>,
    pub on_warning: Option<WarningCallback<'a>>,
    pub before_attempts: Option<BeforeAttemptsCallback<'a>>,
}

impl Default for RunOptions<'_> {
    fn default() -> Self {
        Self {
            k: 3,
            workers: 4,
            timeout: 120,
            ablate: Vec::new(),
            fail_fast_unusable: 0,
            user_customizations: None,
            step_timeouts: BTreeMap::new(),
            fetcher: None,
            on_attempt_done: None,
            on_task_done: None,
            on_warning: None,
            before_attempts: None,
        }
    }
}

fn normalize_spec_task_ids(spec: &EvalSpec) -> EvalSpec {
    let mut normalized = spec.clone();
    for (idx, task) in normalized.tasks.iter_mut().enumerate() {
        if task.id.is_empty() {
            task.id = format!("task-{:03}", idx + 1);
        }
    }
    normalized
}

fn effort_source_rank(src: EffortSource) -> u8 {
    match src {
        EffortSource::Reported => 0,
        EffortSource::Named => 1,
        EffortSource::Config => 2,
    }
}

fn pick_consensus(
    req: Option<&str>,
    vals: impl IntoIterator<Item = String>,
    what: &str,
    pfx: &str,
    on_warning: Option<&(dyn Fn(&str) + Send + Sync)>,
) -> Option<String> {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for v in vals {
        if !v.is_empty() {
            *counts.entry(v).or_insert(0) += 1;
        }
    }
    if counts.is_empty() {
        return req.map(str::to_string);
    }
    let mut ranked: Vec<(String, usize)> = counts.into_iter().collect();
    ranked.sort_by(|(va, ca), (vb, cb)| cb.cmp(ca).then_with(|| va.cmp(vb)));
    let actual = ranked[0].0.clone();

    if let Some(warn) = on_warning {
        if ranked.len() > 1 {
            let mixed = ranked
                .iter()
                .map(|(val, cnt)| format!("'{val}' ×{cnt}"))
                .collect::<Vec<_>>()
                .join(", ");
            warn(&format!(
                "{pfx}Different {what}s ({mixed}); recording '{actual}'."
            ));
        } else if let Some(requested) = req.filter(|r| !r.is_empty()) {
            if actual != requested {
                warn(&format!(
                    "{pfx}Requested {what} '{requested}', ran '{actual}'."
                ));
            }
        }
    }

    Some(actual)
}

/// Execute `spec` for `options.k` attempts per task and assemble [`RunResults`] (docs/adr/0018).
pub fn run(
    spec: &EvalSpec,
    spec_path: &Path,
    harness: &dyn HarnessBackend,
    judge: &dyn Judge,
    mut options: RunOptions<'_>,
) -> Result<RunResults, RunError> {
    if options.k < 1 {
        return Err(RunError::InvalidInput(format!(
            "k must be at least 1, not {}",
            options.k
        )));
    }
    cancel::reset();

    let spec = normalize_spec_task_ids(spec);
    let warn_fn = options.on_warning.as_deref();

    let env = resolve_environment(
        &spec,
        spec_path,
        harness,
        &options.ablate,
        options.user_customizations,
        options.timeout,
        options.fetcher.take(),
        warn_fn.map(|f| f as &dyn Fn(&str)),
    )?;

    if let Some(cb) = options.before_attempts.take() {
        cb();
    }

    let refs = &env.base.skill_refs;
    let skill_names: Vec<String> = refs.iter().map(|r| r.name.clone()).collect();
    let judged = spec
        .tasks
        .iter()
        .any(|t| t.expect.as_deref().is_some_and(|s| !s.is_empty()));
    let cli_version = harness.cli_version(false);
    let judge_cli_version = if judged { judge.cli_version() } else { None };
    let spec_dir = resolve_path(spec_path)
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    let snapshots = refs
        .iter()
        .map(|r| snapshot_skill(r, &env.base.forbidden_files))
        .collect();
    let box_sandbox = SpecSandbox::from_spec(&spec, spec_path);
    let detector = ActivationDetector::new(&skill_names, harness.activation_tool_names());

    let fatal: Mutex<Vec<HarnessError>> = Mutex::new(Vec::new());
    let hooks: Mutex<Vec<HookFailure>> = Mutex::new(Vec::new());
    let collected: Mutex<BTreeMap<String, Vec<AssembledAttempt>>> = Mutex::new(
        spec.tasks
            .iter()
            .map(|t| (t.id.clone(), Vec::new()))
            .collect(),
    );

    let on_attempt_done = options.on_attempt_done.as_deref();
    let fail_fast_unusable = options.fail_fast_unusable;
    let step_timeouts = &options.step_timeouts;

    let run_one = |task: &TaskSpec, num: usize| -> Option<AssembledAttempt> {
        if cancel::requested() {
            return None;
        }
        let mut failures: Vec<HookFailure> = Vec::new();

        let run_hook = |wd: &AttemptWorkdir,
                        phase: HookPhase,
                        failures: &mut Vec<HookFailure>|
         -> Result<Option<String>, WorkdirError> {
            let cmd = match phase {
                HookPhase::Setup => task.setup.as_deref(),
                HookPhase::Cleanup => task.cleanup.as_deref(),
            };
            let Some(cmd) = cmd.filter(|s| !s.is_empty()) else {
                return Ok(None);
            };
            let step = wd.run_shell(phase.as_str(), cmd)?;
            if step.ok() {
                return Ok(None);
            }
            failures.push(HookFailure {
                task_id: task.id.clone(),
                attempt: num,
                phase,
                exit_code: step.exit_code,
                output: tail_chars(&step.output, 4000).to_string(),
            });
            if let Some(secs) = step.timed_out_after {
                Ok(Some(format!("{phase} timed out after {secs}s")))
            } else {
                Ok(Some(format!("{phase} exited {}", step.exit_code)))
            }
        };

        let mut wd = AttemptWorkdir::new(&spec_dir);
        for (phase, &secs) in step_timeouts {
            wd.set_timeout(phase.clone(), secs);
        }
        if let Err(err) = wd.enter() {
            let mut f = fatal.lock().unwrap_or_else(|e| e.into_inner());
            f.push(HarnessError::Configuration(format!(
                "failed to create attempt workdir: {err}"
            )));
            cancel::request();
            return None;
        }

        let body_outcome: Result<Option<AssembledAttempt>, HarnessError> = (|| {
            let setup_reason = match run_hook(&wd, HookPhase::Setup, &mut failures) {
                Ok(r) => r,
                Err(WorkdirError::Cancelled(sc)) => return Err(HarnessError::Cancelled(sc)),
                Err(err) => return Err(HarnessError::Configuration(err.to_string())),
            };

            let (ended, retries): (AttemptEnded, usize) = if let Some(reason) = setup_reason {
                (AttemptEnded::SetupFailed(SetupFailed::new(reason)), 0)
            } else if cancel::requested() {
                return Ok(None);
            } else {
                let mut harness_err: Option<HarnessError> = None;
                let retried = invoke_with_retry(
                    || {
                        let ctx = env.context(task, num, &wd);
                        match harness.run(&ctx) {
                            Ok(res) => res,
                            Err(err) => {
                                harness_err = Some(err);
                                AttemptResult::new(Vec::new(), "", 1, 0.0)
                            }
                        }
                    },
                    None,
                    cancel::sleep_unless_stopped,
                );
                if let Some(err) = harness_err {
                    return Err(err);
                }
                let inv = retried.map_err(HarnessError::SpendingCap)?;
                (AttemptEnded::Ran(inv.result), inv.retries)
            };

            let wd_adapter = WorkdirAdapter::new(&wd);
            let judge_adapter = JudgeAdapter::new(judge);
            let expected_act = env.expected_activation(task);
            let history = env.histories.get(&task.id).map(Vec::as_slice);

            let assembled = assemble_attempt(
                ended,
                num,
                task,
                &wd_adapter,
                expected_act.as_deref(),
                &detector,
                &box_sandbox,
                &judge_adapter,
                retries,
                history,
            );
            if let Some(err) = judge_adapter.take_error() {
                return Err(err);
            }
            Ok(assembled)
        })();

        // Always run cleanup hook regardless of how the attempt ended.
        let _ = run_hook(&wd, HookPhase::Cleanup, &mut failures);
        if !failures.is_empty() {
            let mut h = hooks.lock().unwrap_or_else(|e| e.into_inner());
            h.extend(failures.iter().cloned());
        }
        drop(wd);

        let mut assembled = match body_outcome {
            Ok(Some(a)) => a,
            Ok(None) => return None,
            Err(err) if err.is_cancelled() => return None,
            Err(err) => {
                let mut f = fatal.lock().unwrap_or_else(|e| e.into_inner());
                f.push(err);
                drop(f);
                cancel::request();
                return None;
            }
        };

        assembled.record.hook_failures.extend(failures);
        if let Some(cb) = on_attempt_done {
            cb(AttemptEvent {
                task_id: task.id.clone(),
                attempt: num,
                outcome: assembled.record.outcome,
            });
        }
        Some(assembled)
    };

    let run_attempts = |task: &TaskSpec, nums: &[usize]| -> Vec<AssembledAttempt> {
        let mut items = Vec::new();
        let mut streak = 0usize;
        for &num in nums {
            let Some(item) = run_one(task, num) else {
                break;
            };
            let out = item.record.outcome;
            items.push(item);
            if is_fail_fast_outcome(out) || !out.is_execution_noise() {
                streak = if is_fail_fast_outcome(out) {
                    streak + 1
                } else {
                    0
                };
            }
            if fail_fast_unusable > 0 && streak >= fail_fast_unusable {
                break;
            }
        }
        items
    };

    // Exact scheduling from caliper/runner.py:
    // - fail_fast_unusable == 0: round-robin single attempts across tasks so every task is sampled early.
    // - fail_fast_unusable > 0: sequential attempts per task so consecutive streaks stay ordered.
    let batches: Vec<Vec<usize>> = if fail_fast_unusable > 0 {
        vec![(1..=options.k).collect()]
    } else {
        (1..=options.k).map(|n| vec![n]).collect()
    };

    let mut queue: VecDeque<(&TaskSpec, Vec<usize>)> = VecDeque::new();
    for batch in &batches {
        for task in &spec.tasks {
            queue.push_back((task, batch.clone()));
        }
    }

    let job_queue = Mutex::new(queue);
    let worker_count = options
        .workers
        .max(1)
        .min(spec.tasks.len().saturating_mul(options.k).max(1));

    thread::scope(|scope| {
        for _ in 0..worker_count {
            let job_queue = &job_queue;
            let collected = &collected;
            let run_attempts = &run_attempts;
            scope.spawn(move || loop {
                let job = {
                    let mut q = job_queue.lock().unwrap_or_else(|e| e.into_inner());
                    q.pop_front()
                };
                let Some((task, nums)) = job else {
                    break;
                };
                let finished = run_attempts(task, &nums);
                if !finished.is_empty() {
                    let mut map = collected.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(bucket) = map.get_mut(&task.id) {
                        bucket.extend(finished);
                    }
                }
            });
        }
    });

    let mut collected = collected.into_inner().unwrap_or_else(|e| e.into_inner());
    let mut sorted_tasks: Vec<&TaskSpec> = spec.tasks.iter().collect();
    sorted_tasks.sort_by(|a, b| a.id.cmp(&b.id));

    let mut task_results: Vec<TaskResult> = Vec::with_capacity(sorted_tasks.len());
    let mut all_ran: Vec<AssembledAttempt> = Vec::new();
    for task in sorted_tasks {
        let mut group = collected.remove(&task.id).unwrap_or_default();
        group.sort_by_key(|a| a.record.attempt);
        let recs: Vec<_> = group.iter().map(|a| a.record.clone()).collect();
        let res = TaskResult {
            task_id: task.id.clone(),
            task_name: task.name.clone(),
            attempts: recs,
            activation_expected: env.expected_activation(task),
            expect: task.expect.clone(),
            prompt: Some(task.prompt.clone()),
        };
        if res.attempts.len() < options.k {
            if let Some(cb) = options.on_task_done.as_deref() {
                cb(&res);
            }
        }
        all_ran.extend(group);
        task_results.push(res);
    }

    let efforts: Vec<(String, EffortSource)> = all_ran
        .iter()
        .filter_map(|a| match (&a.effort, a.effort_source) {
            (Some(lvl), Some(src)) if !lvl.is_empty() => Some((lvl.clone(), src)),
            _ => None,
        })
        .collect();

    let effort = pick_consensus(
        harness.effort(),
        efforts.iter().map(|(lvl, _)| lvl.clone()),
        "effort",
        "",
        warn_fn,
    );
    let mut effort_src = harness.effort().map(|_| EffortSource::Named);
    if !efforts.is_empty() {
        if let Some(ref chosen) = effort {
            if let Some(best_src) = efforts
                .iter()
                .filter(|(lvl, _)| lvl == chosen)
                .map(|(_, src)| *src)
                .min_by_key(|src| effort_source_rank(*src))
            {
                effort_src = Some(best_src);
            }
        }
    }

    let custom_lists: Vec<&Vec<String>> = all_ran
        .iter()
        .filter_map(|a| a.loaded_user_customizations.as_ref())
        .collect();
    let loaded_user_customizations = if custom_lists.is_empty() {
        None
    } else {
        let mut union = BTreeSet::new();
        for list in custom_lists {
            for item in list {
                union.insert(item.clone());
            }
        }
        Some(union.into_iter().collect())
    };

    let mut hook_failures = hooks.into_inner().unwrap_or_else(|e| e.into_inner());
    hook_failures.sort_by(|a, b| {
        a.task_id
            .cmp(&b.task_id)
            .then_with(|| a.attempt.cmp(&b.attempt))
            .then_with(|| (a.phase != HookPhase::Setup).cmp(&(b.phase != HookPhase::Setup)))
    });

    let mut mcp_servers: Vec<String> = env
        .base
        .mcp_servers
        .as_ref()
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    mcp_servers.sort();

    let model = pick_consensus(
        harness.model(),
        all_ran.iter().filter_map(|a| a.resolved_model.clone()),
        "model",
        "",
        warn_fn,
    );
    let judge_model = pick_consensus(
        judge.model(),
        all_ran.iter().filter_map(|a| a.judge_model.clone()),
        "model",
        "Judge: ",
        warn_fn,
    );

    let meta = RunMeta {
        spec: spec_name(spec_path),
        timestamp: Utc::now(),
        k: options.k,
        backend: harness.name().to_string(),
        model,
        effort,
        effort_source: effort_src,
        era: Some(ERA_INSTALL_AND_DISCOVER.to_string()),
        ablated: env.ablated,
        mcp_servers: Some(mcp_servers),
        user_customizations: env.base.user_customizations,
        loaded_user_customizations,
        judge_backend: Some(judge.backend().to_string()),
        judge_model,
        judge_effort: judge.effort().map(str::to_string),
        judge_prompt_version: if judged {
            judge.prompt_version().map(str::to_string)
        } else {
            None
        },
        cli_version,
        judge_cli_version,
        interrupted: cancel::requested(),
        hook_failures,
    };

    let aggregate = AggregateScore::from_task_results(&task_results, options.k, Some(&skill_names));
    let results = RunResults {
        run: meta,
        skill_snapshots: snapshots,
        task_results,
        aggregate,
    };

    let mut fatal_errors = fatal.into_inner().unwrap_or_else(|e| e.into_inner());
    if !fatal_errors.is_empty() {
        let cause = fatal_errors.remove(0);
        return Err(RunError::Aborted(Box::new(RunAborted { cause, results })));
    }

    Ok(results)
}
