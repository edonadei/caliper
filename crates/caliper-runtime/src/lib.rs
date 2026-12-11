//! Caliper execution runtime: cancellation, attempt workdir, runstore, skills, git fetch, snapshots, and ChatGPT auth.

pub mod cancel;
pub mod chatgpt;
pub mod fs_util;
pub mod runstore;
pub mod skillfetch;
pub mod skills;
pub mod skillsnapshot;
pub mod workdir;

pub use cancel::{ProcessHandle, TrackGuard, PROCESS_TAG};
pub use chatgpt::{
    chatgpt_account, ChatGPTAccount, ChatGPTAuthError, ChatGPTLoginError, ClockFn,
    DEFAULT_AUTH_ORIGIN, DEFAULT_CALLBACK_PORT, LOGIN_COMMAND, PLAN_SCOPE, RESOURCE,
};
pub use fs_util::write_private;
pub use runstore::{
    RunStore, RunStoreError, UnreadableRun, UnusableResultsRoot, CALIPER_DIR, RESULTS_DIR,
};
pub use skillfetch::{
    rmtree, FetchedSkill, SkillFetchError, SkillFetcher, SkillResolutionError,
    SkillResolutionErrorKind,
};
pub use skills::{
    apply_ablation, declared_slash_command, frontmatter, frontmatter_name, install_skills,
    installed_files, resolve_skills, resolve_skills_with_max_bytes, skill_body,
    undeclared_slash_commands, validate_activates, AblationError, AblationOutcome, EXCLUDE_DIRS,
    MAX_FILE_BYTES,
};
pub use skillsnapshot::snapshot_skill;
pub use workdir::{
    find_python, python_executable, verify_python_executable, AttemptWorkdir, StepCancelled,
    WorkdirError, STEP_TIMEOUTS,
};
