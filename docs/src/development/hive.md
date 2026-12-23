# Buzz Hive — Development Workflow

AnkiTov is developed by a small human operator backed by a team of AI agent
lanes — the **Buzz Hive**. Understanding the hive explains how work gets
planned, split, reviewed, and landed.

## Shape of the system

| Piece | What it is |
|---|---|
| **Lanes** | Long-running agent processes, each with a persona (engineer, strategist, marketeer, scribe, task-master, media-producer, archivist) and its own model/provider |
| **Board** | A SQLite task board (`hive/.run/board.sqlite3`) with cards, claims, blocks, and completions |
| **Ledger** | `hive/specs/tasks.md` — the canonical task ledger (markdown, one line per task, with evidence requirements). Mirrored to the public-side repos; collisions and drift are guarded by sync checks |
| **Relay** | A message bus the lanes use to mention each other, post status, and hand work over |
| **Lander** | A daemon that lands approved board cards as commits on `main` (via lane workspaces), so agents never push from a shared working copy |

## How work flows

1. A task is filed in the ledger (`T-<id>`) and, when it is board-sized, as a
   card on the board.
2. Work is tiered (`hive/TRIAGE.md`): tier A/B cards are filed, dispatched,
   and digested without owner approval; owner-gated items are surfaced
   explicitly.
3. A lane claims the card, works in an isolated lane workspace, and posts a
   status mention when done.
4. The lander turns approved, done cards into commits; verification gates
   (build, tests, ledger checks) run before anything lands.

## Why it matters for contributors

- The repository is the source of truth: ledger, specs, and decisions live in
  git; agent memory is secondary.
- Commits are small, described, and land on `main` through the lander —
  direct pushes from agent working copies are avoided.
- If you pick up an agent-filed task, the ledger line's **evidence** field
  says what closes it.