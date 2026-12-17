//! Google Gemini Decisions API client (`gemini-decision-1`).
//!
//! Wraps the Decisions REST surface:
//!
//! ```text
//! POST https://generativelanguage.googleapis.com/v1beta/decisions
//! x-goog-api-key: <GEMINI_API_KEY>
//! {"model": "gemini-decision-1",
//!  "input": [{"type": "text", "text": "..."}],
//!  "questions": {"correct": {"type": "noul", "instructions": "...", "criteria": {...}},
//!                "quality": {"type": "score", "instructions": "...", "criteria": [...]}}}
//! ```
//!
//! Three question primitives are supported, mirroring the decision engine's
//! schema:
//! - `noul`   — yes/no probability, optional `{true_description, false_description}` criteria.
//! - `score`  — ordinal level over an ordered `criteria: [String]` legend.
//! - `choice` — pick one label from a `criteria: {label: description}` map.
//!
//! # Grading path (owner decision 2026-12-17)
//!
//! The pre-registered trial (`specs/qa/decisions-api-trial.md`, 2026-12-17)
//! measured grading `noul` accuracy 50/50 (100%, high-conf 46/46, Brier 0.0041),
//! mean quality score 1.489, mean latency 0.31 s/decision, $0.0025 total.
//! Grading was **adopted directly** on `gemini-decision-1`; card QA stays on
//! `scripts/qa/llm_review.py` (the Decisions `choice` defect classifier only
//! reached 0.75, below the 0.85 gate).
//!
//! [`build_grading_request`] reproduces the exact trial payload (same instruction
//! text, criteria, rubric and input layout), and [`DecisionsClient::grade_answer`]
//! returns a [`GradingResult`] with the binary `correct` verdict (noul ≥ 0.5),
//! probability, confidence, and ordinal quality score.
//!
//! # Configuration
//!
//! - API key: `GEMINI_API_KEY` (falls back to `GOOGLE_API_KEY`).
//! - Endpoint override: `ANKITOV_DECISIONS_ENDPOINT` (default [`DECISIONS_ENDPOINT`]).
//! - Model override: `ANKITOV_DECISIONS_MODEL` (default [`DECISIONS_MODEL`]).
//! - Provider gate: `ANKITOV_GRADING_PROVIDER` — `gemini_decisions` (aliases
//!   `gemini-decisions`, `decisions`, `gemini`) selects this client; unset or
//!   `jev` keeps the legacy TypeSafe Jev path ([`crate::services::jev_translator`]).

use std::collections::BTreeMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Default Gemini Decisions API endpoint.
pub const DECISIONS_ENDPOINT: &str = "https://generativelanguage.googleapis.com/v1beta/decisions";

/// Default decisions model name.
pub const DECISIONS_MODEL: &str = "gemini-decision-1";

/// Question id used for the binary correctness judgement in grading requests.
pub const QID_CORRECT: &str = "correct";

/// Question id used for the ordinal quality score in grading requests.
pub const QID_QUALITY: &str = "quality";

/// Env var carrying the Gemini API key (primary).
pub const ENV_API_KEY: &str = "GEMINI_API_KEY";

/// Env var carrying the Gemini API key (fallback).
pub const ENV_API_KEY_FALLBACK: &str = "GOOGLE_API_KEY";

/// Env var overriding the endpoint (tests / staging).
pub const ENV_ENDPOINT: &str = "ANKITOV_DECISIONS_ENDPOINT";

/// Env var overriding the model.
pub const ENV_MODEL: &str = "ANKITOV_DECISIONS_MODEL";

/// Env var selecting the grading provider (`gemini_decisions` | `jev`).
pub const ENV_GRADING_PROVIDER: &str = "ANKITOV_GRADING_PROVIDER";

// ---------------------------------------------------------------------------
// Wire types
// ---------------------------------------------------------------------------

/// One input item in a Decisions request (text only for now).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
pub struct DecisionInput {
    /// Input modality — always `"text"` for this client.
    pub r#type: String,
    /// The text content to evaluate.
    pub text: String,
}

