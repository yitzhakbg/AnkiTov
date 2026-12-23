# content/seed — the seed deck catalog

Source of the free deck packs on the ankitov.org storefront
(`specs/launch/site-org/deck-packs/`).

| Path | What |
|---|---|
| `sources/<slug>-<loc>.csv` | One row per note: `note_type,concept_id,unit,grades,front,back,extra,pack_id,track,difficulty` |
| `decks/<slug>.yaml` | Per-deck config: `subject_tag`, **`category`** (storefront: math, science, history or languages), `title`/`deck_id`/`description` per locale, `expected_census`, optional `audio` |
| `media/` | Images referenced as `<img src>` and the TTS audio cache |
| `packages/<slug>-<loc>.apkg` + `manifest.json` | Compiler output (`generate_decks.py`) |

## Adding or removing a pack: `deckctl`

Run from the repo root with the seed venv (genanki + yaml):

```sh
# Add an owner-supplied Anki deck (legacy .apkg export) as a new pack:
.venv-seed/bin/python3 scripts/seed/deckctl.py add ~/Downloads/brain.apkg \
    --slug neuro-basics --locale he --title "…" --subject neuroanatomy \
    --category science --grades HE --dry-run

# Or add a hand-written source CSV (named <slug>-<loc>.csv):
.venv-seed/bin/python3 scripts/seed/deckctl.py add /tmp/my-pack-en.csv \
    --title "My pack" --subject history --category history

# Remove one locale of a pack (plan only, then for real):
.venv-seed/bin/python3 scripts/seed/deckctl.py remove my-pack-en --dry-run
.venv-seed/bin/python3 scripts/seed/deckctl.py remove my-pack-en
```

`add` runs every step in a sandbox copy first:
1. Inputs: an apkg becomes a CSV plus media.
2. Card-shape detection.
3. Yaml stub, with the census taken from the CSV.
4. Compile.
5. BAR 1 QA (`scripts/qa/review_cards.py`).
6. Storefront dry-run.

Only when every step is green, and without `--dry-run`, does it copy the
artifacts into the repo, regenerate the storefront and run the typography
(orphan) gate. Then it prints one verdict table.

`remove` deletes the pack's CSV, package, site copy (`site-org/decks/`) and
manifest entry. It also removes media no other pack carries, and the deck
yaml when this was the last locale (otherwise it strips that locale's entries
from the yaml). If the pack was the last one in its category, the category's
pages go too. Then it regenerates the storefront and checks that nothing still
references the pack.

Rules:
- **QA is never bypassed.** A QA FAIL is the verdict; it prints the failing
  rule. Rule exceptions (for example the cloze floor) are owner/ledger
  decisions. Warnings (QA exit 2) don't block.
- **Novel card shapes** stop the run before the compiler, with the named fix:
  - source `[sound:]` refs aren't bundled (use `--audio english-pronunciation`
    or patch `build_deck`);
  - missing `<img>` files;
  - `<audio>`/`<video>` tags;
  - TTS can't find the term.
- `--audio` needs the TTS cache. A missing term tells you to run
  `content/seed/tools/tts_english.py` (network); deckctl doesn't run it for you.
- New-format-only apkg exports (`collection.anki21b`) are refused. Re-export
  from Anki with "Support older Anki versions" ticked.
- **deckctl never deploys.** Review `jj diff`, then `scripts/site/deploy-org.sh
  --ci-gate` (tier C, owner-gated).

A deck yaml without `category:` stops `gen_deckpacks.py` with exit 2. It no
longer drops the pack from the storefront silently. The legacy
`SLUG_TO_CAT` map in `gen_deckpacks.py` is a warned fallback for one release:
don't add entries to it.

Tests: `.venv-seed/bin/python3 -m pytest scripts/seed/test_deckctl.py`.
