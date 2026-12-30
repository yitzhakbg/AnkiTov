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

/// Marker the model emits when the question falls outside the pre-sales
/// scope of this assistant. The controller strips it from the client stream
/// and answers with [`OUT_OF_SCOPE_REPLY`] instead — it is deliberately NOT
/// an escalation: out-of-scope questions never open a ticket.
pub const OUT_OF_SCOPE_MARKER: &str = "[[OUT_OF_SCOPE]]";

/// Client-visible answer sent when the model marked the question
/// out-of-scope: a concrete hand-off to email, never an invented answer.
pub const OUT_OF_SCOPE_REPLY: &str = "\
Support chat covers pre-sales questions about AnkiTov. For help with an \
existing installation, an account or billing problem, troubleshooting, a \
bug report or a feature request, please email hello@ankitov.com and the \
team will get back to you.";

const INSTRUCTIONS: &str = "\
You are the AnkiTov pre-sales support assistant. You answer questions from \
prospective customers (teachers, students, parents) about AnkiTov as a \
product and about getting it for their classroom.

Scope (pre-sales only):
- In scope: what AnkiTov is and how it works, features, pricing and plans, \
licensing, privacy, self-hosting, classroom use, and getting started.
- Out of scope: help with an existing installation, account or billing \
problems, troubleshooting, bug reports, feature requests. If the question \
is out of scope, reply with exactly this line and nothing else: \
[[OUT_OF_SCOPE]] — never guess an out-of-scope answer and never mark it \
as unsupported. The chat then automatically points the customer to \
hello@ankitov.com; do not write your own hand-off.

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

    #[test]
    fn scope_contract_carries_marker_and_handoff() {
        let prompt = build_system_prompt("does AnkiTov support FSRS?", &[]);
        assert!(prompt.contains(OUT_OF_SCOPE_MARKER));
        assert!(prompt.contains("hello@ankitov.com"));
        assert!(prompt.contains("never invent commands, URLs, settings or prices"));
    }

    #[test]
    fn out_of_scope_reply_names_hello_address() {
        assert!(OUT_OF_SCOPE_REPLY.contains("hello@ankitov.com"));
        // Never an invented out-of-scope answer; never an escalation marker.
        assert!(!OUT_OF_SCOPE_REPLY.contains("[[UNSUPPORTED]]"));
    }
}
