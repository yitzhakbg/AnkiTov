//! Rig AI Chatbox — Natural Language Query Controller
//!
//! Accepts free-form questions from the dashboard chatbox and returns
//! structured results. Intent parsing uses keyword extraction (Rig-style
//! state transforms). Future: feed through `rig-core` pipeline for semantic
//! NLU with entity extraction.
//!
//! # Supported Intents
//! - `struggling_students` — "who's having trouble"
//! - `retention_drop` — "practice dropped off", "retention fell"
//! - `deck_health` — "how are my decks doing", "deck health"
//! - `recent_exceptions` — "show exceptions", "problems detected"
//!
//! # Ownership scoping (T-248 S2f)
//!
//! The chatbox is an authenticated management surface: every intent reads, but
//! none writes, so there is no action an answer can take on another tenant's
//! data. Reads are scoped through [`crate::services::scope`]:
//!
//! - The four exception-driven intents (`struggling_students`,
//!   `retention_drop`, `deck_health`, `recent_exceptions`) and
//!   `missed_practice` filter their rows by
//!   [`crate::services::scope::StudentScope::student_id_filter`], so a teacher
//!   only ever sees the students actively enrolled in their own classes. A
//!   teacher asking about a foreign class or student gets the same answer as
//!   for one that does not exist (empty), never a 403 — no existence oracle.
//! - `count_question` counts students and classes inside the caller's scope and
//!   reports "teachers" as the caller themselves for a teacher. Deck and card
//!   totals are drawn through [`crate::services::scope::deck_scope`], the same
//!   filter `GET /management/decks` uses, so the chatbox numbers always equal
//!   the caller's Decks tab: a teacher counts only their own decks, an admin
//!   the whole school. (S2f originally kept this school-wide because decks
//!   were unscoped then; S2d scoped them, and this follows.)
//! - Admins stay unscoped (`StudentScope::All`, `class_scope` = all).
//!
//! Scoping is a SQL filter applied *after* intent parsing. The prompt only ever
//! contains the teacher's own free text: roster nicknames and class names never
//! reach the NLU, and an instruction embedded in either cannot widen the query
//! (pinned by `ask_prompt_injection_does_not_widen_scope`).

use crate::middleware::auth::{ensure_role, AuthUser};
use crate::models::entities::retention_exception as ret_exception_entity;
use crate::models::entities::sync_status as sync_entity;
use crate::models::entities::class_enrollment;
use crate::models::entities::{class, deck, user};
use crate::models::management::{AskQuery, AskResponse, AskRow};
use crate::services::{rig_nlu, scope};
use axum::extract::State;
use axum::Extension;
use axum::Json;
use loco_rs::{app::AppContext, prelude::*};
use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect};

const TAG: &str = "Management Console";

/// Routes for the Rig AI chatbox.
pub fn routes() -> Routes {
    Routes::new().prefix("/management").add("/ask", post(ask))
}