impl DecisionInput {
    /// Construct a text input item.
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            r#type: "text".to_string(),
            text: text.into(),
        }
    }
}

/// Optional `noul` judging criteria: descriptions of the true/false states.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
pub struct NoulCriteria {
    /// What makes the proposition true.
    pub true_description: String,
    /// What makes the proposition false.
    pub false_description: String,
}

/// A typed question sent in `questions: {id: question}`.
///
/// Serialized with a `type` discriminator (`noul` / `choice` / `score`).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum DecisionQuestion {
    /// Yes/no probability with optional criteria descriptions.
    Noul {
        /// The yes/no question phrasing.
        instructions: String,
        /// Optional true/false descriptions.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        criteria: Option<NoulCriteria>,
    },
    /// Pick one label from `criteria: {label: description}`.
    Choice {
        /// The question phrasing.
        instructions: String,
        /// Label → description map.
        criteria: BTreeMap<String, String>,
    },
    /// Ordinal score over an ordered criteria legend.
    Score {
        /// The question phrasing.
        instructions: String,
        /// Ordered level descriptions (index 0 is the lowest level).
        criteria: Vec<String>,
    },
}

/// Full request body for `POST /v1beta/decisions`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DecisionRequest {
    /// Model name, e.g. `gemini-decision-1`.
    pub model: String,
    /// Input content items.
    pub input: Vec<DecisionInput>,
    /// Map of question id → typed question.
    pub questions: BTreeMap<String, DecisionQuestion>,
}

/// One answer returned for a question id.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, Default)]
pub struct DecisionAnswer {
    /// Echo of the question's `type` (`noul`, `choice`, `score`).
    #[serde(default)]
    pub r#type: String,
    /// `noul`: probability the proposition is true (0.0..=1.0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub noul: Option<f64>,
    /// `noul`/`score`/`choice`: confidence of the answer (0.0..=1.0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
    /// `choice`: the selected label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choice: Option<String>,
    /// Per-option / per-level probability distribution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probabilities: Option<BTreeMap<String, f64>>,
    /// `score`: expected ordinal score value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
    /// `score`: level index → level description legend.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legend: Option<BTreeMap<String, String>>,
    /// `choice`: label → description legend (returned on some responses).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legend_choice: Option<BTreeMap<String, String>>,
}

