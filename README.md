# AnkiTov Core (`ankitov-core`)

> **Official site:** [ankitov.com](https://ankitov.com) · **Community:** [ankitov.org](https://ankitov.org)

AnkiTov™ Core is an open-source management layer for Anki — for classrooms, homeschools, study groups, and independent learners: deck assignment, self-hosted sync, and practice analytics. The spaced-repetition engine is Anki's — AnkiTov brings Anki to everyone who studies together.

> **Disclaimer:** AnkiTov is an independent project and is **not affiliated with, endorsed by, or connected to Anki, AnkiMobile, AnkiDesktop, or AnkiWeb**. Anki, AnkiMobile, AnkiDesktop, and AnkiWeb are trademarks of Ankitects Pty Ltd and Anki Software, LLC. AnkiTov is built to interoperate with the open Anki ecosystem.

> **Automated sync:** this repository is auto-synced from the private AnkiTov monorepo by its drift-gate workflow. Direct edits made here are overwritten on the next sync — file changes in the monorepo instead.

---

## Features

- **Loco.rs Backend:** High-performance Rust backend providing student practice tracking, FSRS-based due-card ranking, and session telemetry.
- **Session Driver Addon:** Open Anki Desktop addon for seamless review synchronization and session lifecycle management.
- **Seed Content:** High-quality, CC0-licensed starter decks and generation scripts across foundational subjects (Math, Science, History, Vocabulary).
- **Self-Hosting Ready:** Simple deployment via Docker Compose and Caddy with automatic TLS.

---

## Quick Start (Self-Hosting)

### Prerequisites
- Docker and Docker Compose
- Rust toolchain (for building from source)

### Running with Docker Compose
```bash
docker compose up -d
```
Access the management console at `http://localhost:3000` (or your configured domain).

---

## Project Tour & Documentation

New here? Start with the tour:

- **Video tour:** [AnkiTov Community Tour — A Developer's Guide](https://youtu.be/WLB1sFv6w3M) — a guided walkthrough of the architecture, the Interleaved Mastery Pipeline, browser streaming, and self-hosting.
- **Slideshow:** [AnkiTov Community Tour slides](https://notebooklm.link.google/1h1gvurWhbCe) — the same tour as a flip-through deck.

Documentation:

- **mdBook guide (published):** [yitzhakbg.github.io/ankitov-docs](https://yitzhakbg.github.io/ankitov-docs/) — architecture, development guide, and the IMP reference.
- **In-repo docs:** [`docs/src/`](https://github.com/yitzhakbg/AnkiTov/tree/main/docs/src) — the mdBook source, including [`architecture.md`](https://github.com/yitzhakbg/AnkiTov/blob/main/docs/src/architecture.md) and [`contributing.md`](https://github.com/yitzhakbg/AnkiTov/blob/main/docs/src/contributing.md).
- **API reference:** run the backend and open `http://localhost:5150/scalar` (OpenAPI JSON at `/api/v1/openapi.json`).
- **Docs repo:** [github.com/yitzhakbg/ankitov-docs](https://github.com/yitzhakbg/ankitov-docs).

---

## Licenses

- Code, documentation, and configuration files are licensed under the **GNU Affero General Public License v3.0 (AGPL-3.0-only)**. See [LICENSE](LICENSE) for details.
- Seed decks and source cards in `content/seed/` are dedicated to the public domain under the **Creative Commons CC0 1.0 Universal (CC0-1.0)** license. See [content/seed/LICENSE](content/seed/LICENSE).
- The AnkiTov™ name and branding are proprietary trademarks (common-law rights; first public use October 2026). See [TRADEMARKS.md](TRADEMARKS.md) for usage policies.