/// Accept a natural language query and return structured results.
#[utoipa::path(
    post,
    path = "/management/ask",
    request_body = AskQuery,
    responses(
        (status = 200, description = "Structured answer from intent parser", body = AskResponse)
    ),
    tag = TAG
)]
pub async fn ask(
    State(ctx): State<AppContext>,
    Extension(user): Extension<AuthUser>,
    Json(payload): Json<AskQuery>,
) -> Result<Response> {
    ensure_role(&user, &["teacher", "admin"])?;

    tracing::info!("Rig chatbox query: {}", payload.query);

    // ── Intent Detection (Rig NLU → Keyword Fallback) ──────────────
    let nlu = rig_nlu::parse_query(&payload.query, payload.locale.as_deref()).await;
    let q_lower = payload.query.to_lowercase();

    // Ownership scope, computed once and applied to every read below. For an
    // admin this is `StudentScope::All` (no filter); for a teacher it is the
    // set of students actively enrolled in that teacher's own classes.
    let visible = scope::student_scope(&ctx.db, &user).await?;

    // ── Query Execution ────────────────────────────────────────────
    // Deterministic navigation routing FIRST: "where are our decks?" /
    // "who are our students?" are point-me-at-the-screen questions, and no
    // classifier reliably separates them from analytics questions
    // (qwen4 called "where are our decks?" a deck_health query, 2027-01-01).
    // A listing phrase plus an analytics word keeps the analytics intent.
    if let Some(listing) = listing_kind(&payload.query) {
        let response = listing_answer(&ctx, &user, &visible, listing).await?;
        return format::json(response);
    }

    let mut response = match nlu.intent.as_str() {
        "struggling_students" => struggling_students(&ctx, &q_lower, &visible).await?,
        "missed_practice" => {
            missed_practice(&ctx, nlu.time_window_days.unwrap_or(2), &visible).await?
        }
        "retention_drop" => retention_drop(&ctx, &q_lower, &visible).await?,
        "deck_health" => deck_health(&ctx, &visible).await?,
        "recent_exceptions" => recent_exceptions(&ctx, &visible).await?,
        "count_question" => count_question(&ctx, &q_lower, &user, &visible).await?,
        "decks" => unknown_intent(&payload.query),
        _ => unknown_intent(&payload.query),
    };

    // Use the NLU-generated summary only when the intent actually matched a
    // handler. For `unknown` / `decks` (which fall through to
    // `unknown_intent`), the LLM's "summary" is classification commentary —
    // e.g. "User asks about the location of their decks; this does not match
    // any supported analytics intent." — never meant to be shown. The
    // fallback summary in `unknown_intent` (suggestions + routing) IS the
    // answer there. (Owner complaint 2027-01-01.)
    let intent_matched = matches!(
        nlu.intent.as_str(),
        "struggling_students"
            | "missed_practice"
            | "retention_drop"
            | "deck_health"
            | "recent_exceptions"
            | "count_question"
    );
    if intent_matched && !nlu.summary.starts_with("[keyword]") {
        response.summary = nlu.summary;
    }

    format::json(response)
}

// ── Intent Handlers ─────────────────────────────────────────────────

/// Students with active retention exceptions — "who's having trouble?"
async fn struggling_students(
    ctx: &AppContext,
    q: &str,
    visible: &scope::StudentScope,
) -> Result<AskResponse> {
    // Extract optional subject filter from query
    let subject_filter = extract_subject(q);

    let mut find = ret_exception_entity::Entity::find()
        .filter(ret_exception_entity::Column::ResolvedAt.is_null())
        .order_by_asc(ret_exception_entity::Column::RetentionRate);
    if let Some(cond) = visible.student_id_filter(ret_exception_entity::Column::UserId) {
        find = find.filter(cond);
    }
    let mut query = find.all(&ctx.db).await?;

    // Filter by subject if mentioned
    if let Some(ref subject) = subject_filter {
        query.retain(|e| e.deck_id.to_lowercase().contains(&subject.to_lowercase()));
    }

    let rows: Vec<AskRow> = query
        .into_iter()
        .map(|e| {
            let status = if e.retention_rate < 0.40 {
                "danger"
            } else if e.retention_rate < 0.60 {
                "warn"
            } else {
                "ok"
            };
            AskRow {
                label: format!("Student {}", e.user_id),
                value: format!("{:.0}% retention", e.retention_rate * 100.0),
                status: Some(status.to_string()),
                detail: Some(format!(
                    "Deck: {} — threshold {:.0}%",
                    e.deck_id,
                    e.threshold * 100.0
                )),
            }
        })
        .collect();

    let subject_text = subject_filter
        .map(|s| format!(" in {}", s))
        .unwrap_or_default();

    Ok(AskResponse {
        summary: format!(
            "Found {} student{} with active retention flags{}. {}",
            rows.len(),
            if rows.len() == 1 { "" } else { "s" },
            subject_text,
            if rows.is_empty() {
                "Everyone looks good right now! 🎉"
            } else if rows.iter().any(|r| r.status == Some("danger".into())) {
                "⚠ Some students need immediate attention."
            } else {
                "Keep an eye on flagged students."
            }
        ),
        intent: "struggling_students".into(),
        navigate_to: Some("stats".into()),
        rows,
    })
}

