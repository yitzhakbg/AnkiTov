//! Ticket delivery boundary (T-346 slice 4).
//!
//! Plan: `specs/plans/2026-12-29-support-chat.md` §"Slice 4".
//!
//! [`TicketSink`] is the seam between the escalation pipeline and whatever
//! channel delivers the transcript to a human. Two sinks ship:
//!
//! - [`EmailTicketSink`] — email via `lettre` SMTP (STARTTLS). Configured
//!   from `ANKITOV_SMTP_HOST` (+ `ANKITOV_SMTP_PORT`, `ANKITOV_SMTP_USER`,
//!   `ANKITOV_SMTP_PASS`, `ANKITOV_SMTP_FROM`, `ANKITOV_SUPPORT_TICKET_TO`).
//! - [`CaptureTicketSink`] — dev/test sink selected with
//!   `ANKITOV_SUPPORT_TICKET_SINK=capture`; writes
//!   `transcript-<ticket_id>.txt` under `ANKITOV_SUPPORT_CAPTURE_DIR`
//!   (default: the OS temp dir) so tests can read the payload back.
//!
//! Delivery failures are recorded on the ticket row (`status = 'failed'`) —
//! they never fail the HTTP request.

use std::fmt;

use lettre::message::header::ContentType;
use lettre::message::{Attachment, Mailbox, Message, MultiPart, SinglePart};
use lettre::transport::smtp::authentication::Credentials;
use lettre::{SmtpTransport, Transport};

/// One escalation ticket as the sink sees it.
#[derive(Debug, Clone)]
pub struct TicketPayload {
    /// `support_tickets.id` (also the attachment file name stem).
    pub ticket_id: String,
    /// Conversation the transcript came from.
    pub conversation_id: String,
    /// Customer email at escalation time.
    pub user_email: String,
    /// `user_request` | `low_confidence`.
    pub reason: String,
    /// Full transcript, rendered by
    /// [`render_transcript`](crate::services::support::escalation::render_transcript).
    pub transcript: String,
}

impl fmt::Display for TicketPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "ticket {} (conversation {}, reason {})",
            self.ticket_id, self.conversation_id, self.reason
        )
    }
}

/// Delivery channel for an escalation ticket.
#[async_trait::async_trait]
pub trait TicketSink: Send + Sync {
    /// Deliver the ticket. `Ok` = the channel accepted it; `Err` = a short
    /// human-readable reason (stored on the ticket row).
    async fn deliver(&self, ticket: &TicketPayload) -> Result<(), String>;
}

/// Pick the sink for this process: `capture` when
/// `ANKITOV_SUPPORT_TICKET_SINK=capture`, else the email sink when SMTP is
/// configured, else a sink that always fails (recorded, never panics).
pub fn ticket_sink() -> Box<dyn TicketSink> {
    if std::env::var("ANKITOV_SUPPORT_TICKET_SINK")
        .map(|v| v.trim().eq_ignore_ascii_case("capture"))
        .unwrap_or(false)
    {
        return Box::new(CaptureTicketSink);
    }
    EmailTicketSink::from_env()
        .map(|s| Box::new(s) as Box<dyn TicketSink>)
        .unwrap_or_else(|| Box::new(NoSink))
}

/// Fallback sink used when no SMTP configuration is present: delivery always
/// fails with a clear reason; the ticket row records `failed`.
struct NoSink;

#[async_trait::async_trait]
impl TicketSink for NoSink {
    async fn deliver(&self, _ticket: &TicketPayload) -> Result<(), String> {
        Err(
            "no ticket sink configured (set ANKITOV_SMTP_HOST or \
             ANKITOV_SUPPORT_TICKET_SINK=capture)"
                .into(),
        )
    }
}

/// SMTP/email sink (`lettre`, STARTTLS).
#[derive(Clone)]
pub struct EmailTicketSink {
    transport: SmtpTransport,
    from: Mailbox,
    to: Vec<Mailbox>,
}

