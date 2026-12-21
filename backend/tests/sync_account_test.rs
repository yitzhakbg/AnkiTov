//! T-327 — sync accounts for the self-hosted Anki sync server.
//!
//! Pins the credential contract the `ankitov-sync` unit relies on:
//! stable `s<id>` usernames, generated passwords stored only as PHC hashes,
//! hkeys that match upstream's derivation, and a users file that is a pure,
//! idempotent function of the `sync_accounts` table.
//!
//! Plan: `specs/plans/2026-12-21-classic-deck-sync.md` (Task 1).
//! Run with: `cargo nextest run -p backend --profile ci --test sync_account_test`
//! (nextest runs each test in its own process, so the per-test
//! `ANKITOV_SYNC_USER_FILE` override cannot leak between tests).

use backend::models::entities::{sync_account, user};
use backend::services::sync_user;
use loco_rs::testing;
use pbkdf2::password_hash::{PasswordHash, PasswordVerifier};
use pbkdf2::Pbkdf2;
use sea_orm::{ActiveModelTrait, EntityTrait, Set};

async fn seed_student(ctx: &loco_rs::app::AppContext, id: i64, full_name: &str) {
    let now = chrono::Utc::now().timestamp();
    user::Entity::insert(user::ActiveModel {
        id: Set(id),
        username: Set(format!("stu{id}")),
        email: Set(format!("stu{id}@test.edu")),
        full_name: Set(Some(full_name.to_string())),
        role: Set("student".to_string()),
        kiosk_level: Set(0),
        token_version: Set(0),
        is_active: Set(true),
        subsection_id: Set(None),
        password_hash: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
    })
    .exec(&ctx.db)
    .await
    .expect("seeding a T-327 student must succeed");
}

fn users_file() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sync").join("sync-users.env");
    std::env::set_var("ANKITOV_SYNC_USER_FILE", &path);
    (dir, path)
}

#[tokio::test]
async fn ensure_is_idempotent() {
    let (_dir, path) = users_file();
    testing::request::request::<backend::App, _, _>(|_server, ctx| async move {
        seed_student(&ctx, 7, "Alice Smith").await;
        let a = sync_user::ensure_account(&ctx.db, 7).await.unwrap();
        let bytes1 = std::fs::read(&path).unwrap();
        let b = sync_user::ensure_account(&ctx.db, 7).await.unwrap();
        let bytes2 = std::fs::read(&path).unwrap();

        assert_eq!(a, b, "second ensure must not rotate");
        assert_eq!(a.username, "s7");
        assert_eq!(a.revealed_at, None, "an ensured password was never shown");
        assert_eq!(bytes1, bytes2);
        assert_eq!(
            String::from_utf8(bytes1).unwrap(),
            format!("s7:{}\n", a.password_phc)
        );
        assert_eq!(a.hkey, sync_user::derive_hkey("s7", &a.password_phc));
    })
    .await;
}

#[tokio::test]
async fn unchanged_file_is_not_rewritten() {
    let (_dir, path) = users_file();
    testing::request::request::<backend::App, _, _>(|_server, ctx| async move {
        seed_student(&ctx, 7, "Alice Smith").await;
        sync_user::ensure_account(&ctx.db, 7).await.unwrap();
        let before = std::fs::metadata(&path).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        sync_user::ensure_account(&ctx.db, 7).await.unwrap();
        let after = std::fs::metadata(&path).unwrap();
        // A rewrite renames a fresh temp file over the path: new inode.
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(before.ino(), after.ino(), "no rewrite → no server restart");
        }
        assert_eq!(before.modified().unwrap(), after.modified().unwrap());
    })
    .await;
}

#[tokio::test]
async fn rotate_returns_working_password_and_changes_hkey() {
    let (_dir, path) = users_file();
    testing::request::request::<backend::App, _, _>(|_server, ctx| async move {
        seed_student(&ctx, 7, "Alice Smith").await;
        let before = sync_user::ensure_account(&ctx.db, 7).await.unwrap();
        let (after, password) = sync_user::rotate_password(&ctx.db, 7).await.unwrap();

        assert_eq!(after.username, before.username);
        assert_ne!(after.hkey, before.hkey);
        assert_ne!(after.password_phc, before.password_phc);
        assert!(after.revealed_at.is_some());
        let phc = PasswordHash::new(&after.password_phc).unwrap();
        assert!(Pbkdf2.verify_password(password.as_bytes(), &phc).is_ok());

        let file = std::fs::read_to_string(&path).unwrap();
        assert_eq!(file, format!("s7:{}\n", after.password_phc));
        assert!(
            !file.contains(&password),
            "plaintext must never reach the file"
        );
    })
    .await;
}

#[tokio::test]
async fn rename_keeps_username_and_hkey() {
    let (_dir, _path) = users_file();
    testing::request::request::<backend::App, _, _>(|_server, ctx| async move {
        seed_student(&ctx, 9, "Alice Smith").await;
        let a = sync_user::ensure_account(&ctx.db, 9).await.unwrap();

        let u = user::Entity::find_by_id(9)
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap();
        let mut active: user::ActiveModel = u.into();
        active.full_name = Set(Some("אליס סמית".to_string()));
        active.update(&ctx.db).await.unwrap();

        let b = sync_user::ensure_account(&ctx.db, 9).await.unwrap();
        assert_eq!(b.username, "s9");
        assert_eq!(a.hkey, b.hkey);
    })
    .await;
}

#[tokio::test]
async fn file_lists_every_account_sorted_and_0600() {
    let (_dir, path) = users_file();
    testing::request::request::<backend::App, _, _>(|_server, ctx| async move {
        for (id, name) in [(12, "C"), (3, "A"), (8, "B")] {
            seed_student(&ctx, id, name).await;
            sync_user::ensure_account(&ctx.db, id).await.unwrap();
        }
        let rows = sync_account::Entity::find().all(&ctx.db).await.unwrap();
        assert_eq!(rows.len(), 3);
        let names: Vec<String> = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(|l| l.split(':').next().unwrap().to_string())
            .collect();
        assert_eq!(names, ["s3", "s8", "s12"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    })
    .await;
}