/// Students who have missed practice for at least N consecutive days.
async fn missed_practice(
    ctx: &AppContext,
    time_days: i64,
    visible: &scope::StudentScope,
) -> Result<AskResponse> {
    tracing::info!(
        "Querying students who missed practice for >= {} days",
        time_days
    );

    // Query the sync statuses of students in scope
    let mut find = sync_entity::Entity::find();
    if let Some(cond) = visible.student_id_filter(sync_entity::Column::UserId) {
        find = find.filter(cond);
    }
    let syncs = find.all(&ctx.db).await.map_err(|e| {
        tracing::error!("Failed to query sync statuses: {:?}", e);
        loco_rs::Error::InternalServerError
    })?;

    let now = chrono::Utc::now().timestamp();
    let threshold_seconds = time_days * 24 * 3600;

    let mut rows: Vec<AskRow> = Vec::new();

    for s in syncs {
        let is_missed = match s.last_sync {
            None => true, // never synced is counted as missed
            Some(last) => (now - last) >= threshold_seconds,
        };

        if is_missed {
            let detail = match s.last_sync {
                None => "Never synced with Anki Cloud".to_string(),
                Some(last) => {
                    let diff_hours = (now - last) / 3600;
                    let diff_days = diff_hours / 24;
                    if diff_days > 0 {
                        format!(
                            "Last synced {} day{} ago",
                            diff_days,
                            if diff_days == 1 { "" } else { "s" }
                        )
                    } else {
                        format!(
                            "Last synced {} hour{} ago",
                            diff_hours,
                            if diff_hours == 1 { "" } else { "s" }
                        )
                    }
                }
            };

            let status = if time_days >= 3 { "danger" } else { "warn" };

            rows.push(AskRow {
                label: format!("Student {}", s.user_id),
                value: format!("Missed (>= {} days)", time_days),
                status: Some(status.to_string()),
                detail: Some(detail),
            });
        }
    }

    // Sort: most days missed first, or alphabetically
    rows.sort_by(|a, b| {
        let extract_days = |detail: &Option<String>| -> i64 {
            if let Some(ref d) = detail {
                if d.contains("Never") {
                    return 999;
                }
                // Extract number of days from "Last synced X days ago"
                if let Some(first_word) = d.split_whitespace().nth(2) {
                    if let Ok(n) = first_word.parse::<i64>() {
                        return n;
                    }
                }
            }
            0
        };
        extract_days(&b.detail).cmp(&extract_days(&a.detail))
    });

    Ok(AskResponse {
        summary: format!(
            "Found {} student{} who haven't completed a study session for at least {} consecutive days.",
            rows.len(),
            if rows.len() == 1 { "" } else { "s" },
            time_days
        ),
        intent: "missed_practice".into(),
        navigate_to: Some("stats".into()),
        rows,
    })
}

/// Students whose retention dropped significantly — "practice fell off"
async fn retention_drop(
    ctx: &AppContext,
    q: &str,
    visible: &scope::StudentScope,
) -> Result<AskResponse> {
    let subject_filter = extract_subject(q);
    let time_filter = extract_time_window(q); // days

    // Query the caller's unresolved exceptions, sorted by most recent
    let mut find = ret_exception_entity::Entity::find()
        .filter(ret_exception_entity::Column::ResolvedAt.is_null())
        .order_by_desc(ret_exception_entity::Column::DetectedAt);
    if let Some(cond) = visible.student_id_filter(ret_exception_entity::Column::UserId) {
        find = find.filter(cond);
    }
    let mut exceptions = find.all(&ctx.db).await?;

    // Subject filter
    if let Some(ref subject) = subject_filter {
        exceptions.retain(|e| e.deck_id.to_lowercase().contains(&subject.to_lowercase()));
    }

    // Time filter: only recent exceptions
    let now = chrono::Utc::now().timestamp();
    let cutoff = now - (time_filter * 24 * 3600);
    exceptions.retain(|e| e.detected_at >= cutoff);

    let rows: Vec<AskRow> = exceptions
        .into_iter()
        .map(|e| {
            let days_ago = (now - e.detected_at) / 86400;
            AskRow {
                label: format!("Student {}", e.user_id),
                value: format!(
                    "{:.0}% → {:.0}% (threshold)",
                    e.retention_rate * 100.0,
                    e.threshold * 100.0
                ),
                status: Some("warn".into()),
                detail: Some(format!(
                    "Deck: {} · detected {} day{} ago",
                    e.deck_id,
                    days_ago,
                    if days_ago == 1 { "" } else { "s" }
                )),
            }
        })
        .collect();

    let subject_text = subject_filter
        .map(|s| format!(" for {}", s))
        .unwrap_or_default();

    Ok(AskResponse {
        summary: format!(
            "{} student{} showed retention drops{} in the past {} day{}. {}",
            rows.len(),
            if rows.len() == 1 { "" } else { "s" },
            subject_text,
            time_filter,
            if time_filter == 1 { "" } else { "s" },
            if rows.is_empty() {
                "No recent drops detected — retention is holding steady. 👍"
            } else {
                "Consider reviewing their study patterns or adjusting difficulty."
            }
        ),
        intent: "retention_drop".into(),
        navigate_to: Some("stats".into()),
        rows,
    })
}

