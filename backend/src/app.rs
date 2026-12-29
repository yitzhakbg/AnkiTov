use std::path::Path;

use async_trait::async_trait;
use axum::Router as AxumRouter;
use chrono::Utc;
use loco_rs::{
    app::{AppContext, Hooks},
    boot::{create_app, BootResult, StartMode},
    config::Config,
    controller::AppRoutes,
    environment::Environment,
    prelude::*,
    task::Tasks,
};
use sea_orm::{ActiveModelTrait, Set};
use tower_http::cors::{Any, CorsLayer};

use crate::controllers;
use crate::migrations::Migrator;
use crate::models::entities::user;
use crate::services::auth as auth_svc;

/// The central application configuration for the AnkiTov system.
pub struct App;

/// Startup boot guard for the JWT signing secret.
///
/// AnkiTov issues self-contained JWTs for every authenticated request. If the
/// hard-coded development secret is used in **production**, anyone who knows
/// it can mint valid tokens for *any* role (including `admin`) and read or
/// write every multi-tenant record — effectively a full authentication
/// bypass. This guard makes that failure mode loud:
///
/// * **Production** (or anything not `test`/`development`) with the default
///   secret → hard `Err`; the process refuses to boot.
/// * **Development / test** with the default secret → `warn!` once (so local
///   `loco start` and the test harness keep working without env setup) but the
///   insecure default is visible in the log.
///
/// Call this at the very start of [`App::boot`] *before* `create_app` so a
/// misconfigured production build never serves a single request.
fn enforce_jwt_secret(environment: &Environment) -> Result<()> {
    if !auth_svc::is_default_secret() {
        // A real secret is configured — nothing to enforce.
        return Ok(());
    }

    match environment {
        Environment::Production => {
            let msg = "ANKITOV_JWT_SECRET is not set (or is the hard-coded dev default). \
                       Refusing to boot in production — export a strong random secret, \
                       e.g.: openssl rand -hex 32";
            tracing::error!(
                "JWT boot guard: production refuses the insecure default secret. {msg}"
            );
            Err(loco_rs::Error::Message(msg.to_string()))
        }
        Environment::Development | Environment::Test => {
            tracing::warn!(
                "ANKITOV_JWT_SECRET is the insecure development default. Set a real \
                 secret in production (e.g. `openssl rand -hex 32`). Continuing in \
                 `{}` mode.",
                environment.to_string()
            );
            Ok(())
        }
        // Any other (custom / Any) environment is treated like production.
        _ => Err(loco_rs::Error::Message(
            "JWT boot guard: non-production environment detected with the default \
             ANKITOV_JWT_SECRET; refusing to start. Export a real secret."
                .into(),
        )),
    }
}

