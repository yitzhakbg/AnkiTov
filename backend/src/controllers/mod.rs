pub mod dashboard;
pub mod health;
pub mod locale;
pub mod management;
pub mod sync;

// Authentication
pub mod auth;
pub mod google_auth;
pub mod setup;

// Telemetry ingestion
pub mod telemetry;

// Seat stream authorization (Caddy forward_auth target — public by design,
// access is the per-seat token; see seats_stream.rs)
pub mod seats_stream;

// Student-facing seat entry (durable seat flow, 2026-12-09): POST
// /api/v1/seats/start — session-authenticated, starts the CALLER's own seat.
pub mod seats;

// Drill-link front door (public by design — the token IS the credential;
// see drill.rs / T-215)
pub mod drill;

// Class join waiting room (T-326): public join page + JSON submit/status
pub mod continue_device;
pub mod join;

// Registered-customer AI support chat (T-346): session-gated, any active role
pub mod support;
