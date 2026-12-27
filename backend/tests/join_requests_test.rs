//! T-326 — WhatsApp waiting-room class join (backend contract tests).
//!
//! Exercises the whole public-join → teacher waiting-room loop end to end
//! against the real in-process server and a fresh database per test:
//!
//! - public surface (`/api/v1/public/join/{code}[/status]`, `/join/{code}`,
//!   `/join/join.js`) is never 403 for an unauthenticated caller;
//! - approval mode records a pending request WITHOUT creating any account or
//!   enrollment until a teacher approves it;
//! - open mode auto-approves; closed mode records nothing;
//! - duplicate / similar / incomplete flags are computed for pending rows;
//! - approve (with optional display-name edit), reject (with reason), merge
//!   into an existing student, bulk actions, roster CSV export (formula
//!   guard), settings, code rotation, rate limit and pending cap.
//!
//! Design: `specs/design/2026-12-20-class-join-waiting-room.md`.
//!
//! Run with: `cargo nextest run -p backend --profile ci --test join_requests_test`

use loco_rs::testing;
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter, Set};
use serde_json::{json, Value};

// ── Seeded teacher ───────────────────────────────────────────────────────────

const TEACHER: i64 = 401;

fn mint(user_id: i64, role: &str) -> String {
    backend::services::auth::encode_token(
        user_id,
        role,
        &format!("t326-{role}-{user_id}@test.edu"),
        0,
        86400,
    )
    .expect("minting a JWT for the T-326 harness must succeed")
}

async fn seed_user(ctx: &loco_rs::app::AppContext, id: i64, username: &str, role: &str) {
    let now = chrono::Utc::now().timestamp();
    let u = backend::models::entities::user::ActiveModel {
        id: Set(id),
        username: Set(username.to_string()),
        email: Set(format!("{username}@test.edu")),
        full_name: Set(Some(format!("{username} display"))),
        role: Set(role.to_string()),
        kiosk_level: Set(0),
        token_version: Set(0),
        is_active: Set(true),
        google_sub: Set(None),
        subsection_id: Set(None),
        password_hash: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
    };
    backend::models::entities::user::Entity::insert(u)
        .exec(&ctx.db)
        .await
        .expect("inserting a seeded T-326 user must succeed");
}

async fn seed_enrollment(
    ctx: &loco_rs::app::AppContext,
    class_id: &str,
    student_id: i64,
    display_name: &str,
) {
    let now = chrono::Utc::now().timestamp();
    let e = backend::models::entities::class_enrollment::ActiveModel {
        id: sea_orm::ActiveValue::NotSet,
        class_id: Set(class_id.to_string()),
        student_id: Set(student_id.to_string()),
        enrolled_at: Set(now),
        active: Set(true),
        display_name: Set(Some(display_name.to_string())),
        metadata_json: Set(None),
    };
    backend::models::entities::class_enrollment::Entity::insert(e)
        .exec(&ctx.db)
        .await
        .expect("inserting a seeded T-326 enrollment must succeed");
}

// ── HTTP helpers ─────────────────────────────────────────────────────────────

macro_rules! http {
    ($method:ident, $server:expr, $token:expr, $path:expr) => {{
        let resp = $server
            .$method($path)
            .add_header("Authorization", format!("Bearer {}", $token))
            .await;
        (resp.status_code().as_u16(), resp.text())
    }};
    ($method:ident, $server:expr, $token:expr, $path:expr, $body:expr) => {{
        let resp = $server
            .$method($path)
            .add_header("Authorization", format!("Bearer {}", $token))
            .json(&$body)
            .await;
        (resp.status_code().as_u16(), resp.text())
    }};
}

fn json_body(text: &str) -> Value {
    match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => panic!("invalid JSON from response body: {e}\nbody: {text:?}"),
    }
}

