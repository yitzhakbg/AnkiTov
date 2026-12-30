//! Streaming support-LLM lanes (T-346 slice 3).
//!
//! Plan: `specs/plans/2026-12-29-support-chat.md` §"Slice 3".
//!
//! Two lanes behind the [`SupportLlm`] seam:
//!
//! - [`TestLlm`] — the deterministic `ANKITOV_SUPPORT_LLM=test` lane used by
//!   the white-box tests (echoes the prompt back; emits the
//!   [`UNSUPPORTED_MARKER`] when the user message contains the control
//!   phrase `UNSUPPORTED-NOW`).
//! - [`OpenAiCompatLlm`] — `ANKITOV_SUPPORT_LLM=openai_compat` streams
//!   `POST {base}/chat/completions` with `stream: true` against any
//!   OpenAI-compatible endpoint (the ub3090 modelgate is the intended
//!   production lane).
//!
//! Streaming is delivered over a [`tokio::sync::mpsc`] channel so the SSE
//! controller never needs a `futures` stream adapter: [`SupportLlm::start`]
//! resolves once the upstream accepted the request (or immediately for the
//! test lane) and the returned [`LlmStream`] yields tokens (or an error) as
//! they arrive. Failures after the stream started are surfaced through
//! [`LlmEvent::Error`], not by returning an error, so the controller can
//! still persist a partial answer.

use std::time::Duration;

use tokio::sync::mpsc;

use crate::services::support::escalation::UNSUPPORTED_MARKER;
use crate::services::support::prompt::OUT_OF_SCOPE_MARKER;

/// Chat-turn role wire value (`user` / `assistant`).
pub type Role = &'static str;

/// One prior conversation turn handed to the model.
#[derive(Debug, Clone)]
pub struct ChatTurn {
    /// `"user"` or `"assistant"`.
    pub role: Role,
    /// Turn text (already trimmed; the controller enforces length caps).
    pub content: String,
}

/// One item yielded by an LLM stream.
#[derive(Debug)]
pub enum LlmEvent {
    /// A chunk of answer text.
    Delta(String),
    /// The stream failed after starting; `String` is a short reason.
    Error(String),
}

/// A running answer stream. `None` signals end-of-stream.
pub struct LlmStream(mpsc::Receiver<LlmEvent>);

impl LlmStream {
    /// Wait for the next event; `None` = stream finished.
    pub async fn next(&mut self) -> Option<LlmEvent> {
        self.0.recv().await
    }
}

/// Streaming answer generator for one support question.
#[async_trait::async_trait]
pub trait SupportLlm: Send + Sync {
    /// Start an answer for `system` + `turns`.
    ///
    /// Returns `Err` when the lane could not be reached at all (connection
    /// refused, non-2xx status before any token). Once `Ok`, failures are
    /// reported through [`LlmEvent::Error`] instead.
    async fn start(&self, system: &str, turns: &[ChatTurn])
        -> Result<LlmStream, String>;
}

