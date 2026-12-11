//! Private concrete CLI backend modules, reachable only through [`get_harness`] (docs/adr/0044).

mod antigravity;
mod claude_code;
mod codex;
mod hermes;
mod opencode;
mod pi;

use caliper_core::normalize_backend;

use crate::base::{HarnessBackend, HarnessError};

/// Instantiate the registered harness for `backend` (accepting aliases like `claude`, `agy`).
pub fn get_harness(
    backend: &str,
    model: Option<&str>,
    effort: Option<&str>,
) -> Result<Box<dyn HarnessBackend>, HarnessError> {
    match normalize_backend(backend) {
        "claude-code" => Ok(Box::new(claude_code::ClaudeCodeHarness::new(model, effort))),
        "codex" => Ok(Box::new(codex::CodexHarness::new(model, effort))),
        "hermes" => Ok(Box::new(hermes::HermesHarness::new(model, effort))),
        "pi" => Ok(Box::new(pi::PiHarness::new(model, effort))),
        "antigravity" => Ok(Box::new(antigravity::AntigravityHarness::new(
            model, effort,
        ))),
        "opencode" => Ok(Box::new(opencode::OpenCodeHarness::new(model, effort))),
        _ => Err(HarnessError::Configuration(format!(
            "Unknown backend: '{backend}'"
        ))),
    }
}