macro_rules! create_class {
    ($server:expr, $token:expr, $name:expr) => {{
        let (status, text) = http!(
            post,
            $server,
            $token,
            "/api/v1/management/classes",
            json!({ "name": $name, "subject_area": "t326" })
        );
        assert_eq!(status, 200, "class create failed: {text}");
        let body = json_body(&text);
        (
            body["id"]
                .as_str()
                .expect("class id in create body")
                .to_string(),
            body["class_code"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
        )
    }};
}

struct JoinResp {
    status: u16,
    body: Value,
    set_cookie: Option<String>,
    retry_after: Option<String>,
}

async fn join_submit(
    server: &axum_test::TestServer,
    code: &str,
    name: &str,
    identifier: Option<&str>,
    ip: &str,
    device: Option<&str>,
) -> JoinResp {
    let path = format!("/api/v1/public/join/{code}");
    let req = server.post(path.as_str()).add_header("X-Forwarded-For", ip);
    let req = if let Some(d) = device {
        req.add_header("Cookie", format!("ankitov_join_device={d}"))
    } else {
        req
    };
    let resp = req
        .json(&json!({ "proposed_name": name, "identifier": identifier }))
        .await;
    let status = resp.status_code().as_u16();
    let set_cookie = resp
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let retry_after = resp
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let text = resp.text();
    let body = serde_json::from_str(&text).unwrap_or(Value::String(text));
    JoinResp {
        status,
        body,
        set_cookie,
        retry_after,
    }
}

async fn join_status(
    server: &axum_test::TestServer,
    code: &str,
    device: Option<&str>,
) -> (u16, Value) {
    let path = format!("/api/v1/public/join/{code}/status");
    let req = server.get(path.as_str());
    let req = if let Some(d) = device {
        req.add_header("Cookie", format!("ankitov_join_device={d}"))
    } else {
        req
    };
    let resp = req.await;
    let status = resp.status_code().as_u16();
    let text = resp.text();
    (status, serde_json::from_str(&text).unwrap_or(Value::String(text)))
}

fn rid_of(body: &Value) -> i32 {
    body["request_id"]
        .as_i64()
        .expect("request_id in response body") as i32
}

fn dev(n: u32) -> String {
    format!("{n:032x}")
}

async fn join_row_count(ctx: &loco_rs::app::AppContext, class_id: &str) -> u64 {
    backend::models::entities::class_join_request::Entity::find()
        .filter(backend::models::entities::class_join_request::Column::ClassId.eq(class_id))
        .count(&ctx.db)
        .await
        .expect("counting join requests must succeed")
}

fn find_req<'a>(list: &'a Value, id: i32) -> &'a Value {
    list["requests"]
        .as_array()
        .expect("requests array")
        .iter()
        .find(|r| r["id"].as_i64() == Some(id as i64))
        .unwrap_or_else(|| panic!("request {id} missing from list: {list}"))
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn default_join_mode_is_approval_and_closed_refuses() {
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        seed_user(&ctx, TEACHER, "t326-teacher", "teacher").await;
        let t = mint(TEACHER, "teacher");
        let (class_id, code) = create_class!(server, t, "T326 Closed Room");
        assert!(!code.is_empty());

        let (status, text) = http!(
            get,
            server,
            t,
            &format!("/api/v1/management/classes/{class_id}/join-requests")
        );
        assert_eq!(status, 200, "list failed: {text}");
        let list = json_body(&text);
        assert_eq!(list["join_mode"], "approval");
        assert_eq!(list["require_identifier"], false);
        assert_eq!(list["counts"]["pending"], 0);
        assert_eq!(list["counts"]["total"], 0);

        // Close the class: submissions are politely refused with 200 + status
        // "closed" and nothing is recorded.
        let (status, text) = http!(
            patch,
            server,
            t,
            &format!("/api/v1/management/classes/{class_id}/join-settings"),
            json!({ "join_mode": "closed" })
        );
        assert_eq!(status, 200, "closing failed: {text}");
        assert_eq!(json_body(&text)["join_mode"], "closed");

        let r = join_submit(&server, &code, "Closed Kid", None, "203.0.113.1", None).await;
        assert_eq!(r.status, 200, "closed submit must be a 200: {:?}", r.body);
        assert_eq!(r.body["status"], "closed");
        assert_eq!(join_row_count(&ctx, &class_id).await, 0);
        let (status, body) = join_status(&server, &code, None).await;
        assert_eq!(status, 200);
        assert_eq!(body["status"], "closed");

        // Validation of the settings payload.
        let (status, text) = http!(
            patch,
            server,
            t,
            &format!("/api/v1/management/classes/{class_id}/join-settings"),
            json!({ "join_mode": "bogus" })
        );
        assert_eq!(status, 400);
        assert!(
            text.contains("join_mode must be one of: approval, open, closed"),
            "unexpected error: {text}"
        );

        let (status, text) = http!(
            patch,
            server,
            t,
            &format!("/api/v1/management/classes/{class_id}/join-settings"),
            json!({})
        );
        assert_eq!(status, 400);
        assert!(
            text.contains("provide join_mode and/or require_identifier"),
            "unexpected error: {text}"
        );

        let (status, text) = http!(
            patch,
            server,
            t,
            &format!("/api/v1/management/classes/{class_id}/join-settings"),
            json!({ "join_mode": " Open " })
        );
        assert_eq!(status, 200, "trimmed mode failed: {text}");
        assert_eq!(json_body(&text)["join_mode"], "open");
    })
    .await;
}

#[tokio::test]
async fn open_mode_auto_approves_and_issues_activation_code() {
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        seed_user(&ctx, TEACHER, "t326-teacher", "teacher").await;
        let t = mint(TEACHER, "teacher");
        let (class_id, code) = create_class!(server, t, "T326 Open Room");

        let (status, text) = http!(
            patch,
            server,
            t,
            &format!("/api/v1/management/classes/{class_id}/join-settings"),
            json!({ "join_mode": "open" })
        );
        assert_eq!(status, 200, "opening failed: {text}");

        let r = join_submit(&server, &code, "Open Kid", None, "203.0.113.2", None).await;
        assert_eq!(r.status, 200, "open submit failed: {:?}", r.body);
        assert_eq!(r.body["status"], "approved");
        let rid = rid_of(&r.body);
        let user_id = r.body["user_id"].as_str().expect("user_id string").to_string();
        let login = r.body["login"].as_str().expect("login string").to_string();
        assert!(login.starts_with("stu-"), "login shape: {login}");
        let activation = r
            .body["activation_code"]
            .as_str()
            .expect("activation_code string")
            .to_string();
        assert_eq!(activation.chars().count(), 9, "XXXX-XXXX");
        assert!(activation.contains('-'));
        assert_eq!(r.body["display_name"], "Open Kid");

        let cookie = r.set_cookie.expect("set-cookie header on open submit");
        assert!(cookie.contains("ankitov_join_device="), "cookie: {cookie}");
        assert!(cookie.contains("HttpOnly"), "cookie: {cookie}");
        assert!(cookie.contains("SameSite=Lax"), "cookie: {cookie}");
        assert!(cookie.contains("Max-Age=2592000"), "cookie: {cookie}");
        assert!(cookie.contains("Path=/"), "cookie: {cookie}");
        let token = cookie
            .split("ankitov_join_device=")
            .nth(1)
            .and_then(|rest| rest.split(';').next())
            .expect("device token in cookie")
            .to_string();
        assert_eq!(token.len(), 32, "32-hex device token");

        // The account really exists and is an active student enrollment.
        let user_row = backend::models::entities::user::Entity::find()
            .filter(backend::models::entities::user::Column::Username.eq(login.as_str()))
            .one(&ctx.db)
            .await
            .expect("user lookup must succeed")
            .expect("approved user row must exist");
        assert_eq!(user_row.id.to_string(), user_id);
        assert_eq!(user_row.email, format!("{login}@class.local"));
        assert_eq!(user_row.role, "student");
        assert!(user_row.password_hash.is_some(), "activation hash stored");
        let enrollment = backend::models::entities::class_enrollment::Entity::find()
            .filter(backend::models::entities::class_enrollment::Column::ClassId.eq(&class_id))
            .filter(
                backend::models::entities::class_enrollment::Column::StudentId
                    .eq(user_row.id.to_string()),
            )
            .one(&ctx.db)
            .await
            .expect("enrollment lookup")
            .expect("enrollment row must exist");
        assert!(enrollment.active);
        assert_eq!(enrollment.display_name.as_deref(), Some("Open Kid"));

        // Status is keyed by the device cookie.
        let (status, body) = join_status(&server, &code, Some(&token)).await;
        assert_eq!(status, 200);
        assert_eq!(body["status"], "approved");
        assert_eq!(body["login"], login.as_str());
        let (status, body) = join_status(&server, &code, None).await;
        assert_eq!(status, 200);
        assert_eq!(body["status"], "none");

        // Unknown class code: JSON 404 for both endpoints.
        let r = join_submit(&server, "ZZZZZZ", "Ghost", None, "203.0.113.2", None).await;
        assert_eq!(r.status, 404);
        assert_eq!(
            r.body["error"],
            "This join link is no longer valid. Ask your teacher for a new link."
        );
        let (status, body) = join_status(&server, "ZZZZZZ", None).await;
        assert_eq!(status, 404);
        assert_eq!(
            body["error"],
            "This join link is no longer valid. Ask your teacher for a new link."
        );

        // Same device re-submitting is idempotent: same request, same
        // account, no extra user, and the activation code is NOT re-shown.
        let users_before = backend::models::entities::user::Entity::find()
            .count(&ctx.db)
            .await
            .expect("user count");
        let again = join_submit(&server, &code, "Different Name", None, "203.0.113.2", Some(&token)).await;
        assert_eq!(again.status, 200, "resubmit failed: {:?}", again.body);
        assert_eq!(again.body["status"], "approved");
        assert_eq!(rid_of(&again.body), rid);
        assert_eq!(again.body["login"], login.as_str());
        assert!(again.body.get("activation_code").is_none(), "no re-issue");
        let users_after = backend::models::entities::user::Entity::find()
            .count(&ctx.db)
            .await
            .expect("user count");
        assert_eq!(users_before, users_after, "resubmit must not create a user");
    })
    .await;
}