/// Token usage block returned with each response.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, Default, PartialEq)]
pub struct DecisionUsage {
    /// Total tokens billed for the request.
    #[serde(default)]
    pub total_tokens: u64,
    /// Total input tokens.
    #[serde(default)]
    pub total_input_tokens: u64,
    /// Total output tokens.
    #[serde(default)]
    pub total_output_tokens: u64,
    /// Any additional fields the API adds (e.g. `input_tokens_by_modality`).
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// Full response body from `POST /v1beta/decisions`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DecisionResponse {
    /// Map of question id → answer.
    pub answers: BTreeMap<String, DecisionAnswer>,
    /// Token usage for this request.
    #[serde(default)]
    pub usage: DecisionUsage,
    /// Optional prompt feedback (e.g. block reasons), passed through.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_feedback: Option<serde_json::Value>,
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Errors produced by [`DecisionsClient`] and its helpers.
#[derive(Debug, thiserror::Error)]
pub enum DecisionsError {
    /// Required API key env var is not set.
    #[error("{0} not configured (set GEMINI_API_KEY or GOOGLE_API_KEY)")]
    MissingApiKey(String),
    /// Transport / request-building failure.
    #[error("decisions request failed: {0}")]
    Http(#[from] reqwest::Error),
    /// Non-2xx HTTP status from the Decisions API.
    #[error("decisions API returned HTTP {status}: {body}")]
    Status {
        /// HTTP status code.
        status: u16,
        /// Response body (truncated for readability).
        body: String,
    },
    /// Response body could not be deserialized.
    #[error("decisions response parse error: {0}")]
    Parse(String),
    /// An expected answer (e.g. `correct` or `quality`) was absent from the response.
    #[error("decisions response missing expected answer '{0}'")]
    MissingAnswer(String),
}

// ---------------------------------------------------------------------------
// Grading helpers (exact trial payload)
// ---------------------------------------------------------------------------

/// `noul` criteria for the grading correctness question (verbatim from the trial).
pub fn grading_criteria() -> NoulCriteria {
    NoulCriteria {
        true_description: "The student answer conveys the essential meaning of the reference \
                           answer, with no factual error. Different wording and synonyms are \
                           fine."
            .to_string(),
        false_description: "The student answer is wrong, contradicts the reference, is empty, \
                            or misses the key meaning."
            .to_string(),
    }
}

/// `score` rubric for the grading quality question (verbatim from the trial).
pub fn grading_rubric() -> Vec<String> {
    vec![
        "Wrong, empty or off-topic answer.".to_string(),
        "Major gap or misunderstanding.".to_string(),
        "Mostly correct but imprecise or missing detail.".to_string(),
        "Complete and correct answer.".to_string(),
    ]
}

/// Input text layout used by the grading trial.
pub fn grading_input_text(card_front: &str, reference: &str, student_answer: &str) -> String {
    format!(
        "Card front: {card_front}\nReference answer: {reference}\nStudent answer: {student_answer}"
    )
}

/// Build a grading request with the given model name.
///
/// Mirrors `grading_payload()` in `scripts/qa/decisions_trial.py` byte-for-byte
/// in structure and wording.
pub fn build_grading_request(
    model: &str,
    card_front: &str,
    reference: &str,
    student_answer: &str,
) -> DecisionRequest {
    let mut questions = BTreeMap::new();
    questions.insert(
        QID_CORRECT.to_string(),
        DecisionQuestion::Noul {
            instructions: "Is the student's answer a correct and adequate response to the \
                           card, judged against the reference answer?"
                .to_string(),
            criteria: Some(grading_criteria()),
        },
    );
    questions.insert(
        QID_QUALITY.to_string(),
        DecisionQuestion::Score {
            instructions: "Grade the quality of the student's answer against the reference \
                           answer."
                .to_string(),
            criteria: grading_rubric(),
        },
    );
    DecisionRequest {
        model: model.to_string(),
        input: vec![DecisionInput::text(grading_input_text(
            card_front,
            reference,
            student_answer,
        ))],
        questions,
    }
}

/// Structured grading verdict derived from a [`DecisionResponse`].
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq)]
pub struct GradingResult {
    /// Binary verdict: student answer is correct (`correct` noul ≥ 0.5).
    pub correct: bool,
    /// Raw `noul` probability (0.0..=1.0) for correctness.
    pub correct_probability: f64,
    /// Confidence reported for the correctness answer.
    pub correct_confidence: f64,
    /// Expected ordinal quality score (0..=3 on the trial rubric).
    pub quality_score: f64,
    /// Confidence reported for the quality score.
    pub quality_confidence: f64,
    /// Token usage reported by the API.
    #[serde(flatten)]
    pub usage: DecisionUsage,
}

/// Extract a [`GradingResult`] from a grading [`DecisionResponse`].
pub fn grading_result_from(resp: &DecisionResponse) -> Result<GradingResult, DecisionsError> {
    let correct = resp
        .answers
        .get(QID_CORRECT)
        .ok_or_else(|| DecisionsError::MissingAnswer(QID_CORRECT.to_string()))?;
    let quality = resp
        .answers
        .get(QID_QUALITY)
        .ok_or_else(|| DecisionsError::MissingAnswer(QID_QUALITY.to_string()))?;
    let prob = correct
        .noul
        .ok_or_else(|| DecisionsError::MissingAnswer(format!("{QID_CORRECT}.noul")))?;
    let score = quality
        .score
        .ok_or_else(|| DecisionsError::MissingAnswer(format!("{QID_QUALITY}.score")))?;
    Ok(GradingResult {
        correct: prob >= 0.5,
        correct_probability: prob,
        correct_confidence: correct.confidence.unwrap_or(0.0),
        quality_score: score,
        quality_confidence: quality.confidence.unwrap_or(0.0),
        usage: resp.usage.clone(),
    })
}