/// Deck-level health summary, limited to the caller's own students.
async fn deck_health(ctx: &AppContext, visible: &scope::StudentScope) -> Result<AskResponse> {
    let mut find = ret_exception_entity::Entity::find()
        .filter(ret_exception_entity::Column::ResolvedAt.is_null());
    if let Some(cond) = visible.student_id_filter(ret_exception_entity::Column::UserId) {
        find = find.filter(cond);
    }
    let exceptions = find.all(&ctx.db).await?;

    // Group by deck_id
    let mut deck_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for e in &exceptions {
        *deck_counts.entry(e.deck_id.clone()).or_insert(0) += 1;
    }

    let mut rows: Vec<AskRow> = deck_counts
        .into_iter()
        .map(|(deck, count)| {
            let status = if count >= 3 {
                "danger"
            } else if count >= 1 {
                "warn"
            } else {
                "ok"
            };
            AskRow {
                label: deck,
                value: format!(
                    "{} flagged student{}",
                    count,
                    if count == 1 { "" } else { "s" }
                ),
                status: Some(status.to_string()),
                detail: None,
            }
        })
        .collect();

    rows.sort_by(|a, b| b.status.cmp(&a.status)); // danger first

    Ok(AskResponse {
        summary: format!(
            "{} deck{} with active flags. {}",
            rows.len(),
            if rows.len() == 1 { "" } else { "s" },
            if rows.is_empty() {
                "All decks are healthy! 🎉"
            } else {
                "Decks marked red need immediate attention."
            }
        ),
        intent: "deck_health".into(),
        navigate_to: Some("capsules".into()),
        rows,
    })
}

/// Recent unresolved exceptions for the caller's own students.
async fn recent_exceptions(ctx: &AppContext, visible: &scope::StudentScope) -> Result<AskResponse> {
    let mut find = ret_exception_entity::Entity::find()
        .filter(ret_exception_entity::Column::ResolvedAt.is_null());
    if let Some(cond) = visible.student_id_filter(ret_exception_entity::Column::UserId) {
        find = find.filter(cond);
    }
    let exceptions = find
        .order_by_desc(ret_exception_entity::Column::DetectedAt)
        .limit(20)
        .all(&ctx.db)
        .await?;

    let rows: Vec<AskRow> = exceptions
        .into_iter()
        .map(|e| AskRow {
            label: format!("{} / {}", e.user_id, e.deck_id),
            value: format!(
                "{:.0}% (limit {:.0}%)",
                e.retention_rate * 100.0,
                e.threshold * 100.0
            ),
            status: Some(
                if e.retention_rate < 0.40 {
                    "danger"
                } else {
                    "warn"
                }
                .into(),
            ),
            detail: Some(format!("Type: {}", e.exception_type)),
        })
        .collect();

    Ok(AskResponse {
        summary: format!(
            "{} active exception{} in the system. {}",
            rows.len(),
            if rows.len() == 1 { "" } else { "s" },
            if rows.is_empty() {
                "System is clean — no active alerts. 🎉"
            } else {
                "Review the flagged items above."
            }
        ),
        intent: "recent_exceptions".into(),
        navigate_to: Some("capsules".into()),
        rows,
    })
}