#[tokio::test]
async fn waiting_room_lists_pending_with_flags() {
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        seed_user(&ctx, TEACHER, "t326-teacher", "teacher").await;
        seed_user(&ctx, 431, "t326-yossi", "student").await;
        let t = mint(TEACHER, "teacher");
        let (class_id, code) = create_class!(server, t, "T326 Flags Room");
        seed_enrollment(&ctx, &class_id, 431, "Yossi Cohen").await;

        let (status, text) = http!(
            patch,
            server,
            t,
            &format!("/api/v1/management/classes/{class_id}/join-settings"),
            json!({ "require_identifier": true })
        );
        assert_eq!(status, 200, "require_identifier failed: {text}");
        assert_eq!(json_body(&text)["require_identifier"], true);

        let d1 = dev(101);
        let d2 = dev(102);
        let d3 = dev(103);
        let d4 = dev(104);
        let r1 = join_submit(&server, &code, "yossi  cohen", Some("ID-001"), "203.0.113.11", Some(&d1)).await;
        let r2 = join_submit(&server, &code, "Yossi Cohn", Some("ID-002"), "203.0.113.12", Some(&d2)).await;
        let r3 = join_submit(&server, &code, "Dana Levi", Some("ID-003"), "203.0.113.13", Some(&d3)).await;
        let r4 = join_submit(&server, &code, "Noa Shalev", None, "203.0.113.14", Some(&d4)).await;
        for r in [&r1, &r2, &r3, &r4] {
            assert_eq!(r.status, 200, "submit failed: {:?}", r.body);
            assert_eq!(r.body["status"], "pending");
        }
        let (id1, id2, id3, id4) = (rid_of(&r1.body), rid_of(&r2.body), rid_of(&r3.body), rid_of(&r4.body));

        let (status, text) = http!(
            get,
            server,
            t,
            &format!("/api/v1/management/classes/{class_id}/join-requests?status=pending")
        );
        assert_eq!(status, 200, "list failed: {text}");
        let list = json_body(&text);
        assert_eq!(list["class_id"], class_id.as_str());
        assert_eq!(list["class_name"], "T326 Flags Room");
        assert_eq!(list["class_code"], code.as_str());
        assert_eq!(list["join_mode"], "approval");
        assert_eq!(list["require_identifier"], true);
        assert_eq!(list["counts"]["pending"], 4);
        assert_eq!(list["counts"]["approved"], 0);
        assert_eq!(list["counts"]["total"], 4);
        assert_eq!(list["requests"].as_array().expect("array").len(), 4);

        let q1 = find_req(&list, id1);
        assert_eq!(q1["proposed_name"], "yossi cohen");
        assert_eq!(q1["flags"]["duplicate"], true);
        assert_eq!(q1["flags"]["incomplete"], false);

        let q2 = find_req(&list, id2);
        assert_eq!(q2["flags"]["duplicate"], false, "Yossi Cohn: {q2}");
        assert_eq!(q2["flags"]["similar"], true, "Yossi Cohn: {q2}");

        let q3 = find_req(&list, id3);
        assert_eq!(q3["flags"]["duplicate"], false);
        assert_eq!(q3["flags"]["similar"], false);
        assert_eq!(q3["flags"]["incomplete"], false);

        let q4 = find_req(&list, id4);
        assert_eq!(q4["flags"]["duplicate"], false);
        assert_eq!(q4["flags"]["similar"], false);
        assert_eq!(q4["flags"]["incomplete"], true);

        // Filtering by another status returns no requests but full counts.
        let (status, text) = http!(
            get,
            server,
            t,
            &format!("/api/v1/management/classes/{class_id}/join-requests?status=rejected")
        );
        assert_eq!(status, 200, "filtered list failed: {text}");
        let filtered = json_body(&text);
        assert_eq!(filtered["requests"].as_array().expect("array").len(), 0);
        assert_eq!(filtered["counts"]["pending"], 4);
        assert_eq!(filtered["counts"]["total"], 4);

        let (status, text) = http!(
            get,
            server,
            t,
            &format!("/api/v1/management/classes/{class_id}/join-requests?status=bogus")
        );
        assert_eq!(status, 400);
        assert!(
            text.contains("status must be one of: pending, approved, rejected, merged, all"),
            "unexpected error: {text}"
        );
    })
    .await;
}