// ---------------------------------------------------------------------------
// Provider gate
// ---------------------------------------------------------------------------

/// Grading provider selected by the `ANKITOV_GRADING_PROVIDER` gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GradingProvider {
    /// Legacy TypeSafe Jev `/v1/systemone` path (`jev_translator`).
    Jev,
    /// Gemini Decisions API (`gemini-decision-1`) via [`DecisionsClient`].
    GeminiDecisions,
}

impl GradingProvider {
    /// Parse a provider selector string (pure; used by [`Self::from_env`] and tests).
    ///
    /// Recognized `gemini_decisions` spellings: `gemini_decisions`, `gemini-decisions`,
    /// `gemini_decisions_api`, `decisions`, `gemini`. Anything else (including
    /// empty/unset, `jev`, `typesafe`) resolves to [`GradingProvider::Jev`].
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "gemini_decisions"
            | "gemini-decisions"
            | "gemini_decisions_api"
            | "decisions"
            | "gemini" => GradingProvider::GeminiDecisions,
            _ => GradingProvider::Jev,
        }
    }

    /// Read the provider gate from the process environment (default: Jev).
    pub fn from_env() -> Self {
        match std::env::var(ENV_GRADING_PROVIDER) {
            Ok(v) => Self::parse(&v),
            Err(_) => GradingProvider::Jev,
        }
    }

    /// Canonical selector string for this provider.
    pub fn as_str(&self) -> &'static str {
        match self {
            GradingProvider::Jev => "jev",
            GradingProvider::GeminiDecisions => "gemini_decisions",
        }
    }
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

/// HTTP client for the Gemini Decisions API.
#[derive(Debug, Clone)]
pub struct DecisionsClient {
    http: reqwest::Client,
    endpoint: String,
    model: String,
    api_key: String,
}

impl DecisionsClient {
    /// Build a client with the default endpoint/model and the given API key.
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            http: default_http(),
            endpoint: DECISIONS_ENDPOINT.to_string(),
            model: DECISIONS_MODEL.to_string(),
            api_key: api_key.into(),
        }
    }

    /// Build a client with an explicit endpoint (staging / test server).
    pub fn with_endpoint(endpoint: impl Into<String>, api_key: impl Into<String>) -> Self {
        let mut c = Self::new(api_key);
        c.endpoint = endpoint.into();
        c
    }

    /// Build a client with explicit endpoint, model and key.
    pub fn with_config(
        endpoint: impl Into<String>,
        model: impl Into<String>,
        api_key: impl Into<String>,
    ) -> Self {
        Self {
            http: default_http(),
            endpoint: endpoint.into(),
            model: model.into(),
            api_key: api_key.into(),
        }
    }

    /// Build a client from environment variables.
    ///
    /// Key: `GEMINI_API_KEY` else `GOOGLE_API_KEY`.
    /// Endpoint: `ANKITOV_DECISIONS_ENDPOINT` else [`DECISIONS_ENDPOINT`].
    /// Model: `ANKITOV_DECISIONS_MODEL` else [`DECISIONS_MODEL`].
    pub fn from_env() -> Result<Self, DecisionsError> {
        let key = std::env::var(ENV_API_KEY)
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| {
                std::env::var(ENV_API_KEY_FALLBACK)
                    .ok()
                    .filter(|v| !v.trim().is_empty())
            })
            .ok_or_else(|| {
                DecisionsError::MissingApiKey(format!("{ENV_API_KEY} / {ENV_API_KEY_FALLBACK}"))
            })?;
        let endpoint = std::env::var(ENV_ENDPOINT)
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| DECISIONS_ENDPOINT.to_string());
        let model = std::env::var(ENV_MODEL)
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| DECISIONS_MODEL.to_string());
        Ok(Self::with_config(endpoint, model, key))
    }

    /// Configured endpoint.
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Configured model name.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// POST a fully-formed [`DecisionRequest`] to the Decisions API.
    pub async fn evaluate(
        &self,
        req: &DecisionRequest,
    ) -> Result<DecisionResponse, DecisionsError> {
        let resp = self
            .http
            .post(&self.endpoint)
            .header("x-goog-api-key", &self.api_key)
            .json(req)
            .send()
            .await?;

        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            let truncated: String = text.chars().take(600).collect();
            return Err(DecisionsError::Status {
                status: status.as_u16(),
                body: truncated,
            });
        }
        let body = resp.text().await?;
        serde_json::from_str::<DecisionResponse>(&body).map_err(|e| {
            DecisionsError::Parse(format!(
                "{e} (body: {})",
                body.chars().take(300).collect::<String>()
            ))
        })
    }

    /// Grade one student answer against a reference answer using the trial's
    /// default model and payload ([`build_grading_request`]).
    pub async fn grade_answer(
        &self,
        card_front: &str,
        reference: &str,
        student_answer: &str,
    ) -> Result<GradingResult, DecisionsError> {
        let req = build_grading_request(&self.model, card_front, reference, student_answer);
        let resp = self.evaluate(&req).await?;
        grading_result_from(&resp)
    }
}

