//! Shared fixture for tests that mint JWTs by hand.
//!
//! Before T-251 the auth middleware trusted the `role` claim straight out of
//! the (signature-verified) token and never touched the database, so a test
//! could mint a token for an arbitrary subject id and hit the management
//! surface. T-251 makes the middleware load the `users` row for the token's
//! subject and read the role from that row, rejecting tokens whose subject has
//! no row (401), whose `tv` claim no longer matches the row, or whose account
//! is deactivated.
//!
//! These helpers keep the hand-minted-token style of the older test suites
//! working by inserting the `users` row that the token refers to. They are
//! deliberately idempotent: a test that seeds its own row keeps it.
//!
//! Usage:
//!
//! ```rust,ignore
//! mod auth_seed;
//!
//! auth_seed::seed(&ctx, 999, "teacher-morris@example.edu", "teacher").await;
//! ```

#![allow(dead_code)]

use loco_rs::app::AppContext;
use sea_orm::{ActiveModelTrait, ActiveValue, ColumnTrait, EntityTrait, QueryFilter};

/// Insert a `users` row for `id` unless one already exists.
///
/// The row is created with `token_version = 0` (matching the `tv` claim that
/// the test token helpers mint) and `is_active = true`. `username` is derived
/// from the id so that it can never collide with a fixture-managed username.
pub async fn seed(ctx: &AppContext, id: i64, email: &str, role: &str) {
    use backend::models::entities::user;

    match user::Entity::find_by_id(id).one(&ctx.db).await {
        Ok(Some(_)) => return,
        Ok(None) => {}
        Err(e) => panic!("auth_seed: looking up user {id} failed: {e}"),
    }

    // `users.email` is UNIQUE, but the legacy suites mint several tokens that
    // share one email string (e.g. ten teacher ids all claiming
    // `t@example.edu`). Only one row can own that literal address, so later
    // ids get a deterministic per-id address instead. No test asserts on the
    // email of a hand-minted-token subject.
    let email = match user::Entity::find()
        .filter(user::Column::Email.eq(email.to_string()))
        .one(&ctx.db)
        .await
    {
        Ok(Some(_)) => derived_email(id, email),
        Ok(None) => email.to_string(),
        Err(e) => panic!("auth_seed: looking up email {email} failed: {e}"),
    };

    let now = chrono::Utc::now().timestamp();
    let model = user::ActiveModel {
        id: ActiveValue::Set(id),
        username: ActiveValue::Set(format!("seed{id}")),
        email: ActiveValue::Set(email.clone()),
        full_name: ActiveValue::Set(None),
        role: ActiveValue::Set(role.to_string()),
        subsection_id: ActiveValue::Set(None),
        password_hash: ActiveValue::Set(None),
        kiosk_level: ActiveValue::Set(0),
        token_version: ActiveValue::Set(0),
        is_active: ActiveValue::Set(true),
        google_sub: ActiveValue::Set(None),
        created_at: ActiveValue::Set(now),
        updated_at: ActiveValue::Set(now),
    };
    if let Err(e) = model.insert(&ctx.db).await {
        panic!("auth_seed: inserting user {id} ({email}, {role}) failed: {e}");
    }
}

/// Turn `t@example.edu` + id 883 into `t.seed883@example.edu`.
fn derived_email(id: i64, email: &str) -> String {
    match email.split_once('@') {
        Some((local, domain)) => format!("{local}.seed{id}@{domain}"),
        None => format!("{email}.seed{id}"),
    }
}

/// Insert several `(id, email, role)` rows. Convenience wrapper over [`seed`].
pub async fn seed_all(ctx: &AppContext, rows: &[(i64, &str, &str)]) {
    for (id, email, role) in rows {
        seed(ctx, *id, email, role).await;
    }
}