#[tokio::test]
async fn approve_creates_one_account_and_edit_overrides_display_name() {
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        seed_user(&ctx, TEACHER, "t326-teacher", "teacher").await;
        let t = mint(TEACHER, "teacher");
        let (class_id, code) = create_class!(server, t, "T326 Approve Room");
        let base = format!("/api/v1/management/classes/{class_id}/join-requests");

        let r1 = join_submit(&server, &code, "Dana Levi", Some("ID-100"), "203.0.113.21", Some(&dev(201))).await;
        let r2 = join_submit(&server, &code, "Eli Mizrahi", Some("ID-101"), "203.0.113.22", Some(&dev(202))).await;
        let r3 = join_submit(&server, &code, "Noa Shalev", Some("ID-102"), "203.0.113.23", Some(&dev(203))).await;
        let r4 = join_submit(&server, &code, "Avi Cohen", Some("ID-103"), "203.0.113.24", Some(&dev(204))).await;
        for r in [&r1, &r2, &r3, &r4] {
            assert_eq!(r.status, 200, "submit failed: {:?}", r.body);
        }
        let (id1, id2, id3, id4) = (rid_of(&r1.body), rid_of(&r2.body), rid_of(&r3.body), rid_of(&r4.body));

        // Wait! approval only creates the account on approve.
        assert_eq!(
            backend::models::entities::user::Entity::find()
                .count(&ctx.db)
                .await
                .expect("user count"),
            1,
            "pending requests create no users"
        );

        // Approve as proposed.
        let (status, text) = http!(post, server, t, &format!("{base}/{id1}/approve"), json!({}));
        assert_eq!(status, 200, "approve failed: {text}");
        let approved = json_body(&text);
        assert_eq!(approved["status"], "approved");
        assert_eq!(approved["request_id"], id1);
        assert_eq!(approved["class_id"], class_id.as_str());
        assert_eq!(approved["display_name"], "Dana Levi");
        let login = approved["login"].as_str().expect("login").to_string();
        let activation = approved["activation_code"].as_str().expect("activation code");
        assert_eq!(activation.chars().count(), 9);
        assert!(activation.contains('-'));
        let user_id = approved["user_id"].as_str().expect("user_id").to_string();

        let user_row = backend::models::entities::user::Entity::find()
            .filter(backend::models::entities::user::Column::Username.eq(login.as_str()))
            .one(&ctx.db)
            .await
            .expect("user lookup")
            .expect("approved user row must exist");
        assert_eq!(user_row.id.to_string(), user_id);
        assert_eq!(user_row.email, format!("{login}@class.local"));
        assert_eq!(user_row.role, "student");
        assert!(user_row.password_hash.is_some());
        assert_eq!(user_row.full_name.as_deref(), Some("Dana Levi"));

        let enrollment = backend::models::entities::class_enrollment::Entity::find()
            .filter(backend::models::entities::class_enrollment::Column::ClassId.eq(&class_id))
            .filter(
                backend::models::entities::class_enrollment::Column::StudentId.eq(user_id.clone()),
            )
            .one(&ctx.db)
            .await
            .expect("enrollment lookup")
            .expect("enrollment row must exist");
        assert!(enrollment.active);
        assert_eq!(enrollment.display_name.as_deref(), Some("Dana Levi"));
        let meta: Value = serde_json::from_str(
            enrollment.metadata_json.as_deref().expect("enrollment metadata"),
        )
        .expect("metadata json");
        assert_eq!(meta["identifier"], "ID-100");
        assert_eq!(meta["source"], "join_request");

        let req_row = backend::models::entities::class_join_request::Entity::find_by_id(id1)
            .one(&ctx.db)
            .await
            .expect("request lookup")
            .expect("request row");
        assert_eq!(req_row.status, "approved");
        assert_eq!(req_row.decided_by, Some(TEACHER));
        assert_eq!(req_row.student_id.as_deref(), Some(user_id.as_str()));

        // Second approve → 409 conflict.
        let (status, text) = http!(post, server, t, &format!("{base}/{id1}/approve"), json!({}));
        assert_eq!(status, 409, "double approve: {text}");
        assert!(text.contains("already approved"), "unexpected error: {text}");

        // Edit override is trimmed.
        let (status, text) = http!(
            post,
            server,
            t,
            &format!("{base}/{id2}/approve"),
            json!({ "display_name": "  Dana L.  " })
        );
        assert_eq!(status, 200, "override approve failed: {text}");
        assert_eq!(json_body(&text)["display_name"], "Dana L.");

        // Blank override falls back to the proposed name.
        let (status, text) = http!(
            post,
            server,
            t,
            &format!("{base}/{id3}/approve"),
            json!({ "display_name": "   " })
        );
        assert_eq!(status, 200, "blank override approve failed: {text}");
        assert_eq!(json_body(&text)["display_name"], "Noa Shalev");

        // Overlong override → 400 and the request stays pending.
        let too_long = "x".repeat(81);
        let (status, text) = http!(
            post,
            server,
            t,
            &format!("{base}/{id4}/approve"),
            json!({ "display_name": too_long })
        );
        assert_eq!(status, 400, "overlong override: {text}");
        assert!(
            text.contains("display name must be 1-80 characters"),
            "unexpected error: {text}"
        );
        let req_row = backend::models::entities::class_join_request::Entity::find_by_id(id4)
            .one(&ctx.db)
            .await
            .expect("request lookup")
            .expect("request row");
        assert_eq!(req_row.status, "pending");

        // Missing request → 404.
        let (status, _) = http!(post, server, t, &format!("{base}/999999/approve"), json!({}));
        assert_eq!(status, 404);
    })
    .await;
}

