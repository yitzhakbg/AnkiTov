//! Offline smoke test for the Gemini Decisions client (gemini-decision-1).
//!
//! Exercises the service layer without network access: grading payload shape,
//! response parsing from a live-trial fixture shape, verdict extraction, and
//! the provider gate.

use backend::services::decisions_client::{
    build_grading_request, grading_result_from, DecisionQuestion, DecisionRequest,
    DecisionResponse, DecisionsClient, GradingProvider, DECISIONS_ENDPOINT, DECISIONS_MODEL,
};

#[test]
fn grading_request_is_well_formed() {
    let req = build_grading_request(DECISIONS_MODEL, "Capital of France?", "Paris", "Paris");
    let s = serde_json::to_string(&req).unwrap();
    let back: DecisionRequest = serde_json::from_str(&s).unwrap();
    assert_eq!(back.model, DECISIONS_MODEL);
    assert_eq!(back.input.len(), 1);
    assert_eq!(back.input[0].r#type, "text");
    assert!(back.input[0].text.contains("Student answer: Paris"));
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
fn response_deserializes_and_yields_verdict() {
    // Shape observed from the live Decisions API trial (2026-12-17).
    let raw = r#"{
        "answers": {
            "correct": {"type": "noul", "noul": 0.9625, "confidence": 0.9625},
            "quality": {"type": "score", "score": 2.65, "confidence": 0.67,
                        "probabilities": {"0":0.002,"1":0.019,"2":0.309,"3":0.670},
                        "legend": {"0":"Wrong, empty or off-topic answer.","1":"Major gap or misunderstanding.","2":"Mostly correct but imprecise or missing detail.","3":"Complete and correct answer."}}
        },
        "usage": {"total_tokens": 295, "total_input_tokens": 295, "total_output_tokens": 0,
                  "input_tokens_by_modality": [{"modality":"text","tokens":295}]}
    }"#;
    let resp: DecisionResponse = serde_json::from_str(raw).unwrap();
    let g = grading_result_from(&resp).unwrap();
    assert!(g.correct);
    assert!((g.correct_probability - 0.9625).abs() < 1e-9);
    assert!((g.quality_score - 2.65).abs() < 1e-9);
    assert_eq!(g.usage.total_tokens, 295);
}

#[test]
fn client_constants_and_provider_gate() {
    assert_eq!(
        DECISIONS_ENDPOINT,
        "https://generativelanguage.googleapis.com/v1beta/decisions"
    );
    assert_eq!(DECISIONS_MODEL, "gemini-decision-1");
    let c = DecisionsClient::new("test-key");
    assert_eq!(c.model(), DECISIONS_MODEL);
    assert_eq!(
        GradingProvider::parse("gemini_decisions"),
        GradingProvider::GeminiDecisions
    );
    assert_eq!(GradingProvider::parse("jev"), GradingProvider::Jev);
}

/// Live smoke against the real Decisions API (requires GEMINI_API_KEY).
/// Run with: `cargo test -p backend --test decisions_client_smoke -- --ignored`
#[tokio::test]
#[ignore]
async fn live_grade_one_answer() {
    let client = DecisionsClient::from_env().expect("GEMINI_API_KEY configured");
    let g = client
        .grade_answer("What is the capital of France?", "Paris", "Paris")
        .await
        .expect("live decisions call");
    assert!(g.correct, "expected correct verdict, got {g:?}");
    eprintln!(
        "live grading: correct={} p={:.4} q={:.2} tokens={}",
        g.correct, g.correct_probability, g.quality_score, g.usage.total_tokens
    );
}
