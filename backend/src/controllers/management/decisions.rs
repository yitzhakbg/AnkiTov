//! Management Console — Gemini Decisions API (`gemini-decision-1`) controller.
//!
//! Exposes the [`crate::services::decisions_client`] client over HTTP:
//!
//! - `POST /management/decisions/evaluate` — send a fully-formed Decisions
//!   request (model/input/questions) to `POST /v1beta/decisions` and return
//!   the raw answer map + usage.
//! - `POST /management/decisions/grade` — grade one student answer against a
//!   card reference using the trial-validated grading payload (noul `correct`
//!   + score `quality`), returning a flat verdict.
//!
//! API key comes from `GEMINI_API_KEY` (fallback `GOOGLE_API_KEY`). Endpoint
//! and model can be overridden via `ANKITOV_DECISIONS_ENDPOINT` /
//! `ANKITOV_DECISIONS_MODEL`. Provider selection between this client and the
//! legacy Jev path is gated by `ANKITOV_GRADING_PROVIDER`
//! ([`crate::services::decisions_client::GradingProvider`]).

use axum::extract::State;
use axum::Json;
use loco_rs::{app::AppContext, prelude::*};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::services::decisions_client::{
    self, DecisionRequest, DecisionResponse, DecisionUsage, DecisionsClient, GradingResult,
};

const TAG: &str = "Decisions API";

/// Routes for the Gemini Decisions grading controller.
pub fn routes() -> Routes {
    Routes::new()
        .prefix("/management")
        .add("/decisions/evaluate", post(evaluate))
        .add("/decisions/grade", post(grade))
}

// ---------------------------------------------------------------------------
// Request / response schemas
// ---------------------------------------------------------------------------

/// Body for `POST /management/decisions/evaluate`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct EvaluateRequest {
    /// The full Decisions API request body.
    pub request: DecisionRequest,
}

/// Body for `POST /management/decisions/grade`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct GradeRequest {
    /// The flashcard front (prompt/question).
    pub card_front: String,
    /// The reference / expected answer.
    pub reference: String,
    /// The student's answer to grade.
    pub student_answer: String,
}

/// Flat response for `POST /management/decisions/grade`.
#[derive(Debug, Serialize, ToSchema)]
pub struct GradeResponse {
    /// Whether the answer is correct (`correct` noul >= 0.5).
    pub correct: bool,
    /// Probability that the answer is correct (0..=1).
    pub correct_probability: f64,
    /// Confidence of the correctness judgement.
    pub correct_confidence: f64,
    /// Expected ordinal quality score (0..=3 on the rubric).
    pub quality_score: f64,
    /// Confidence of the quality score.
    pub quality_confidence: f64,
    /// Token usage for the request.
    pub usage: DecisionUsage,
}

impl From<GradingResult> for GradeResponse {
    fn from(g: GradingResult) -> Self {
        Self {
            correct: g.correct,
            correct_probability: g.correct_probability,
            correct_confidence: g.correct_confidence,
            quality_score: g.quality_score,
            quality_confidence: g.quality_confidence,
            usage: g.usage,
        }
    }
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// Evaluate a fully-formed Gemini Decisions request.
#[utoipa::path(
    post,
    path = "/management/decisions/evaluate",
    request_body = EvaluateRequest,
    responses(
        (status = 200, description = "Decisions API response", body = DecisionResponse),
        (status = 400, description = "Bad request"),
        (status = 500, description = "Decisions request failed")
    ),
    tag = TAG
)]
async fn evaluate(
    _state: State<AppContext>,
    Json(req): Json<EvaluateRequest>,
) -> Result<Json<DecisionResponse>> {
    let client = DecisionsClient::from_env().map_err(|e| loco_rs::Error::Message(e.to_string()))?;
    let resp = client
        .evaluate(&req.request)
        .await
        .map_err(|e| loco_rs::Error::Message(e.to_string()))?;
    Ok(Json(resp))
}

/// Grade one student answer against a card reference (trial-validated payload).
#[utoipa::path(
    post,
    path = "/management/decisions/grade",
    request_body = GradeRequest,
    responses(
        (status = 200, description = "Grading verdict", body = GradeResponse),
        (status = 400, description = "Bad request"),
        (status = 500, description = "Decisions request failed")
    ),
    tag = TAG
)]
async fn grade(
    _state: State<AppContext>,
    Json(req): Json<GradeRequest>,
) -> Result<Json<GradeResponse>> {
    let client = DecisionsClient::from_env().map_err(|e| loco_rs::Error::Message(e.to_string()))?;
    let result = client
        .grade_answer(&req.card_front, &req.reference, &req.student_answer)
        .await
        .map_err(|e| loco_rs::Error::Message(e.to_string()))?;
    Ok(Json(GradeResponse::from(result)))
}

// Re-export helper for callers that want the default model constant alongside routes.
pub use decisions_client::DECISIONS_MODEL;