#[tokio::test]
async fn reject_records_reason_and_device_may_reapply() {
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        seed_user(&ctx, TEACHER, "t326-teacher", "teacher").await;
        let t = mint(TEACHER, "teacher");
        let (class_id, code) = create_class!(server, t, "T326 Reject Room");
        let base = format!("/api/v1/management/classes/{class_id}/join-requests");
        let device = dev(301);

        let r = join_submit(&server, &code, "Roni Tal", Some("ID-200"), "203.0.113.31", Some(&device)).await;
        assert_eq!(r.status, 200);
        let rid = rid_of(&r.body);

        let (status, text) = http!(
            post,
            server,
            t,
            &format!("{base}/{rid}/reject"),
            json!({ "reason": "  Not in my class  " })
        );
        assert_eq!(status, 200, "reject failed: {text}");
        let rejected = json_body(&text);
        assert_eq!(rejected["status"], "rejected");
        assert_eq!(rejected["request_id"], rid);

        let (status, body) = join_status(&server, &code, Some(&device)).await;
        assert_eq!(status, 200);
        assert_eq!(body["status"], "rejected");
        assert_eq!(body["reason"], "Not in my class");

        let (status, text) = http!(
            get,
            server,
            t,
            &format!("{base}?status=rejected")
        );
        assert_eq!(status, 200, "list rejected failed: {text}");
        let list = json_body(&text);
        let row = find_req(&list, rid);
        assert_eq!(row["status"], "rejected");
        assert_eq!(row["metadata"]["source"], "waiting_room");
        assert_eq!(row["metadata"]["reason"], "Not in my class");

        // Already decided: cannot reject or approve again.
        let (status, text) = http!(post, server, t, &format!("{base}/{rid}/reject"), json!({}));
        assert_eq!(status, 409, "double reject: {text}");
        assert!(text.contains("already rejected"), "unexpected error: {text}");
        let (status, text) = http!(post, server, t, &format!("{base}/{rid}/approve"), json!({}));
        assert_eq!(status, 409, "approve after reject: {text}");
        assert!(text.contains("already rejected"), "unexpected error: {text}");

        // The same device may apply again: a fresh pending request.
        let r2 = join_submit(&server, &code, "Roni Tal", Some("ID-201"), "203.0.113.31", Some(&device)).await;
        assert_eq!(r2.status, 200, "re-apply failed: {:?}", r2.body);
        assert_eq!(r2.body["status"], "pending");
        let rid2 = rid_of(&r2.body);
        assert_ne!(rid2, rid);

        // Blank reason is stored as no reason; status reports "".
        let (status, text) = http!(
            post,
            server,
            t,
            &format!("{base}/{rid2}/reject"),
            json!({ "reason": "   " })
        );
        assert_eq!(status, 200, "blank-reason reject failed: {text}");
        let (status, body) = join_status(&server, &code, Some(&device)).await;
        assert_eq!(status, 200);
        assert_eq!(body["status"], "rejected");
        assert_eq!(body["reason"], "");
    })
    .await;
}

#[tokio::test]
async fn merge_enrolls_existing_student_without_creating_account() {
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        seed_user(&ctx, TEACHER, "t326-teacher", "teacher").await;
        seed_user(&ctx, 440, "t326-existing", "student").await;
        let t = mint(TEACHER, "teacher");
        let (class_id, code) = create_class!(server, t, "T326 Merge Room");
        let base = format!("/api/v1/management/classes/{class_id}/join-requests");
        let users_before = backend::models::entities::user::Entity::find()
            .count(&ctx.db)
            .await
            .expect("user count");

        let d401 = dev(401);
        let r1 = join_submit(&server, &code, "Existing Kid", Some("ID-300"), "203.0.113.41", Some(&d401)).await;
        let r2 = join_submit(&server, &code, "Existing Kid Again", Some("ID-301"), "203.0.113.42", Some(&dev(402))).await;
        let r3 = join_submit(&server, &code, "Third Kid", Some("ID-302"), "203.0.113.43", Some(&dev(403))).await;
        assert_eq!(r1.status, 200);
        assert_eq!(r2.status, 200);
        assert_eq!(r3.status, 200);
        let (id1, id2, id3) = (rid_of(&r1.body), rid_of(&r2.body), rid_of(&r3.body));

        // Merge by username.
        let (status, text) = http!(
            post,
            server,
            t,
            &format!("{base}/{id1}/merge"),
            json!({ "student_id": "t326-existing" })
        );
        assert_eq!(status, 200, "merge failed: {text}");
        let merged = json_body(&text);
        assert_eq!(merged["status"], "merged");
        assert_eq!(merged["request_id"], id1);
        assert_eq!(merged["student_id"], "440");
        assert_eq!(merged["user_id"], "440");
        assert_eq!(merged["display_name"], "t326-existing display");
        assert_eq!(merged["login"], "t326-existing");

        let users_after = backend::models::entities::user::Entity::find()
            .count(&ctx.db)
            .await
            .expect("user count");
        assert_eq!(users_before, users_after, "merge must not create a user");

        let enrollments = backend::models::entities::class_enrollment::Entity::find()
            .filter(backend::models::entities::class_enrollment::Column::ClassId.eq(&class_id))
            .filter(backend::models::entities::class_enrollment::Column::StudentId.eq("440"))
            .all(&ctx.db)
            .await
            .expect("enrollment lookup");
        assert_eq!(enrollments.len(), 1);
        assert!(enrollments[0].active);
        assert_eq!(enrollments[0].display_name.as_deref(), Some("t326-existing display"));
        let meta: Value = serde_json::from_str(
            enrollments[0].metadata_json.as_deref().expect("enrollment metadata"),
        )
        .expect("metadata json");
        assert_eq!(meta["source"], "join_merge");
        assert_eq!(meta["identifier"], "ID-300");
        assert_eq!(meta["proposed_name"], "Existing Kid");

        // Merge by numeric id: already enrolled → keeps its display name and
        // does not add a second enrollment.
        let (status, text) = http!(
            post,
            server,
            t,
            &format!("{base}/{id2}/merge"),
            json!({ "student_id": "440" })
        );
        assert_eq!(status, 200, "second merge failed: {text}");
        let merged2 = json_body(&text);
        assert_eq!(merged2["status"], "merged");
        assert_eq!(merged2["display_name"], "t326-existing display");
        let enrollments = backend::models::entities::class_enrollment::Entity::find()
            .filter(backend::models::entities::class_enrollment::Column::ClassId.eq(&class_id))
            .filter(backend::models::entities::class_enrollment::Column::StudentId.eq("440"))
            .all(&ctx.db)
            .await
            .expect("enrollment lookup");
        assert_eq!(enrollments.len(), 1);

        // Errors: empty key, unknown student, already-merged request.
        let (status, text) = http!(
            post,
            server,
            t,
            &format!("{base}/{id3}/merge"),
            json!({ "student_id": "   " })
        );
        assert_eq!(status, 400, "empty student_id: {text}");
        assert!(text.contains("student_id must not be empty"), "unexpected error: {text}");

        let (status, _) = http!(
            post,
            server,
            t,
            &format!("{base}/{id3}/merge"),
            json!({ "student_id": "nobody-here" })
        );
        assert_eq!(status, 404);

        let (status, text) = http!(
            post,
            server,
            t,
            &format!("{base}/{id1}/merge"),
            json!({ "student_id": "440" })
        );
        assert_eq!(status, 409, "merge after merge: {text}");
        assert!(text.contains("already merged"), "unexpected error: {text}");

        // Public status reflects the merge.
        let (status, body) = join_status(&server, &code, Some(&d401)).await;
        assert_eq!(status, 200);
        assert_eq!(body["status"], "merged");
        assert_eq!(body["display_name"], "t326-existing display");
        assert_eq!(body["login"], "t326-existing");
    })
    .await;
}

