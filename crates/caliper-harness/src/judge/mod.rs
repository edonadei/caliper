//! Evaluation judges (static `assert:` scripts and LLM autorater over `run_prompt`).

pub mod base;
pub mod eval_judge;

pub use base::{Judge, JudgeAdapter, WorkdirAdapter};
pub use caliper_core::JudgeResult;
pub use eval_judge::{
    compute_prompt_version, render_judge_prompt, EvalJudge, TurnLike, JUDGE_PROMPT_VERSION,
};