/// Build the lane implementation for `lane` (the trimmed
/// `ANKITOV_SUPPORT_LLM` value); `None` for unknown lanes.
///
/// An unknown lane maps to the same `503` the dark feature uses: an operator
/// typo must not silently route support traffic to nothing.
pub fn llm_for_lane(lane: &str) -> Option<Box<dyn SupportLlm>> {
    match lane {
        "test" => Some(Box::new(TestLlm)),
        "openai_compat" => OpenAiCompatLlm::from_env().map(|l| Box::new(l) as _),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Test lane
// ---------------------------------------------------------------------------

/// Control phrase the deterministic test lane answers with
/// [`UNSUPPORTED_MARKER`], so auto-escalation can be driven end-to-end.
pub const TEST_UNSUPPORTED_TRIGGER: &str = "UNSUPPORTED-NOW";

/// Control phrase the deterministic test lane answers with
/// [`OUT_OF_SCOPE_MARKER`], so the pre-sales scope guardrail can be driven
/// end-to-end (out-of-scope question → hello@ankitov.com suggestion, no
/// escalation).
pub const TEST_OUT_OF_SCOPE_TRIGGER: &str = "OUT-OF-SCOPE-NOW";

/// Deterministic offline lane (`ANKITOV_SUPPORT_LLM=test`).
///
/// Streams a canned answer split across two deltas:
/// 1. `test-lane answer; prompt-echo: <first 400 chars of the system prompt>`
///    — lets tests assert the retrieved KB chunks actually reached the model.
/// 2. `|| user said: <all user turns joined with ' || '>` (so multi-turn tests
///    have observable content).
///
/// When the last user turn contains [`TEST_UNSUPPORTED_TRIGGER`], the answer
/// carries the escalation marker instead; with
/// [`TEST_OUT_OF_SCOPE_TRIGGER`] it carries the out-of-scope marker. Both
/// are split across the two deltas so the controller's marker stripper
/// exercises its cross-delta buffering.
pub struct TestLlm;

#[async_trait::async_trait]
impl SupportLlm for TestLlm {
    async fn start(
        &self,
        system: &str,
        turns: &[ChatTurn],
    ) -> Result<LlmStream, String> {
        let last_user = turns
            .iter()
            .rev()
            .find(|t| t.role == "user")
            .map(|t| t.content.clone())
            .unwrap_or_default();
        let answer = if last_user.contains(TEST_UNSUPPORTED_TRIGGER) {
            format!("Sure, let me look… {UNSUPPORTED_MARKER} I could not verify that from the docs.")
        } else if last_user.contains(TEST_OUT_OF_SCOPE_TRIGGER) {
            format!("Good question — that is beyond this chat's scope. {OUT_OF_SCOPE_MARKER}")
        } else {
            let head: String = system.chars().take(400).collect();
            let users: Vec<String> = turns
                .iter()
                .filter(|t| t.role == "user")
                .map(|t| t.content.clone())
                .collect();
            format!("test-lane answer; prompt-echo: {head} || user said: {}", users.join(" || "))
        };

        let (tx, rx) = mpsc::channel(4);
        tokio::spawn(async move {
            let mid = answer
                .char_indices()
                .nth(answer.chars().count().div_ceil(2))
                .map(|(i, _)| i)
                .unwrap_or(answer.len());
            let (a, b) = answer.split_at(mid);
            let _ = tx.send(LlmEvent::Delta(a.to_string())).await;
            let _ = tx.send(LlmEvent::Delta(b.to_string())).await;
        });
        Ok(LlmStream(rx))
    }
}

// ---------------------------------------------------------------------------
// OpenAI-compatible streaming lane
// ---------------------------------------------------------------------------

/// Wire shape of one `stream: true` OpenAI chat chunk.
#[derive(Debug, serde::Deserialize)]
struct ChatChunk {
    choices: Vec<StreamChoice>,
}

#[derive(Debug, serde::Deserialize)]
struct StreamChoice {
    delta: Delta,
}

#[derive(Debug, serde::Deserialize)]
struct Delta {
    #[serde(default)]
    content: Option<String>,
}

/// OpenAI-compatible streaming lane (`ANKITOV_SUPPORT_LLM=openai_compat`).
#[derive(Debug, Clone)]
pub struct OpenAiCompatLlm {
    base_url: String,
    model: String,
    api_key: Option<String>,
}

/// TCP connect budget.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Time to the first token.
const FIRST_TOKEN_TIMEOUT: Duration = Duration::from_secs(30);
/// Whole-answer budget.
const WHOLE_STREAM_TIMEOUT: Duration = Duration::from_secs(90);

impl OpenAiCompatLlm {
    /// Read the lane from the environment; `None` when the base URL is
    /// missing (lane configured but its endpoint is not).
    pub fn from_env() -> Option<Self> {
        let base_url = std::env::var("ANKITOV_SUPPORT_LLM_BASE_URL")
            .ok()
            .map(|v| v.trim().trim_end_matches('/').to_string())
            .filter(|v| !v.is_empty())?;
        let model = std::env::var("ANKITOV_SUPPORT_LLM_MODEL")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "qwen4-35b-a3b".to_string());
        let api_key = std::env::var("ANKITOV_SUPPORT_LLM_API_KEY")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        Some(Self {
            base_url,
            model,
            api_key,
        })
    }
}

#[async_trait::async_trait]
impl SupportLlm for OpenAiCompatLlm {
    async fn start(
        &self,
        system: &str,
        turns: &[ChatTurn],
    ) -> Result<LlmStream, String> {
        let url = format!("{}/chat/completions", self.base_url);
        let mut messages = vec![serde_json::json!({
            "role": "system",
            "content": system,
        })];
        for turn in turns {
            messages.push(serde_json::json!({
                "role": turn.role,
                "content": turn.content,
            }));
        }
        // One client per request: support traffic is rate-limited to a
        // handful of streams per user, and the deadlines are per-request.
        let client = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(WHOLE_STREAM_TIMEOUT + FIRST_TOKEN_TIMEOUT)
            .build()
            .map_err(|e| format!("support LLM client build failed: {e}"))?;
        let mut req = client
            .post(url)
            .json(&serde_json::json!({
                "model": self.model,
                "messages": messages,
                "stream": true,
            }));
        if let Some(key) = &self.api_key {
            req = req.bearer_auth(key);
        }

        let response = req
            .send()
            .await
            .map_err(|e| format!("support LLM request failed: {e}"))?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            let body: String = body.chars().take(300).collect();
            return Err(format!(
                "support LLM upstream answered {status}: {body}"
            ));
        }

        let (tx, rx) = mpsc::channel(16);
        let first_deadline = tokio::time::Instant::now() + FIRST_TOKEN_TIMEOUT;
        let hard_deadline = tokio::time::Instant::now() + WHOLE_STREAM_TIMEOUT;
        tokio::spawn(stream_sse(response, tx, first_deadline, hard_deadline));
        Ok(LlmStream(rx))
    }
}