#[tokio::test]
async fn bulk_approve_and_reject_with_per_item_errors() {
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        seed_user(&ctx, TEACHER, "t326-teacher", "teacher").await;
        let t = mint(TEACHER, "teacher");
        let (class_id, code) = create_class!(server, t, "T326 Bulk Room");
        let base = format!("/api/v1/management/classes/{class_id}/join-requests");

        let r1 = join_submit(&server, &code, "Kid One", Some("ID-401"), "203.0.113.51", Some(&dev(501))).await;
        let r2 = join_submit(&server, &code, "Kid Two", Some("ID-402"), "203.0.113.52", Some(&dev(502))).await;
        let r3 = join_submit(&server, &code, "Kid Three", Some("ID-403"), "203.0.113.53", Some(&dev(503))).await;
        for r in [&r1, &r2, &r3] {
            assert_eq!(r.status, 200);
        }
        let (id1, id2, id3) = (rid_of(&r1.body), rid_of(&r2.body), rid_of(&r3.body));

        let (status, text) = http!(
            post,
            server,
            t,
            &format!("{base}/bulk"),
            json!({ "ids": [id1, 999999, id2], "action": "approve" })
        );
        assert_eq!(status, 200, "bulk approve failed: {text}");
        let out = json_body(&text);
        assert_eq!(out["action"], "approve");
        assert_eq!(out["succeeded"], 2);
        assert_eq!(out["failed"], 1);
        let results = out["results"].as_array().expect("results array");
        assert_eq!(results.len(), 3);
        assert_eq!(results[0]["id"], id1);
        assert_eq!(results[0]["ok"], true);
        assert_eq!(results[0]["status"], "approved");
        assert!(results[0]["login"].as_str().expect("login").starts_with("stu-"));
        assert_eq!(results[0]["activation_code"].as_str().expect("code").chars().count(), 9);
        assert_eq!(results[1]["id"], 999999);
        assert_eq!(results[1]["ok"], false);
        assert_eq!(results[1]["error"], "not found");
        assert_eq!(results[2]["id"], id2);
        assert_eq!(results[2]["ok"], true);

        // Already-decided id fails on its own without aborting the batch.
        let (status, text) = http!(
            post,
            server,
            t,
            &format!("{base}/bulk"),
            json!({ "ids": [id1, id3], "action": "approve" })
        );
        assert_eq!(status, 200, "second bulk approve failed: {text}");
        let out = json_body(&text);
        assert_eq!(out["succeeded"], 1);
        assert_eq!(out["failed"], 1);
        let results = out["results"].as_array().expect("results array");
        assert_eq!(results[0]["id"], id1);
        assert_eq!(results[0]["ok"], false);
        assert_eq!(results[0]["error"], "not pending (status: approved)");
        assert_eq!(results[1]["ok"], true);

        // Bulk reject with a duplicated id: the repeat is skipped.
        let r4 = join_submit(&server, &code, "Kid Four", Some("ID-404"), "203.0.113.54", Some(&dev(504))).await;
        assert_eq!(r4.status, 200);
        let id4 = rid_of(&r4.body);
        let (status, text) = http!(
            post,
            server,
            t,
            &format!("{base}/bulk"),
            json!({ "ids": [id4, id4], "action": "reject", "reason": "not enrolled" })
        );
        assert_eq!(status, 200, "bulk reject failed: {text}");
        let out = json_body(&text);
        assert_eq!(out["action"], "reject");
        assert_eq!(out["succeeded"], 1);
        assert_eq!(out["failed"], 0);
        let results = out["results"].as_array().expect("results array");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["status"], "rejected");
        assert_eq!(results[0]["request_id"], id4);

        // Validation.
        let (status, text) = http!(
            post,
            server,
            t,
            &format!("{base}/bulk"),
            json!({ "ids": [id4], "action": "delete" })
        );
        assert_eq!(status, 400);
        assert!(text.contains("action must be `approve` or `reject`"), "unexpected error: {text}");

        let (status, text) = http!(
            post,
            server,
            t,
            &format!("{base}/bulk"),
            json!({ "ids": [], "action": "approve" })
        );
        assert_eq!(status, 400);
        assert!(text.contains("ids must not be empty"), "unexpected error: {text}");

        let many: Vec<i32> = (1..=501).collect();
        let (status, text) = http!(
            post,
            server,
            t,
            &format!("{base}/bulk"),
            json!({ "ids": many, "action": "approve" })
        );
        assert_eq!(status, 400);
        assert!(text.contains("too many ids in one bulk call (500 max)"), "unexpected error: {text}");
    })
    .await;
}