/// Answer counting/enumeration questions with live DB totals:
/// "how many students?", "how many classes?", "how many decks/cards?", etc.
async fn count_question(
    ctx: &AppContext,
    q: &str,
    user: &AuthUser,
    visible: &scope::StudentScope,
) -> Result<AskResponse> {
    let now = chrono::Utc::now().timestamp();
    let month_ago = now - 30 * 24 * 3600;
    // T-315 bug 3: match the role the same way the scope helpers do — case
    // insensitively — so a stored "Admin"/"ADMIN" role cannot silently lose
    // school-wide visibility here while every other scoped query treats it
    // as admin.
    let is_admin = user.role.eq_ignore_ascii_case("admin");

    // Live counts from the database. Students, teachers, classes and decks are
    // all scoped to the caller: a teacher's overview must never move when a
    // foreign teacher's workspace grows — and the deck/card totals must match
    // the caller's own Decks tab (S2d scopes `GET /management/decks` through
    // `scope::deck_scope`, reused here).
    let mut students_find = user::Entity::find().filter(user::Column::Role.eq("student"));
    if let Some(cond) = visible.student_id_filter(user::Column::Id) {
        students_find = students_find.filter(cond);
    }
    let students_total = students_find.count(&ctx.db).await? as u64;

    // A teacher is their own single "teacher" row; an admin sees the school.
    let teachers_self = if is_admin {
        None
    } else {
        user::Entity::find_by_id(user.id).one(&ctx.db).await?
    };
    let teachers_total = if is_admin {
        user::Entity::find()
            .filter(user::Column::Role.eq("teacher"))
            .count(&ctx.db)
            .await? as u64
    } else {
        u64::from(teachers_self.is_some())
    };
    let classes_total = class::Entity::find()
        .filter(scope::class_scope(user))
        .count(&ctx.db)
        .await? as u64;
    // S2d: the deck list is ownership-scoped, so the deck and card totals are
    // drawn through the same filter — otherwise the chatbox reports the size of
    // every other teacher's catalogue.
    let decks_total = deck::Entity::find()
        .filter(scope::deck_scope(user))
        .count(&ctx.db)
        .await? as u64;

    let cards_total = deck::Entity::find()
        .filter(scope::deck_scope(user))
        .all(&ctx.db)
        .await?
        .iter()
        .map(|d| d.card_count as u64)
        .sum::<u64>();

    // "this month" approximations — created within last 30 days
    let mut students_new_find = user::Entity::find()
        .filter(user::Column::Role.eq("student"))
        .filter(user::Column::CreatedAt.gte(month_ago));
    if let Some(cond) = visible.student_id_filter(user::Column::Id) {
        students_new_find = students_new_find.filter(cond);
    }
    let students_new = students_new_find.count(&ctx.db).await? as u64;
    let teachers_new = if is_admin {
        user::Entity::find()
            .filter(user::Column::Role.eq("teacher"))
            .filter(user::Column::CreatedAt.gte(month_ago))
            .count(&ctx.db)
            .await? as u64
    } else {
        teachers_self
            .as_ref()
            .map(|t| u64::from(t.created_at >= month_ago))
            .unwrap_or(0)
    };
    let classes_new = class::Entity::find()
        .filter(scope::class_scope(user))
        .filter(class::Column::CreatedAt.gte(month_ago))
        .count(&ctx.db)
        .await? as u64;
    let decks_new = deck::Entity::find()
        .filter(scope::deck_scope(user))
        .filter(deck::Column::CreatedAt.gte(month_ago))
        .count(&ctx.db)
        .await? as u64;

    let this_month = q.contains("this month") || q.contains("last month") || q.contains("recently");

    // Decide which metric(s) the user is asking about.
    let want_students = q.contains("student");
    let want_teachers = q.contains("teacher");
    let want_classes = q.contains("class");
    let want_decks = q.contains("deck");
    let want_cards = q.contains("card");

    let pick = |total: u64, new: u64| -> u64 {
        if this_month {
            new
        } else {
            total
        }
    };

    let mut parts: Vec<String> = Vec::new();
    // Parts are plain "N unit" phrases; the scope ("currently" / "this month")
    // is added by the summary sentence so it is never repeated in the parts.
    if want_students {
        parts.push(format!("{} students", pick(students_total, students_new)));
    }
    if want_teachers {
        parts.push(format!("{} teachers", pick(teachers_total, teachers_new)));
    }
    if want_classes {
        parts.push(format!("{} classes", pick(classes_total, classes_new)));
    }
    if want_decks {
        parts.push(format!("{} decks", pick(decks_total, decks_new)));
    }
    if want_cards {
        parts.push(format!("{} cards", cards_total));
    }

    // Generic "how many" with no specific noun → give the full overview.
    let summary = if parts.is_empty() {
        format!(
            "Here's your current overview: {} students, {} teachers, {} classes, {} decks, and {} total cards.",
            students_total, teachers_total, classes_total, decks_total, cards_total
        )
    } else if this_month {
        // e.g. "how many students this month?" → "This month: 4 students."
        format!("This month: {}.", parts.join(", "))
    } else {
        // e.g. "how many students are there?" → "There are 4 students currently."
        format!("There are {} currently.", parts.join(", "))
    };

    // Structured rows for the chatbox UI
    let rows: Vec<AskRow> = vec![
        AskRow {
            label: "Students".into(),
            value: students_total.to_string(),
            status: Some("ok".into()),
            detail: None,
        },
        AskRow {
            label: "Teachers".into(),
            value: teachers_total.to_string(),
            status: Some("ok".into()),
            detail: None,
        },
        AskRow {
            label: "Classes".into(),
            value: classes_total.to_string(),
            status: Some("ok".into()),
            detail: None,
        },
        AskRow {
            label: "Decks".into(),
            value: decks_total.to_string(),
            status: Some("ok".into()),
            detail: None,
        },
        AskRow {
            label: "Cards".into(),
            value: cards_total.to_string(),
            status: Some("ok".into()),
            detail: None,
        },
    ];

    Ok(AskResponse {
        summary,
        intent: "count_question".into(),
        navigate_to: Some("stats".into()),
        rows,
    })
}