/// Read an OpenAI SSE body, forward `delta.content` tokens, stop at
/// `data: [DONE]`. Drops the channel silently on upstream hang/EOF.
async fn stream_sse(
    response: reqwest::Response,
    tx: mpsc::Sender<LlmEvent>,
    first_deadline: tokio::time::Instant,
    hard_deadline: tokio::time::Instant,
) {
    use tokio::io::AsyncBufReadExt;

    let mut first_token = true;
    let body = response;
    let stream = body
        .bytes_stream()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e));
    let mut reader = tokio_util::io::StreamReader::new(stream);
    let mut line = String::new();
    loop {
        line.clear();
        let read = tokio::select! {
            r = reader.read_line(&mut line) => r,
            _ = tokio::time::sleep_until(if first_token { first_deadline } else { hard_deadline }) => {
                let _ = tx.send(LlmEvent::Error(
                    if first_token {
                        "upstream sent no tokens before the first-token timeout".into()
                    } else {
                        "upstream exceeded the whole-stream timeout".into()
                    },
                )).await;
                return;
            }
        };
        if read.is_err() {
            return;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        let Some(data) = trimmed.strip_prefix("data: ") else {
            continue;
        };
        if data.trim() == "[DONE]" {
            return;
        }
        let Ok(chunk) = serde_json::from_str::<ChatChunk>(data) else {
            continue;
        };
        if let Some(text) = chunk
            .choices
            .first()
            .and_then(|c| c.delta.content.clone())
            .filter(|t| !t.is_empty())
        {
            first_token = false;
            if tx.send(LlmEvent::Delta(text)).await.is_err() {
                return;
            }
        }
    }
}

/// The SSE reader streams `reqwest`'s byte stream through a buffered line
/// reader (`tokio_util::io::StreamReader`; `futures_util::TryStreamExt`
/// maps the stream's error type into `std::io::Error`).
use futures_util::TryStreamExt;
