//! Caliper core schemas, backend registry, configuration, shared types, and tool-time primitives.
#![forbid(unsafe_code)]

pub mod backends;
pub mod config;
pub mod schema;
pub mod tool_time;
pub mod types;

#[cfg(kani)]
mod kani_proofs;

pub use backends::{
    get_backend, is_effort_word, is_valid_backend, mcp_server_of, mcp_tool_name,
    mcp_tool_separator, normalize_backend, Backend, BACKENDS, DEFAULT_BACKEND, EFFORT_WORDS,
    VALID_BACKENDS,
};
pub use config::config_home;
pub use schema::results::{
    pass_at_k, pass_hat_k, rows_in_spec_order, success_rate, AggregateScore, AttemptRecord,
    EffortSource, FileSnapshot, HookFailure, HookPhase, McpUsage, ObservedActivation, Outcome,
    OutcomeCounts, PooledCount, ResultsError, RunComparison, RunMeta, RunResults,
    SkillActivationStats, SkillDriftRecord, SkillSnapshot, TaskComparison, TaskResult, TaskScore,
    TokenUsage, ToolUsage, TranscriptTurn, UsageTotals, ERA_INSTALL_AND_DISCOVER,
    MCP_ABLATION_PREFIX,
};
pub use schema::spec::{
    assert_script_path, is_usable_spec_name, load_history, load_spec, parse_spec_str, parse_target,
    parse_yaml_unique, spec_name, EvalSpec, GitSkillSource, McpServer, PlantedShellCall,
    PlantedTurn, SandboxConfig, SkillEntry, SpecError, TaskSpec, DEFAULT_USER_CUSTOMIZATIONS,
};
pub use tool_time::{
    finite_number, finite_number_json, merge_intervals, valid_seconds, valid_seconds_json,
    ToolTimer,
};
pub use types::{
    json_dict, json_dict_file, last_assistant, AttemptResult, CliRefusal, ConfigSignal,
    ConversationTurn, JudgeResult, ProcessResult, PromptResult, RefusalKind, RunContext,
    SignalMarkers, SkillRef, StepResult, AUTH_MARKERS,
};