/// Fallback when the NLU couldn't classify the query's **intent**.
///
/// We deliberately do *not* scan the raw query for broad words like "class"/
/// "practice"/"study" to decide navigation — that would misroute almost any
/// ordinary sentence (e.g. "order pizza for the class party" → Classes screen).
///
/// We *do* navigate, but only for narrow, high-precision signals: a deck
/// **action** (upload / import / distribute), a deck **listing** question
/// ("where are our decks?", "show my decks"), or a student **roster**
/// question ("who are our students?"). All three are "point me at the
/// screen" questions, not data questions — the chatbox routes instead of
/// pretending to answer. (Added 2027-01-01: the owner's first two real
/// questions were exactly a deck-location and a roster query.)
///
/// Otherwise we stay put and return a helpful "I'm best at: …" suggestion list
/// rather than a bare "Sorry, I could not answer that."
/// (Frontend command chips that navigate do so via `Router.navigate`, not here,
/// so they are unaffected by this logic.)
fn unknown_intent(q: &str) -> AskResponse {
    // Navigation routing for common questions that have no analytics intent.
    // These are "point me at the screen" questions, so we route instead of
    // guessing at data we don't aggregate here.
    let ql = q.to_lowercase();
    let listing_words = ["where", "list", "show", "see", "all", "find", "view", "open", "go to", "which"];
    let deck_listing = ql.contains("deck") && listing_words.iter().any(|w| ql.contains(w));
    let student_words = ["student", "roster", "learner", "pupil", "enrolled"];
    let student_listing = student_words.iter().any(|w| ql.contains(w))
        && (listing_words.iter().any(|w| ql.contains(w)) || ql.contains("who"));

    let navigate_to: Option<String> = if ql.contains("deck")
        && (ql.contains("upload") || ql.contains("import") || ql.contains("distribut"))
    {
        Some("decks".into())
    } else if deck_listing {
        Some("decks".into())
    } else if student_listing {
        // Students live inside their classes; the Classes screen is the roster.
        Some("classes".into())
    } else {
        None
    };

    let summary = if navigate_to.is_some() {
        format!(
            "Sure — that lives on the {} screen. I've taken you there.",
            match navigate_to.as_deref() {
                Some("decks") => "Decks",
                Some("classes") => "Classes",
                _ => "",
            }
        )
    } else {
        format!(
            "I'm not sure what you're asking about. I'm best at:\n\
             • \"Which students are having trouble?\"\n\
             • \"Who hasn't practiced in the past two weeks?\"\n\
             • \"How are my decks doing?\"\n\
             • \"How many students / classes / decks do I have?\"\n\
             • \"Show me recent exceptions\"\n\n\
             You asked: \"{}\"",
            q
        )
    };

    AskResponse {
        summary,
        intent: "unknown".into(),
        navigate_to,
        rows: vec![],
    }
}