fn default_http() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

// ---------------------------------------------------------------------------
// Unit tests (pure/offline)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn grading_request_matches_trial_shape() {
        let req = build_grading_request("gemini-decision-1", "FRONT", "REF", "ANS");
        assert_eq!(req.model, "gemini-decision-1");
        assert_eq!(req.input.len(), 1);
        assert_eq!(
            req.input[0].text,
            "Card front: FRONT\nReference answer: REF\nStudent answer: ANS"
        );
        let v = serde_json::to_value(&req).unwrap();
        assert_eq!(v["questions"]["correct"]["type"], "noul");
        assert_eq!(
            v["questions"]["correct"]["instructions"],
            "Is the student's answer a correct and adequate response to the card, judged against the reference answer?"
        );
        assert!(v["questions"]["correct"]["criteria"]["true_description"]
            .as_str()
            .unwrap()
            .starts_with("The student answer conveys the essential meaning"));
        assert_eq!(v["questions"]["quality"]["type"], "score");
        assert_eq!(
            v["questions"]["quality"]["criteria"]
                .as_array()
                .unwrap()
                .len(),
            4
        );
        // Round-trip back into the Rust types.
        let back: DecisionRequest = serde_json::from_value(v).unwrap();
        assert!(matches!(
            back.questions.get("correct"),
            Some(DecisionQuestion::Noul { .. })
        ));
        assert!(matches!(
            back.questions.get("quality"),
            Some(DecisionQuestion::Score { .. })
        ));
    }

    #[test]
    fn choice_question_serializes_criteria_map() {
        let mut crit = BTreeMap::new();
        crit.insert("none".to_string(), "Clean card".to_string());
        crit.insert("hype".to_string(), "Marketing language".to_string());
        let q = DecisionQuestion::Choice {
            instructions: "What is the defect?".to_string(),
            criteria: crit,
        };
        let v = serde_json::to_value(&q).unwrap();
        assert_eq!(v["type"], "choice");
        assert_eq!(v["criteria"]["hype"], "Marketing language");
        let back: DecisionQuestion = serde_json::from_value(v).unwrap();
        assert_eq!(q, back);
    }

    #[test]
    fn parses_live_trial_response_shape() {
        // Trimmed verbatim response body from the 2026-12-17 live trial (g01).
        let raw = json!({
            "answers": {
                "correct": {"confidence": 0.9625239966954758, "noul": 0.9625239966954758, "type": "noul"},
                "quality": {
                    "confidence": 0.6703700240841857,
                    "score": 2.6474316608604043,
                    "probabilities": {"1": 0.018, "0": 0.002, "2": 0.308, "3": 0.670},
                    "legend": {
                        "1": "Major gap or misunderstanding.",
                        "2": "Mostly correct but imprecise or missing detail.",
                        "3": "Complete and correct answer.",
                        "0": "Wrong, empty or off-topic answer."
                    },
                    "type": "score"
                }
            },
            "usage": {
                "total_tokens": 295,
                "total_input_tokens": 295,
                "input_tokens_by_modality": [{"modality": "text", "tokens": 295}],
                "total_output_tokens": 0
            }
        });
        let resp: DecisionResponse = serde_json::from_value(raw).unwrap();
        let g = grading_result_from(&resp).unwrap();
        assert!(g.correct);
        assert!((g.correct_probability - 0.9625239966954758).abs() < 1e-12);
        assert!((g.correct_confidence - 0.9625239966954758).abs() < 1e-12);
        assert!((g.quality_score - 2.6474316608604043).abs() < 1e-9);
        assert!((g.quality_confidence - 0.6703700240841857).abs() < 1e-12);
        assert_eq!(g.usage.total_tokens, 295);
        assert_eq!(g.usage.total_input_tokens, 295);
    }

    #[test]
    fn low_probability_is_incorrect() {
        // g02: correct noul 0.0247 -> incorrect.
        let raw = json!({
            "answers": {
                "correct": {"confidence": 0.9752, "noul": 0.024759672872383207, "type": "noul"},
                "quality": {"confidence": 0.8224, "score": 0.1893, "type": "score"}
            },
            "usage": {"total_tokens": 291, "total_input_tokens": 291, "total_output_tokens": 0}
        });
        let resp: DecisionResponse = serde_json::from_value(raw).unwrap();
        let g = grading_result_from(&resp).unwrap();
        assert!(!g.correct);
    }

    #[test]
    fn missing_answer_is_error() {
        let resp = DecisionResponse {
            answers: BTreeMap::new(),
            usage: DecisionUsage::default(),
            prompt_feedback: None,
        };
        let err = grading_result_from(&resp).unwrap_err();
        assert!(matches!(err, DecisionsError::MissingAnswer(ref s) if s == QID_CORRECT));
    }

    #[test]
    fn grading_input_text_layout() {
        assert_eq!(
            grading_input_text("f", "r", "s"),
            "Card front: f\nReference answer: r\nStudent answer: s"
        );
    }

    #[test]
    fn provider_gate_parsing() {
        assert_eq!(
            GradingProvider::parse("gemini_decisions"),
            GradingProvider::GeminiDecisions
        );
        assert_eq!(
            GradingProvider::parse(" Gemini-Decisions "),
            GradingProvider::GeminiDecisions
        );
        assert_eq!(
            GradingProvider::parse("decisions"),
            GradingProvider::GeminiDecisions
        );
        assert_eq!(
            GradingProvider::parse("gemini"),
            GradingProvider::GeminiDecisions
        );
        assert_eq!(GradingProvider::parse("jev"), GradingProvider::Jev);
        assert_eq!(GradingProvider::parse(""), GradingProvider::Jev);
        assert_eq!(GradingProvider::parse("nonsense"), GradingProvider::Jev);
        assert_eq!(
            GradingProvider::GeminiDecisions.as_str(),
            "gemini_decisions"
        );
        assert_eq!(GradingProvider::Jev.as_str(), "jev");
    }

    #[test]
    fn client_defaults() {
        let c = DecisionsClient::new("k");
        assert_eq!(c.endpoint(), DECISIONS_ENDPOINT);
        assert_eq!(c.model(), DECISIONS_MODEL);
        let c2 = DecisionsClient::with_config("http://localhost:1/x", "m", "k");
        assert_eq!(c2.endpoint(), "http://localhost:1/x");
        assert_eq!(c2.model(), "m");
    }
}
