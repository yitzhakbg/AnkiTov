#!/usr/bin/env python3
"""Derive cloze variants for the neuroanatomy reference deck (T-333 / B-0118).

Owner ruling 2026-12-22 (T-332 option b) + 2026-12-23 audio contract (a):
the cloze rows drill the SAME 151 owner-authored concepts — no new content.

Each cloze row is built only from text already in the matching basic row:
  front = "{{c1::<EN term>}}: <EN definition>"   (EN term = basic front minus <img>)
  back  = "<HE term>"                            (gloss, not shipped: HE definition up to its colon)
  extra = "<HE definition><br><img …>"           (Hebrew stays text; illustration reused)
c1 is byte-identical to the basic card's spoken term, so tts_english reuses the
cached EN clip and Hebrew is never routed through English TTS.

A basic row gets a cloze variant only when
  * the rendered cloze text is <= 110 chars (QA BAR-2; the compiler fails >120), and
  * the EN definition does not contain the EN term (a cloze that shows its answer
    tests nothing).
Rows that miss either bar keep their basic card only — the owner's text is never
trimmed or reworded to make it fit.

Usage:
  neuro_cloze_variants.py            rewrite the CSV: basic rows, then derived clozes
  neuro_cloze_variants.py --check    exit 1 if the CSV's cloze rows differ from a fresh derivation
"""
from __future__ import annotations

import csv
import io
import re
import sys
from pathlib import Path

CSV_PATH = Path(__file__).resolve().parents[1] / "sources" / "neuroanatomy-terms-he.csv"
FIELDS = ["note_type", "concept_id", "unit", "grades", "front", "back", "extra",
          "pack_id", "track", "difficulty"]
MAX_RENDERED = 110
_IMG_RE = re.compile(r"<img[^>]*>", re.I)


def _term(front: str) -> str:
    return re.sub(r"\s+", " ", _IMG_RE.sub(" ", front)).strip()


def _leaks(term: str, en_def: str) -> bool:
    core = re.sub(r"\s*\([^)]*\)", "", term).strip().lower()
    return bool(core) and core in en_def.lower()


def derive(basic: dict) -> dict | None:
    parts = basic["back"].split("<br>")
    if len(parts) < 2:
        return None
    he_def, en_def = parts[0].strip(), "<br>".join(parts[1:]).strip()
    term = _term(basic["front"])
    if not term or not en_def or _leaks(term, en_def):
        return None
    front = f"{{{{c1::{term}}}}}: {en_def}"
    if len(front.replace("{{c1::", "").replace("}}", "")) > MAX_RENDERED:
        return None
    imgs = " ".join(_IMG_RE.findall(basic["front"]))
    # Cloze `back` is not shipped (the compiler emits front + extra); by the en-he
    # pack convention it carries the Hebrew gloss of the c1 answer — here the
    # owner's Hebrew term, i.e. their Hebrew definition up to its first colon.
    he_term = he_def.split(":", 1)[0].strip()
    return {
        **basic,
        "note_type": "cloze",
        "concept_id": f"cloze-{basic['concept_id']}",
        "front": front,
        "back": he_term,
        "extra": f"{he_def}<br>{imgs}" if imgs else he_def,
    }


def build(rows: list[dict]) -> list[dict]:
    basics = [r for r in rows if r["note_type"] == "basic"]
    clozes = [c for c in (derive(b) for b in basics) if c]
    return basics + clozes


def _dump(rows: list[dict]) -> str:
    buf = io.StringIO()
    # The source CSV is CRLF (owner upload): keep the basic rows byte-identical.
    w = csv.DictWriter(buf, fieldnames=FIELDS, lineterminator="\r\n")
    w.writeheader()
    w.writerows(rows)
    return buf.getvalue()


def main() -> int:
    rows = list(csv.DictReader(open(CSV_PATH, newline="", encoding="utf-8")))
    fresh = build(rows)
    if "--check" in sys.argv[1:]:
        if _dump(fresh) != _dump(rows):
            print(f"{CSV_PATH.name}: cloze rows drift from the basic rows — rerun without --check")
            return 1
        print(f"{CSV_PATH.name}: OK ({sum(r['note_type'] == 'cloze' for r in fresh)} derived clozes)")
        return 0
    CSV_PATH.write_text(_dump(fresh), encoding="utf-8")
    n_c = sum(r["note_type"] == "cloze" for r in fresh)
    print(f"wrote {CSV_PATH.name}: {len(fresh) - n_c} basic + {n_c} cloze")
    return 0


if __name__ == "__main__":
    sys.exit(main())
