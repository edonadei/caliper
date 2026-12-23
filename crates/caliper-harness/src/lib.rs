//! Caliper agent harnesses, MCP preflight, planted history, user layer, judge, environment, and runner.
//!
//! Concrete backend implementations live in a private `backends` module and are reachable only
//! through [`get_harness`] (enforcing ADR 0044 at compile time).

mod backends;
mod path_util;

pub mod base;
pub mod cli_config;
pub mod environment;
pub mod history;
pub mod judge;
pub mod mcp;
mod mcp_remote;
pub mod runner;
pub mod user_layer;

pub use backends::get_harness;
pub use base::{
    AgentReport, CliHarness, CliHarnessHooks, CommandSpec, HarnessBackend, HarnessError,
    ProbeOutput, PromptCall, ScopeGuard, StderrMode,
};
pub use caliper_core::{
    AttemptResult, ConversationTurn, JudgeResult, ProcessResult, PromptResult, RunContext,
};
pub use environment::{
    choose_user_customizations, resolve_environment, EnvironmentError, RunEnvironment,
    UserCustomizations, UserCustomizationsSource, GENERIC_HISTORY_HINT,
};
pub use judge::{
    compute_prompt_version, render_judge_prompt, EvalJudge, Judge, JUDGE_PROMPT_VERSION,
};
pub use mcp::{resolve_declared_paths, McpPreflightInterrupted};
pub use runner::{run, AttemptEvent, RunAborted, RunError, RunOptions};
