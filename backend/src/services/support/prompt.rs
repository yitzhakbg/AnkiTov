//! Support-answer prompt assembly (T-346 slice 3).
//!
//! Plan: `specs/plans/2026-12-29-support-chat.md` §"Slice 3".
//!
//! The model may only answer from the retrieved documentation chunks. When
//! the docs do not cover the question it must say so by emitting
//! [`UNSUPPORTED_MARKER`](crate::services::support::escalation::UNSUPPORTED_MARKER),
//! which the controller strips from the client stream and turns into an
//! automatic escalation.

/// Maximum retrieved chunks placed in the system prompt (must match the
/// controller's retrieval count; the BM25 retriever's own default is 4).
pub const PROMPT_TOP_K: usize = 4;

/// Build the system prompt for one answer.
///
/// `question` is the customer's current message (echoed last so the model
/// reads the actual question after the excerpts). `excerpts` are the top
/// retrieval results as `(title, body)` pairs — the controller fetches the
/// body text through [`crate::services::support::kb`] before calling this.
pub fn build_system_prompt(question: &str, excerpts: &[(String, String)]) -> String {
    let mut out = String::from(INSTRUCTIONS);
    if excerpts.is_empty() {
        out.push_str(
            "\n\nNo documentation matched this question. You cannot answer from \
             the docs, so you must answer with exactly the not-grounded marker \
             line and nothing else.\n",
        );
    } else {
        out.push_str("\n\nDocumentation excerpts:\n");
        for (title, text) in excerpts {
            out.push_str("\n### ");
            out.push_str(title);
            out.push_str("\n");
            out.push_str(text);
            out.push_str("\n");
        }
        out.push('\n');
    }
    out.push_str("\nCustomer's current question:\n");
    out.push_str(question);
    out.push('\n');
    out
}

const INSTRUCTIONS: &str = "\
You are the AnkiTov in-product support assistant. You help a registered \
customer (a teacher or student) with AnkiTov itself: installing, accounts, \
classes, seats, decks, the Anki practice flow, billing and troubleshooting.

Rules:
- Answer ONLY from the documentation excerpts provided below. Do not rely on \
any other knowledge, and never invent commands, URLs, settings or prices.
- If the excerpts do not contain what is needed to answer, reply with \
exactly this line and nothing else: [[UNSUPPORTED]]
- Be concise and concrete. Prefer steps over prose. Keep the customer's \
language.\n";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_excerpts_instructs_marker_only() {
        let prompt = build_system_prompt("how do I reset my password?", &[]);
        assert!(prompt.contains("[[UNSUPPORTED]]"));
        assert!(prompt.contains("nothing else"));
        // The question is still echoed so the model knows what was asked.
        assert!(prompt.contains("reset my password"));
    }

    #[test]
    fn excerpts_embedded_verbatim() {
        let prompt = build_system_prompt(
            "what is a seat?",
            &[(
                "Seats — AnkiTov docs".to_string(),
                "A seat is one streamed Anki instance for one student.".to_string(),
            )],
        );
        assert!(prompt.contains("### Seats — AnkiTov docs"));
        assert!(prompt.contains("one streamed Anki instance"));
        assert!(prompt.contains("what is a seat?"));
    }
}