#[async_trait]
impl Hooks for App {
    fn app_name() -> &'static str {
        "AnkiTov"
    }

    fn app_version() -> String {
        env!("CARGO_PKG_VERSION").to_string()
    }

    // loco-rs 1.4: the config is loaded (via `Hooks::load_config`) before
    // `boot` and passed in; `create_app` takes it as a third argument.
    async fn boot(
        mode: StartMode,
        environment: &Environment,
        config: Config,
    ) -> Result<BootResult> {
        enforce_jwt_secret(environment)?;
        create_app::<Self, Migrator>(mode, environment, config).await
    }

    async fn before_run(app_context: &AppContext) -> Result<()> {
        // Operator recovery path: promote users listed in ANKITOV_ADMIN_EMAILS
        // to admin at boot (after migrations, before serving). See
        // services::admin_bootstrap. No-op when the variable is unset.
        crate::services::admin_bootstrap::promote_env_admins(&app_context.db).await?;
        Ok(())
    }

    fn routes(_ctx: &AppContext) -> AppRoutes {
        // Register the full `/api/v1` table on the outer router. Loco's
        // `to_router` flattens each controller `Routes` into top-level
        // `Router::route()` calls and applies its default middleware chain
        // (limit_payload, cors, catch_panic, etag, request_id, fallback, …)
        // via `Router::layer` *before* `.with_state`.
        //
        // We deliberately do NOT split management out into a separate
        // `Router::nest`: a nested router does not survive Loco's layer chain
        // (the nested routes stop matching and every request falls through to
        // Loco's 200 "Welcome" fallback, with `require_auth` never consulted).
        //
        // Instead, `after_routes` applies `require_auth_for_management` as a
        // `Router::layer` on this outer router. That middleware enforces JWT
        // *only* for the `/api/v1/management` prefix and passes every other
        // path (health, auth, telemetry, dashboard, …) through untouched —
        // so the public endpoints stay open while management is gated, all
        // inside Loco's proven layer mechanism.
        AppRoutes::empty()
            .prefix("/api/v1")
            .add_route(controllers::health::routes())
            .add_route(controllers::auth::routes())
            // Google OAuth2 sign-in (T-345): dark until GOOGLE_CLIENT_ID +
            // GOOGLE_CLIENT_SECRET are set (endpoints 404 otherwise).
            .add_route(controllers::google_auth::routes())
            // First-run setup wizard (public by design — see setup.rs; the
            // management auth layer is path-scoped to /api/v1/management/*).
            .add_route(controllers::setup::routes())
            .add_route(controllers::telemetry::routes())
            .add_route(controllers::seats_stream::routes())
            // Durable seat flow (2026-12-09): the student's own seat entry.
            // JWT-gated by `require_auth_for_seat_actions` below — the
            // management layer's path scope does not cover this prefix.
            .add_route(controllers::seats::routes())
            .add_route(controllers::sync::routes())
            .add_route(controllers::management::decks::routes())
            .add_route(controllers::management::stats::routes())
            .add_route(controllers::management::addons::routes())
            .add_route(controllers::management::students::routes())
            .add_route(controllers::management::sync::routes())
            .add_route(controllers::management::anki_ops::routes())
            .add_route(controllers::management::probe::routes())
            .add_route(controllers::management::jev::routes())
            .add_route(controllers::management::decisions::routes())
            .add_route(controllers::management::tracks::routes())
            .add_route(controllers::management::track_profiles::routes())
            .add_route(controllers::management::capsule_sessions::routes())
            .add_route(controllers::management::classes::routes())
            .add_route(controllers::management::join_requests::routes())
            .add_route(controllers::management::classroom::routes())
            .add_route(controllers::management::seats::routes())
            .add_route(controllers::management::drill_links::routes())
            .add_route(controllers::management::compliance::routes())
            .add_route(controllers::management::profile_assignments::routes())
            .add_route(controllers::management::ask::routes())
            .add_route(controllers::management::producers::routes())
            .add_route(controllers::management::teachers::routes())
            .add_route(controllers::management::settings::routes())
            .add_route(controllers::locale::routes())
            // Class join waiting room (T-326): public submit/status JSON under
            // /api/v1/public/join — outside the JWT-gated /management prefix.
            .add_route(controllers::join::routes())
            // T-327 "Continue on your device": /api/v1/me/sync* — session-gated
            // by `require_auth_for_seat_actions` (self-service paths).
            .add_route(controllers::continue_device::routes())
            // T-346 support chat: /api/v1/support* — session-gated (any active
            // role) by `require_auth_for_seat_actions` (is_support_path).
            .add_route(controllers::support::routes())
    }

    async fn after_routes(router: AxumRouter, ctx: &AppContext) -> Result<AxumRouter> {
        use crate::middleware::auth::require_auth_for_management;
        use crate::middleware::auth::require_auth_for_seat_actions;
        use axum::routing::{get, post};
        use axum::Router;

        // T-327: background seat reaper (idle pre-sync + idle reap). Server
        // modes only — `after_routes` never runs for worker/task modes.
        crate::services::seat_manager::SeatManager::spawn_ticker();

        // CORS: allow the Management Console GUI loaded from file:// or local dev.
        let cors = CorsLayer::new()
            .allow_origin(Any)
            .allow_methods(Any)
            .allow_headers(Any);

        // Re-register the dashboard on the (public) outer router. It was never
        // part of the `/api/v1` table, so it has no auth layer and stays public.
        let dashboard = router
            .route("/", get(controllers::dashboard::imp_console))
            .route("/health", get(controllers::dashboard::health))
            .route("/dashboard", get(controllers::dashboard::imp_console))
            .route("/dashboard/", get(controllers::dashboard::imp_console))
            .route("/imp-console", get(controllers::dashboard::imp_console))
            .route("/dashboard/health", get(controllers::dashboard::health))
            .route("/dashboard/i18n.js", get(controllers::dashboard::i18n_js))
            .route("/dashboard/rtl.css", get(controllers::dashboard::rtl_css))
            .route(
                "/dashboard/locales/en-US.json",
                get(controllers::dashboard::locale_en_us),
            )
            .route(
                "/dashboard/locales/ar.json",
                get(controllers::dashboard::locale_ar),
            )
            .route(
                "/dashboard/locales/he.json",
                get(controllers::dashboard::locale_he),
            )
            .route(
                "/dashboard/locales/fr.json",
                get(controllers::dashboard::locale_fr),
            )
            .route(
                "/dashboard/locales/es.json",
                get(controllers::dashboard::locale_es),
            )
            .route(
                "/dashboard/locales/de.json",
                get(controllers::dashboard::locale_de),
            )
            .route(
                "/dashboard/locales/it.json",
                get(controllers::dashboard::locale_it),
            )
            .route(
                "/dashboard/locales/zh.json",
                get(controllers::dashboard::locale_zh),
            )
            .route(
                "/dashboard/locales/ko.json",
                get(controllers::dashboard::locale_ko),
            )
            .route(
                "/dashboard/locales/ja.json",
                get(controllers::dashboard::locale_ja),
            )
            .route(
                "/dashboard/locales/ru.json",
                get(controllers::dashboard::locale_ru),
            )
            .route(
                "/dashboard/locales/pt.json",
                get(controllers::dashboard::locale_pt),
            )
            .route(
                "/dashboard/locales/hi.json",
                get(controllers::dashboard::locale_hi),
            )
            .route(
                "/dashboard/vendor/popper.min.js",
                get(controllers::dashboard::popper_js),
            )
            .route(
                "/dashboard/vendor/tippy.min.js",
                get(controllers::dashboard::tippy_js),
            )
            .route(
                "/dashboard/vendor/driver.min.js",
                get(controllers::dashboard::driver_js),
            )
            // Prong 8 — public first-login wizard (NOT auth-gated; the token in the
            // path is the credential). Served before the require_auth_for_management layer.
            //
            // The two first-login *API* routes (`first-login-status` + `first-login`) are
            // registered on the `first_login_api` sub-router below, also under the
            // non-gated `/d/` prefix — NOT here, and NOT under `/api/v1/management/*`
            // (that prefix is JWT-gated and the wizard holds no token yet).
            .route(
                "/d/{invite_id}/{token}",
                get(controllers::dashboard::first_login),
            )
            // First-run setup screen (public; the dashboard redirects here
            // while zero admin accounts exist — see controllers/setup.rs).
            .route("/setup", get(controllers::dashboard::setup_page));

        // Handlers that need `State<AppContext>` but must live at the ROOT
        // (outside the /api/v1 prefix — the dashboard router is `Router<()>`,
        // so we attach state to a nested sub-router). Their absolute paths land
        // on the public (non-gated) branch of the outer router:
        // - /d/... first-login wizard (the invite token is the credential)
        // - /drill/{id} drill-link front door (T-215; the token IS the
        //   credential — the shareable URL is ANKITOV_PUBLIC_URL/drill/<token>
        //   and must NOT carry the /api/v1 prefix, which Loco's
        //   AppRoutes::prefix prepends to every controller route).
        let public_state_api = Router::new()
            .route(
                "/d/teachers/first-login-status/{invite_id}/{token}",
                get(controllers::management::teachers::first_login_status),
            )
            .route(
                "/d/teachers/first-login/{invite_id}/{token}",
                post(controllers::management::teachers::first_login),
            )
            .route("/drill/{id}", get(controllers::drill::drill))
            // Class join waiting room (T-326): the shareable link a teacher
            // posts in a WhatsApp group is ROOT `/join/<class-code>` (no
            // /api/v1 prefix), and the page's external script is same-origin
            // `/join/join.js` (CSP `script-src 'self'`; no inline script).
            .route("/join/join.js", get(controllers::join::join_js))
            .route("/join/{code}", get(controllers::join::join_page))
            // T-327: student "Continue on your device" page (root, like /join).
            .route(
                "/continue",
                get(controllers::continue_device::continue_page),
            )
            .route(
                "/continue/continue.js",
                get(controllers::continue_device::continue_js),
            )
            .with_state(ctx.clone());

        // Gate `/api/v1/management/*` with the JWT middleware, applied as a
        // `Router::layer` on the outer router (the pattern that works inside Loco's
        // chain). It is path-scoped: it only enforces JWT for the management prefix and
        // lets everything else through — so the public dashboard, `/api/v1/health`,
        // `/api/v1/auth/*`, `/api/v1/telemetry/*`, and the `/d/...` first-login routes
        // stay accessible without a token.
        // axum 0.8: `nest("/")` was removed ("Nesting at the root is no
        // longer supported. Use merge instead."). `merge` combines the two
        // state-complete routers at the root exactly as nest-at-root did in
        // 0.7 (routes added at top level; loco's fallback is preserved since
        // `public_state_api` carries no fallback of its own).
        let final_router = dashboard
            .merge(public_state_api)
            // T-251: the management gate needs the DB to load the user row
            // (role + token_version + is_active) on every request, so it is
            // stateful.
            .layer(axum::middleware::from_fn_with_state(
                ctx.db.clone(),
                require_auth_for_management,
            ))
            // Durable seat flow (2026-12-09): the student seat entry is NOT
            // under `/api/v1/management`, so the layer above never sees it.
            // This gate enforces a valid session for `POST /api/v1/seats/start`
            // (any role — the handler starts the CALLER's own seat) and passes
            // every other path through, leaving the per-seat-token endpoints
            // (`/seats/authz`, `/seats/heartbeat`) public as designed.
            .layer(axum::middleware::from_fn_with_state(
                ctx.db.clone(),
                require_auth_for_seat_actions,
            ))
            // T-249b: enforcing CSP on every text/html response, with a
            // sha256 hash for each inline script/handler the dashboard ships.
            // `settings.csp.enforce: false` downgrades the same policy to
            // report-only for a release. Sits inside CORS (so CORS headers
            // still apply to the whole response) and outside the routes, so it
            // also annotates error pages.
            .layer(axum::middleware::from_fn_with_state(
                crate::middleware::csp::CspPolicy::new(
                    crate::middleware::csp::enforcement_enabled(ctx.config.settings.as_ref()),
                ),
                crate::middleware::csp::csp,
            ))
            .layer(cors);
        // Stash the finished router so the classroom toggle can serve the same
        // app on a LAN listener without a process restart (see
        // controllers/management/classroom.rs).
        crate::controllers::management::classroom::set_router(final_router.clone());
        Ok(final_router)
    }

    async fn connect_workers(_ctx: &AppContext, _queue: &Queue) -> Result<()> {
        Ok(())
    }

    fn register_tasks(_tasks: &mut Tasks) {}

    // loco-rs 1.4: truncate/seed now receive the full AppContext.
    async fn truncate(_ctx: &AppContext) -> Result<()> {
        Ok(())
    }

    async fn seed(ctx: &AppContext, _base: &Path) -> Result<()> {
        let now = Utc::now().timestamp();

        let students: Vec<(&str, &str, Option<&str>, &str, Option<&str>)> = vec![
            // Grade 7-A
            (
                "alice.chen",
                "alice.chen@example.edu",
                Some("Alice Chen"),
                "student",
                Some("grade7-a"),
            ),
            (
                "ben.carter",
                "ben.carter@example.edu",
                Some("Ben Carter"),
                "student",
                Some("grade7-a"),
            ),
            (
                "carlos.diaz",
                "carlos.diaz@example.edu",
                Some("Carlos Diaz"),
                "student",
                Some("grade7-a"),
            ),
            (
                "diana.evans",
                "diana.evans@example.edu",
                Some("Diana Evans"),
                "student",
                Some("grade7-a"),
            ),
            (
                "ethan.foster",
                "ethan.foster@example.edu",
                Some("Ethan Foster"),
                "student",
                Some("grade7-a"),
            ),
            // Grade 7-B
            (
                "fatima.garcia",
                "fatima.garcia@example.edu",
                Some("Fatima Garcia"),
                "student",
                Some("grade7-b"),
            ),
            (
                "george.harris",
                "george.harris@example.edu",
                Some("George Harris"),
                "student",
                Some("grade7-b"),
            ),
            (
                "hannah.ito",
                "hannah.ito@example.edu",
                Some("Hannah Ito"),
                "student",
                Some("grade7-b"),
            ),
            (
                "ivan.jackson",
                "ivan.jackson@example.edu",
                Some("Ivan Jackson"),
                "student",
                Some("grade7-b"),
            ),
            (
                "julia.kim",
                "julia.kim@example.edu",
                Some("Julia Kim"),
                "student",
                Some("grade7-b"),
            ),
            // Grade 8-A
            (
                "kevin.liu",
                "kevin.liu@example.edu",
                Some("Kevin Liu"),
                "student",
                Some("grade8-a"),
            ),
            (
                "luna.martinez",
                "luna.martinez@example.edu",
                Some("Luna Martinez"),
                "student",
                Some("grade8-a"),
            ),
            (
                "marcus.nguyen",
                "marcus.nguyen@example.edu",
                Some("Marcus Nguyen"),
                "student",
                Some("grade8-a"),
            ),
            (
                "nina.okonkwo",
                "nina.okonkwo@example.edu",
                Some("Nina Okonkwo"),
                "student",
                Some("grade8-a"),
            ),
            (
                "oliver.patel",
                "oliver.patel@example.edu",
                Some("Oliver Patel"),
                "student",
                Some("grade8-a"),
            ),
            // Grade 8-B
            (
                "priya.quinn",
                "priya.quinn@example.edu",
                Some("Priya Quinn"),
                "student",
                Some("grade8-b"),
            ),
            (
                "quincy.rivera",
                "quincy.rivera@example.edu",
                Some("Quincy Rivera"),
                "student",
                Some("grade8-b"),
            ),
            (
                "rachel.suzuki",
                "rachel.suzuki@example.edu",
                Some("Rachel Suzuki"),
                "student",
                Some("grade8-b"),
            ),
            (
                "sam.tanaka",
                "sam.tanaka@example.edu",
                Some("Sam Tanaka"),
                "student",
                Some("grade8-b"),
            ),
            (
                "tara.uribe",
                "tara.uribe@example.edu",
                Some("Tara Uribe"),
                "student",
                Some("grade8-b"),
            ),
            // Grade 9-A
            (
                "uma.vasquez",
                "uma.vasquez@example.edu",
                Some("Uma Vasquez"),
                "student",
                Some("grade9-a"),
            ),
            (
                "victor.wang",
                "victor.wang@example.edu",
                Some("Victor Wang"),
                "student",
                Some("grade9-a"),
            ),
            (
                "wendy.xu",
                "wendy.xu@example.edu",
                Some("Wendy Xu"),
                "student",
                Some("grade9-a"),
            ),
            (
                "xander.young",
                "xander.young@example.edu",
                Some("Xander Young"),
                "student",
                Some("grade9-a"),
            ),
            (
                "yara.zawadi",
                "yara.zawadi@example.edu",
                Some("Yara Zawadi"),
                "student",
                Some("grade9-a"),
            ),
            // Grade 9-B
            (
                "zach.ali",
                "zach.ali@example.edu",
                Some("Zach Ali"),
                "student",
                Some("grade9-b"),
            ),
            (
                "zoe.brighton",
                "zoe.brighton@example.edu",
                Some("Zoe Brighton"),
                "student",
                Some("grade9-b"),
            ),
        ];

        for (i, (username, email, full_name, role, subsection_id)) in students.iter().enumerate() {
            let id = (i + 1) as i64;
            let model = user::ActiveModel {
                id: Set(id),
                username: Set(username.to_string()),
                email: Set(email.to_string()),
                full_name: Set(full_name.map(|s| s.to_string())),
                role: Set(role.to_string()),
                subsection_id: Set(subsection_id.map(|s| s.to_string())),
                password_hash: Set(None),
                kiosk_level: Set(0),
                token_version: Set(0),
                is_active: Set(true),
                google_sub: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
            };
            model.insert(&ctx.db).await?;
        }

        tracing::info!("Seeded {} students across grade7–grade9", students.len());
        Ok(())
    }
}
