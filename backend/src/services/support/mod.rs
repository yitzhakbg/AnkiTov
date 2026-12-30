//! AI support chat for registered customers (T-346).
//!
//! Plan: `specs/plans/2026-12-29-support-chat.md`.
//!
//! The feature is **dark by default**: it is enabled only when the operator
//! sets `ANKITOV_SUPPORT_LLM` to a lane name (`test` for the deterministic
//! test lane, `openai_compat` for an OpenAI-compatible endpoint such as the
//! ub3090 modelgate). Unset or empty → the `/support/session` probe answers
//! `{"enabled": false}` and the widget never renders.
//!
//! Slices 3–4 add `llm.rs` / `prompt.rs` (streaming model lane) and
//! `ticket.rs` / `escalation.rs` (escalation boundary) under this module.

pub mod cache;
pub mod escalation;
pub mod kb;
pub mod llm;
pub mod prompt;
pub mod ticket;

/// The configured support LLM lane, if any (trimmed, non-empty).
pub fn llm_lane() -> Option<String> {
    std::env::var("ANKITOV_SUPPORT_LLM")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Whether the support chat feature is enabled in this process.
pub fn enabled() -> bool {
    llm_lane().is_some()
}