/// Which "point me at it" listing question the query asks, if any.
///
/// Runs BEFORE the NLU intent match: these questions are rosters/inventories,
/// not analytics, and no classifier reliably separates them ("where are our
/// decks?" was classified `deck_health` by the LLM on 2027-01-01). A query
/// that ALSO carries an analytics signal (health/retention/trouble/how many)
/// keeps the analytics intent instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Listing {
    Decks,
    Students,
    Classes,
}

fn listing_kind(q: &str) -> Option<Listing> {
    let ql = q.to_lowercase();
    // Analytics signals win over listing phrases.
    let analytics = [
        "trouble", "struggl", "failing", "behind", "health", "doing", "worst",
        "poor", "flagged", "exception", "problem", "retention", "miss",
        "practice", "progress", "count", "how many",
    ];
    if analytics.iter().any(|w| ql.contains(w)) {
        return None;
    }
    let listing = [
        "where", "list of", "show me", "show all", "find", "names of", "roster",
        "who are", "which", "what", "all my", "all decks", "all classes",
        "our decks", "our classes", "our students", "my decks", "my classes",
        "my students", "the name of",
    ];
    if !listing.iter().any(|w| ql.contains(w)) {
        return None;
    }

    if ql.contains("deck") {
        return Some(Listing::Decks);
    }
    let student_words = ["student", "roster", "learner", "pupil", "enrolled", "kids"];
    if student_words.iter().any(|w| ql.contains(w)) {
        return Some(Listing::Students);
    }
    if ql.contains("class") {
        return Some(Listing::Classes);
    }
    None
}