#[tokio::test]
async fn roster_csv_lists_active_approved_only_with_formula_guard() {
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        seed_user(&ctx, TEACHER, "t326-teacher", "teacher").await;
        let t = mint(TEACHER, "teacher");
        let (class_id, code) = create_class!(server, t, "T326 Roster Room");
        let base = format!("/api/v1/management/classes/{class_id}/join-requests");

        let r1 = join_submit(&server, &code, "=SUM(A1:A2)", Some("S-1"), "203.0.113.61", Some(&dev(601))).await;
        let r2 = join_submit(&server, &code, "Levi, Dana", Some("S-2"), "203.0.113.62", Some(&dev(602))).await;
        let r3 = join_submit(&server, &code, "Pending Kid", Some("S-3"), "203.0.113.63", Some(&dev(603))).await;
        let r4 = join_submit(&server, &code, "Rejected Kid", Some("S-4"), "203.0.113.64", Some(&dev(604))).await;
        for r in [&r1, &r2, &r3, &r4] {
            assert_eq!(r.status, 200);
        }
        let (id1, id2, id4) = (rid_of(&r1.body), rid_of(&r2.body), rid_of(&r4.body));

        let (status, text) = http!(post, server, t, &format!("{base}/{id1}/approve"), json!({}));
        assert_eq!(status, 200, "approve 1 failed: {text}");
        let login1 = json_body(&text)["login"].as_str().expect("login1").to_string();
        let (status, text) = http!(post, server, t, &format!("{base}/{id2}/approve"), json!({}));
        assert_eq!(status, 200, "approve 2 failed: {text}");
        let login2 = json_body(&text)["login"].as_str().expect("login2").to_string();
        let (status, text) = http!(post, server, t, &format!("{base}/{id4}/reject"), json!({}));
        assert_eq!(status, 200, "reject failed: {text}");

        let resp = server
            .get(&format!("/api/v1/management/classes/{class_id}/roster.csv"))
            .add_header("Authorization", format!("Bearer {t}"))
            .await;
        let status = resp.status_code().as_u16();
        let content_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let disposition = resp
            .headers()
            .get("content-disposition")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let text = resp.text();
        assert_eq!(status, 200, "roster failed: {text}");
        assert!(content_type.contains("text/csv"), "content-type: {content_type}");
        assert!(disposition.contains("attachment"), "disposition: {disposition}");
        assert!(disposition.contains("roster-"), "disposition: {disposition}");

        let lines: Vec<&str> = text.lines().filter(|l| !l.is_empty()).collect();
        assert_eq!(lines[0], "display_name,login,school_id,enrolled_at", "header: {text}");
        assert_eq!(lines.len(), 3, "header + 2 active enrollments: {text}");
        assert!(text.contains("'=SUM(A1:A2)"), "formula guard missing: {text}");
        assert!(text.contains("\"Levi, Dana\""), "comma quoting missing: {text}");
        assert!(text.contains("S-1"), "school id 1 missing: {text}");
        assert!(text.contains("S-2"), "school id 2 missing: {text}");
        assert!(text.contains(&login1), "login1 missing: {text}");
        assert!(text.contains(&login2), "login2 missing: {text}");
        assert!(!text.contains("Pending Kid"), "pending must be excluded: {text}");
        assert!(!text.contains("Rejected Kid"), "rejected must be excluded: {text}");
    })
    .await;
}

#[tokio::test]
async fn public_join_routes_never_403_and_join_page_renders() {
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        seed_user(&ctx, TEACHER, "t326-teacher", "teacher").await;
        let t = mint(TEACHER, "teacher");
        let (class_id, code) = create_class!(server, t, "T326 Join Page Room");

        // Lowercased class code is normalized.
        let r = join_submit(&server, &code.to_lowercase(), "Page Kid", None, "203.0.113.71", None).await;
        assert_eq!(r.status, 200, "unauth submit must be allowed: {:?}", r.body);
        assert_eq!(r.body["status"], "pending");

        let (status, body) = join_status(&server, &code, None).await;
        assert_eq!(status, 200, "unauth status must be allowed: {body}");

        let r = join_submit(&server, &code, "", None, "203.0.113.71", None).await;
        assert_eq!(r.status, 400);
        assert_eq!(r.body["error"], "Please type the name your teacher should use.");

        let long_name = "n".repeat(81);
        let r = join_submit(&server, &code, &long_name, None, "203.0.113.71", None).await;
        assert_eq!(r.status, 400);
        assert_eq!(r.body["error"], "That name is too long (80 characters max).");

        let long_id = "i".repeat(81);
        let r = join_submit(&server, &code, "Valid Kid", Some(&long_id), "203.0.113.71", None).await;
        assert_eq!(r.status, 400);
        assert_eq!(r.body["error"], "That ID is too long (80 characters max).");

        let r = join_submit(&server, &code, "Valid Kid", None, "203.0.113.71", None).await;
        assert_eq!(r.status, 200, "valid submit: {:?}", r.body);

        // Join page HTML.
        let resp = server.get(&format!("/join/{code}")).await;
        let status = resp.status_code().as_u16();
        let ctype = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let html = resp.text();
        assert_eq!(status, 200, "join page: {html}");
        assert!(ctype.contains("text/html"), "content-type: {ctype}");
        assert!(html.contains("Join T326 Join Page Room"), "class name in page");
        assert!(html.contains("id=\"join-app\""), "join-app mount");
        assert!(html.contains(&format!("data-code=\"{code}\"")), "data-code");
        assert!(html.contains("data-mode=\"approval\""), "data-mode");
        assert!(html.contains("data-require-identifier=\"false\""), "data-require-identifier");

        // Unknown code → HTML 404 page (never a 403).
        let resp = server.get("/join/ZZZZZZ").await;
        let status = resp.status_code().as_u16();
        let html = resp.text();
        assert_eq!(status, 404, "unknown join page: {html}");
        assert!(html.contains("Join link not found"), "404 page text");

        // Script asset.
        let resp = server.get("/join/join.js").await;
        let status = resp.status_code().as_u16();
        let ctype = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let js = resp.text();
        assert_eq!(status, 200, "join.js: {js}");
        assert!(ctype.contains("javascript"), "content-type: {ctype}");
        assert!(!js.is_empty());

        let _ = class_id;
    })
    .await;
}

#[tokio::test]
async fn rate_limit_and_pending_cap_enforced() {
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        seed_user(&ctx, TEACHER, "t326-teacher", "teacher").await;
        let t = mint(TEACHER, "teacher");
        let (class_id, code) = create_class!(server, t, "T326 Limit Room");
        let device = dev(700);
        let ip = "198.51.100.7";

        for i in 0..10 {
            let r = join_submit(&server, &code, "Limit Kid", Some("ID-700"), ip, Some(&device)).await;
            assert_eq!(r.status, 200, "submit {i} should be allowed: {:?}", r.body);
        }
        let blocked = join_submit(&server, &code, "Limit Kid", Some("ID-700"), ip, Some(&device)).await;
        assert_eq!(blocked.status, 429, "11th submit should be throttled: {:?}", blocked.body);
        assert_eq!(blocked.body["error"], "too many attempts, try again later");
        let retry: u64 = blocked.body["retry_after"].as_u64().expect("retry_after number");
        assert!(retry > 0, "retry_after: {retry}");
        let header_retry: u64 = blocked
            .retry_after
            .as_deref()
            .expect("Retry-After header")
            .parse()
            .expect("Retry-After numeric");
        assert!(header_retry > 0);

        // The throttle is keyed by client IP, not global.
        let other = join_submit(&server, &code, "Other Ip Kid", None, "198.51.100.8", None).await;
        assert_eq!(other.status, 200, "other IP should pass: {:?}", other.body);

        // Pending cap (200): a second class filled to the cap refuses new
        // requests with a distinct 429.
        let (class2, code2) = create_class!(server, t, "T326 Cap Room");
        let now = chrono::Utc::now().timestamp();
        for i in 0..200u32 {
            let row = backend::models::entities::class_join_request::ActiveModel {
                class_id: Set(class2.clone()),
                proposed_name: Set(format!("Cap Kid {i}")),
                normalized_name: Set(format!("cap kid {i}")),
                identifier: Set(None),
                device_token: Set(Some(dev(10_000 + i))),
                status: Set("pending".to_string()),
                created_at: Set(now),
                ..Default::default()
            };
            row.insert(&ctx.db)
                .await
                .expect("inserting a pending cap row must succeed");
        }
        assert_eq!(join_row_count(&ctx, &class2).await, 200);

        let full = join_submit(&server, &code2, "Overflow Kid", None, "198.51.100.9", None).await;
        assert_eq!(full.status, 429, "cap submit: {:?}", full.body);
        assert_eq!(
            full.body["error"],
            "This class's waiting room is full. Ask your teacher to clear pending requests and try again."
        );
        assert_eq!(full.retry_after.as_deref(), Some("60"));
        assert_eq!(join_row_count(&ctx, &class2).await, 200, "no row past the cap");

        let _ = class_id;
    })
    .await;
}

