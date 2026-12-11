//! Judge trait and adapters bridging `caliper-runtime` / `caliper-harness` to `caliper-domain`.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use caliper_core::{ConversationTurn, JudgeResult, PlantedTurn, StepResult, TaskSpec};
use caliper_domain::attempt::{AttemptWorkdirLike, JudgeLike};
use caliper_runtime::{AttemptWorkdir, StepCancelled, WorkdirError};

use crate::base::HarnessError;

pub(crate) const STEP_CANCELLED_PREFIX: &str = "__caliper_step_cancelled__:";
pub(crate) const PYTHON_UNAVAILABLE_PREFIX: &str = "__caliper_python_unavailable__:";

/// Evaluation judge seam depended on by `runner` (docs/adr/0003).
pub trait Judge: Send + Sync {
    fn backend(&self) -> &str;

    fn model(&self) -> Option<&str> {
        None
    }

    fn effort(&self) -> Option<&str> {
        None
    }

    fn prompt_version(&self) -> Option<&str> {
        None
    }

    fn cli_version(&self) -> Option<String> {
        None
    }

    fn evaluate(
        &self,
        task: &TaskSpec,
        transcript: &[ConversationTurn],
        workdir: &dyn AttemptWorkdirLike,
        history: Option<&[PlantedTurn]>,
    ) -> Result<JudgeResult, HarnessError>;
}

/// Bridges [`AttemptWorkdir`] into [`caliper_domain::attempt::AttemptWorkdirLike`].
pub struct WorkdirAdapter<'a> {
    inner: &'a AttemptWorkdir,
}

impl<'a> WorkdirAdapter<'a> {
    pub fn new(inner: &'a AttemptWorkdir) -> Self {
        Self { inner }
    }
}

impl AttemptWorkdirLike for WorkdirAdapter<'_> {
    fn spec_dir(&self) -> &Path {
        self.inner.spec_dir()
    }

    fn path(&self) -> PathBuf {
        self.inner.path()
    }

    fn run_python(&self, phase: &str, code: &str) -> Result<StepResult, String> {
        match self.inner.run_python(phase, code) {
            Ok(step) => Ok(step),
            Err(WorkdirError::Cancelled(StepCancelled { phase })) => {
                Err(format!("{STEP_CANCELLED_PREFIX}{phase}"))
            }
            Err(WorkdirError::PythonUnavailable(detail)) => {
                Err(format!("{PYTHON_UNAVAILABLE_PREFIX}{detail}"))
            }
            Err(err) => Err(err.to_string()),
        }
    }
}

/// Bridges [`Judge`] into [`caliper_domain::attempt::JudgeLike`], capturing fatal or
/// cancellation errors so `runner` can handle them after `assemble_attempt`.
pub struct JudgeAdapter<'a> {
    inner: &'a dyn Judge,
    error: RefCell<Option<HarnessError>>,
}

impl<'a> JudgeAdapter<'a> {
    pub fn new(inner: &'a dyn Judge) -> Self {
        Self {
            inner,
            error: RefCell::new(None),
        }
    }

    /// Take any fatal or cancellation error raised by the underlying judge.
    pub fn take_error(&self) -> Option<HarnessError> {
        self.error.borrow_mut().take()
    }
}

impl JudgeLike for JudgeAdapter<'_> {
    fn evaluate(
        &self,
        task: &TaskSpec,
        transcript: &[ConversationTurn],
        workdir: &dyn AttemptWorkdirLike,
        history: Option<&[PlantedTurn]>,
    ) -> JudgeResult {
        match self.inner.evaluate(task, transcript, workdir, history) {
            Ok(verdict) => verdict,
            Err(err) => {
                *self.error.borrow_mut() = Some(err);
                JudgeResult::new(false)
            }
        }
    }
}