/// Answer a listing question WITH DATA (not just navigation): the rows the
/// chatbox already renders carry the actual names, and `navigate_to` still
/// opens the matching screen.
async fn listing_answer(
    ctx: &AppContext,
    user: &AuthUser,
    visible: &scope::StudentScope,
    listing: Listing,
) -> Result<AskResponse> {
    match listing {
        Listing::Decks => {
            let decks = deck::Entity::find()
                .filter(scope::deck_scope(user))
                .order_by_asc(deck::Column::Name)
                .all(&ctx.db)
                .await?;
            let rows: Vec<AskRow> = decks
                .iter()
                .map(|d| AskRow {
                    label: d.name.clone(),
                    value: format!("{} cards", d.card_count),
                    status: Some("ok".into()),
                    detail: None,
                })
                .collect();
            let summary = if rows.is_empty() {
                "You have no decks yet — I've opened the Decks screen, where you can upload one."
                    .to_string()
            } else {
                format!(
                    "You have {} deck{}. Here they are — I've also opened the Decks screen.",
                    rows.len(),
                    if rows.len() == 1 { "" } else { "s" }
                )
            };
            Ok(AskResponse {
                summary,
                intent: "decks".into(),
                navigate_to: Some("decks".into()),
                rows,
            })
        }
        Listing::Students => {
            // Students inside the caller's scope, with their class names.
            let students: Vec<user::Model> = match visible {
                scope::StudentScope::All => user::Entity::find()
                    .filter(user::Column::Role.eq("student"))
                    .order_by_asc(user::Column::Id)
                    .all(&ctx.db)
                    .await?,
                scope::StudentScope::Visible(list) => list.clone(),
            };
            let student_ids: Vec<String> = students.iter().map(|u| u.id.to_string()).collect();
            let mut class_by_student: std::collections::HashMap<String, Vec<String>> =
                std::collections::HashMap::new();
            if !student_ids.is_empty() {
                let enrollments = class_enrollment::Entity::find()
                    .filter(class_enrollment::Column::StudentId.is_in(student_ids.clone()))
                    .filter(class_enrollment::Column::Active.eq(true))
                    .all(&ctx.db)
                    .await?;
                let class_ids: Vec<String> = enrollments
                    .iter()
                    .map(|e| e.class_id.clone())
                    .collect::<std::collections::BTreeSet<_>>()
                    .into_iter()
                    .collect();
                let mut classes: std::collections::HashMap<String, String> =
                    std::collections::HashMap::new();
                for c in class::Entity::find()
                    .filter(class::Column::Id.is_in(class_ids))
                    .all(&ctx.db)
                    .await?
                {
                    classes.insert(c.id.clone(), c.name);
                }
                for e in enrollments {
                    if let Some(name) = classes.get(&e.class_id) {
                        class_by_student
                            .entry(e.student_id.clone())
                            .or_default()
                            .push(name.clone());
                    }
                }
            }
            let rows: Vec<AskRow> = students
                .iter()
                .map(|u| {
                    let name = u
                        .full_name
                        .clone()
                        .filter(|n| !n.trim().is_empty())
                        .unwrap_or_else(|| u.username.clone());
                    let mut classes = class_by_student
                        .get(&u.id.to_string())
                        .cloned()
                        .unwrap_or_default();
                    classes.sort();
                    let detail = if classes.is_empty() {
                        "not enrolled in any class".to_string()
                    } else {
                        classes.join(", ")
                    };
                    AskRow {
                        label: name,
                        value: String::new(),
                        status: Some("ok".into()),
                        detail: Some(detail),
                    }
                })
                .collect();
            let summary = if rows.is_empty() {
                "You have no students enrolled yet — I've opened the Classes screen."
                    .to_string()
            } else {
                format!(
                    "You have {} enrolled student{}. Here they are — I've also opened the Classes screen.",
                    rows.len(),
                    if rows.len() == 1 { "" } else { "s" }
                )
            };
            Ok(AskResponse {
                summary,
                intent: "roster".into(),
                navigate_to: Some("classes".into()),
                rows,
            })
        }
        Listing::Classes => {
            let classes = class::Entity::find()
                .filter(scope::class_scope(user))
                .order_by_asc(class::Column::Name)
                .all(&ctx.db)
                .await?;
            let class_ids: Vec<String> = classes.iter().map(|c| c.id.clone()).collect();
            let mut counts: std::collections::HashMap<String, u64> =
                std::collections::HashMap::new();
            if !class_ids.is_empty() {
                let enrollments = class_enrollment::Entity::find()
                    .filter(class_enrollment::Column::ClassId.is_in(class_ids))
                    .filter(class_enrollment::Column::Active.eq(true))
                    .all(&ctx.db)
                    .await?;
                for e in enrollments {
                    *counts.entry(e.class_id.clone()).or_default() += 1;
                }
            }
            let rows: Vec<AskRow> = classes
                .iter()
                .map(|c| AskRow {
                    label: c.name.clone(),
                    value: format!(
                        "{} student{}",
                        counts.get(&c.id).copied().unwrap_or(0),
                        if counts.get(&c.id).copied().unwrap_or(0) == 1 {
                            ""
                        } else {
                            "s"
                        }
                    ),
                    status: Some("ok".into()),
                    detail: None,
                })
                .collect();
            let summary = if rows.is_empty() {
                "You don't have any classes yet — I've opened the Classes screen, where you can create one."
                    .to_string()
            } else if rows.len() == 1 {
                format!("Your class is \"{}\" — I've also opened the Classes screen.", rows[0].label)
            } else {
                format!(
                    "You have {} classes. Here they are — I've also opened the Classes screen.",
                    rows.len()
                )
            };
            Ok(AskResponse {
                summary,
                intent: "classes".into(),
                navigate_to: Some("classes".into()),
                rows,
            })
        }
    }
}

// ── Helpers ─────────────────────────────────────────────────────────

/// Extract a subject/deck name from the query (e.g., "7th Grade math").
fn extract_subject(q: &str) -> Option<String> {
    let subjects = [
        "math",
        "algebra",
        "geometry",
        "biology",
        "physics",
        "chemistry",
        "vocab",
        "vocabulary",
        "spanish",
        "french",
        "history",
        "science",
        "7th grade",
        "8th grade",
        "9th grade",
        "grade 7",
        "grade 8",
        "grade 9",
    ];
    for s in &subjects {
        if q.contains(s) {
            return Some(s.to_string());
        }
    }
    None
}

/// Extract time window from query (default 14 days).
fn extract_time_window(q: &str) -> i64 {
    if q.contains("past two weeks") || q.contains("last two weeks") || q.contains("2 weeks") {
        14
    } else if q.contains("past week") || q.contains("last week") || q.contains("1 week") {
        7
    } else if q.contains("past month") || q.contains("last month") {
        30
    } else if q.contains("past 3 days") || q.contains("last 3 days") {
        3
    } else {
        14 // default
    }
}