#[tokio::test]
async fn settings_and_rotate_join_code() {
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        seed_user(&ctx, TEACHER, "t326-teacher", "teacher").await;
        let t = mint(TEACHER, "teacher");
        let (class_id, old_code) = create_class!(server, t, "T326 Rotate Room");
        assert_eq!(old_code.len(), 6, "default class code shape: {old_code}");

        let (status, text) = http!(
            patch,
            server,
            t,
            &format!("/api/v1/management/classes/{class_id}/join-settings"),
            json!({ "join_mode": " Open " })
        );
        assert_eq!(status, 200, "patch mode failed: {text}");
        assert_eq!(json_body(&text)["join_mode"], "open");

        let (status, text) = http!(
            patch,
            server,
            t,
            &format!("/api/v1/management/classes/{class_id}/join-settings"),
            json!({ "join_mode": "approval", "require_identifier": true })
        );
        assert_eq!(status, 200, "patch both failed: {text}");
        let patched = json_body(&text);
        assert_eq!(patched["id"], class_id.as_str());
        assert_eq!(patched["name"], "T326 Rotate Room");
        assert_eq!(patched["class_code"], old_code.as_str());
        assert_eq!(patched["join_mode"], "approval");
        assert_eq!(patched["require_identifier"], true);

        let (status, text) = http!(
            post,
            server,
            t,
            &format!("/api/v1/management/classes/{class_id}/join-code/rotate"),
            json!({})
        );
        assert_eq!(status, 200, "rotate failed: {text}");
        let rotated = json_body(&text);
        let new_code = rotated["class_code"].as_str().expect("new code").to_string();
        assert_ne!(new_code, old_code, "rotated code must differ");
        assert_eq!(rotated["previous_code"], old_code.as_str());
        assert_eq!(rotated["id"], class_id.as_str());

        // The old code stops working everywhere.
        let r = join_submit(&server, &old_code, "Old Code Kid", Some("ID-800"), "203.0.113.81", None).await;
        assert_eq!(r.status, 404, "old code submit: {:?}", r.body);
        let resp = server.get(&format!("/join/{old_code}")).await;
        assert_eq!(resp.status_code().as_u16(), 404, "old code page");
        let (status, _) = join_status(&server, &old_code, None).await;
        assert_eq!(status, 404);

        // The new code works.
        let r = join_submit(&server, &new_code, "New Code Kid", Some("ID-801"), "203.0.113.82", None).await;
        assert_eq!(r.status, 200, "new code submit: {:?}", r.body);
        assert_eq!(r.body["status"], "pending");

        // Rotating again yields yet another code.
        let (status, text) = http!(
            post,
            server,
            t,
            &format!("/api/v1/management/classes/{class_id}/join-code/rotate"),
            json!({})
        );
        assert_eq!(status, 200, "second rotate failed: {text}");
        let rotated2 = json_body(&text);
        let third = rotated2["class_code"].as_str().expect("third code").to_string();
        assert_ne!(third, new_code);
        assert_ne!(third, old_code);
        assert_eq!(rotated2["previous_code"], new_code.as_str());
    })
    .await;
}

#[tokio::test]
async fn same_device_pending_resubmit_updates_row_in_place() {
    testing::request::request::<backend::App, _, _>(|server, ctx| async move {
        seed_user(&ctx, TEACHER, "t326-teacher", "teacher").await;
        let t = mint(TEACHER, "teacher");
        let (class_id, code) = create_class!(server, t, "T326 Resubmit Room");
        let device = dev(901);
        let ip = "203.0.113.91";

        let r1 = join_submit(&server, &code, "First Name", Some("A-1"), ip, Some(&device)).await;
        assert_eq!(r1.status, 200, "first submit: {:?}", r1.body);
        assert_eq!(r1.body["status"], "pending");
        let rid = rid_of(&r1.body);

        let r2 = join_submit(&server, &code, "Second  Name", Some("A-2"), ip, Some(&device)).await;
        assert_eq!(r2.status, 200, "second submit: {:?}", r2.body);
        assert_eq!(r2.body["status"], "pending");
        assert_eq!(rid_of(&r2.body), rid, "same pending row must be reused");
        assert_eq!(join_row_count(&ctx, &class_id).await, 1, "no duplicate row");

        let row = backend::models::entities::class_join_request::Entity::find_by_id(rid)
            .one(&ctx.db)
            .await
            .expect("request lookup")
            .expect("request row");
        assert_eq!(row.proposed_name, "Second Name");
        assert_eq!(row.normalized_name, "second name");
        assert_eq!(row.identifier.as_deref(), Some("A-2"));
        assert_eq!(row.status, "pending");
        assert_eq!(row.device_token.as_deref(), Some(device.as_str()));

        // Public status shows the updated proposed name.
        let (status, body) = join_status(&server, &code, Some(&device)).await;
        assert_eq!(status, 200);
        assert_eq!(body["status"], "pending");
        assert_eq!(body["request_id"], rid);
        assert_eq!(body["proposed_name"], "Second Name");
    })
    .await;
}