impl EmailTicketSink {
    /// Read SMTP configuration from the environment; `None` when
    /// `ANKITOV_SMTP_HOST` is unset/empty (or the address list cannot be
    /// parsed).
    pub fn from_env() -> Option<Self> {
        let host = env_nonempty("ANKITOV_SMTP_HOST")?;
        let port: u16 = std::env::var("ANKITOV_SMTP_PORT")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(587);
        let user = env_nonempty("ANKITOV_SMTP_USER");
        let pass = std::env::var("ANKITOV_SMTP_PASS").ok();
        let from_raw =
            env_nonempty("ANKITOV_SMTP_FROM").unwrap_or_else(|| "support@ankitov.com".into());
        let to_raw = env_nonempty("ANKITOV_SUPPORT_TICKET_TO")
            .unwrap_or_else(|| "support@ankitov.com,hello@ankitov.com".into());

        let mut builder = SmtpTransport::starttls_relay(&host).ok()?;
        builder = builder.port(port);
        if let Some(user) = user {
            builder = builder.credentials(Credentials::new(user, pass.unwrap_or_default()));
        }
        let from: Mailbox = from_raw.parse().ok()?;
        let to: Vec<Mailbox> = to_raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .filter_map(|s| s.parse::<Mailbox>().ok())
            .collect();
        if to.is_empty() {
            return None;
        }
        Some(Self {
            transport: builder.build(),
            from,
            to,
        })
    }
}

fn env_nonempty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

#[async_trait::async_trait]
impl TicketSink for EmailTicketSink {
    async fn deliver(&self, ticket: &TicketPayload) -> Result<(), String> {
        let transport = self.transport.clone();
        let from = self.from.clone();
        let to = self.to.clone();
        let ticket = ticket.clone();
        // lettre's `send` is synchronous (blocking socket I/O); keep it off
        // the async runtime's worker threads.
        tokio::task::spawn_blocking(move || send_email(&transport, &from, &to, &ticket))
            .await
            .map_err(|e| format!("email task failed: {e}"))?
    }
}

/// Build the ticket email (subject, plain body, `transcript-<id>.txt`
/// attachment, one recipient per mailbox). Exposed for tests so the MIME
/// shape can be decoded without a live SMTP round-trip.
pub fn build_email(
    from: &Mailbox,
    to: &[Mailbox],
    ticket: &TicketPayload,
) -> Result<Message, String> {
    let subject = format!(
        "[AnkiTov support] {} — {}",
        match ticket.reason.as_str() {
            "user_request" => "escalation requested",
            _ => "answer not grounded in docs",
        },
        ticket.user_email
    );
    let attachment_name = format!("transcript-{}.txt", ticket.ticket_id);
    let body = SinglePart::plain(ticket.transcript.clone());
    let attachment =
        Attachment::new(attachment_name).body(ticket.transcript.clone().into_bytes(), ContentType::TEXT_PLAIN);
    // lettre 0.11's builder takes one recipient per `.to()` call; chain one
    // per configured mailbox.
    let mut builder = Message::builder().from(from.clone());
    for mailbox in to {
        builder = builder.to(mailbox.clone());
    }
    builder
        .subject(&subject)
        .multipart(MultiPart::mixed().singlepart(body).singlepart(attachment))
        .map_err(|e| format!("ticket email build failed: {e}"))
}

/// Build and send one ticket email; the transcript rides both in the body
/// and as a `transcript-<id>.txt` attachment.
fn send_email(
    transport: &SmtpTransport,
    from: &Mailbox,
    to: &[Mailbox],
    ticket: &TicketPayload,
) -> Result<(), String> {
    let email = build_email(from, to, ticket)?;
    transport.send(&email).map_err(|e| format!("ticket email send failed: {e}"))?;
    Ok(())
}

/// Filesystem sink for dev/tests (`ANKITOV_SUPPORT_TICKET_SINK=capture`).
///
/// Writes `transcript-<ticket_id>.txt` under `ANKITOV_SUPPORT_CAPTURE_DIR`
/// (default: the OS temp dir) so a test can read the exact payload back.
#[derive(Debug, Clone, Copy)]
pub struct CaptureTicketSink;

impl CaptureTicketSink {
    /// Directory capture files are written to.
    pub fn capture_dir() -> std::path::PathBuf {
        std::env::var("ANKITOV_SUPPORT_CAPTURE_DIR")
            .ok()
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
    }
}

#[async_trait::async_trait]
impl TicketSink for CaptureTicketSink {
    async fn deliver(&self, ticket: &TicketPayload) -> Result<(), String> {
        let dir = Self::capture_dir();
        let path = dir.join(format!("transcript-{}.txt", ticket.ticket_id));
        let body = ticket.transcript.clone();
        tokio::task::spawn_blocking(move || std::fs::write(&path, body))
            .await
            .map_err(|e| format!("capture task failed: {e}"))?
            .map_err(|e| format!("capture write failed: {e}"))?;
        Ok(())
    }
}
