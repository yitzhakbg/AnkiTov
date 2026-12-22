#!/usr/bin/env python3
"""T-236: English pronunciation TTS for vocabulary-type seed decks.

One mp3 per UNIQUE English term, shared across packs/locales, cached
idempotently under content/seed/media/ keyed by term+voice+model hash.
Voice comes from the OpenRouter speech endpoint via tts_route.route("en")
(Kokoro-82M, one consistent voice; owner policy 2026-12-01: Kokoro for the
languages it supports, Gemini flash-lite for the rest). Output: mp3,
22.05 kHz mono.

Scope (deck yamls flagged ``audio: english-pronunciation``): the English
TERM is spoken, never the translation side. type_in cards are excluded by
design — their term is the typed answer, so audio on the front would spoil
the recall task and audio in the Back field would corrupt {{type:Back}}
comparison.

The compiler (generate_decks.py) imports audio_filename()/term_for_audio()
from this module and REQUIRES the cached mp3 to exist for every audio-deck
term — builds stay deterministic and network-free; only this tool touches
the network.

Usage:
    python3 tts_english.py                # generate every missing mp3
    python3 tts_english.py --dry-run      # list missing terms, no network
    python3 tts_english.py --terms "garden, home"
"""
from __future__ import annotations

import argparse
import csv
import hashlib
import html
import re
import sys
from pathlib import Path

import yaml

from tts_route import api_key, route, synthesize as _synthesize

SEED_DIR = Path(__file__).resolve().parent.parent      # content/seed/
DECKS_DIR = SEED_DIR / "decks"
SOURCES_DIR = SEED_DIR / "sources"
MEDIA_DIR = SEED_DIR / "media"

AUDIO_FLAG = "english-pronunciation"
_ROUTE = route("en")
TTS_MODEL = _ROUTE.model           # part of the cache key: a model change
TTS_VOICE = _ROUTE.voice           # regenerates every clip, never reuses stale audio
OUT_RATE = 22050                   # spec: 22 kHz mono mp3

# Term extraction (shared with the compiler). A card's English term:
#   cloze   -> the c1 deletion content (authoritative; also covers the
#              concept_id '-2' double-card suffix, where c1 holds the term)
#   basic   -> the bare-term front (english-vocabulary) or the quoted term
#              («term» in he bagrut fronts, "term" in ela fronts)
#   type_in -> None (no audio; see module docstring)
_BARE_TERM_RE = re.compile(r"^[A-Za-z][A-Za-z'’ -]*$")
# 2026-12-22 (neuroanatomy-terms owner deck): the card's illustration rides
# the front as an <img> tag — strip tags before term extraction so the spoken
# term is the text around it.
_HTML_TAG_RE = re.compile(r"<[^>]+>")
_QUOTED_RE = re.compile(r'[«"]([^»"]+)[»"]')
_CLOZE_RE = re.compile(r"\{\{c1::(.*?)\}\}")
# POS annotations ride inside the extracted term («fly (v)», "kind (n)") —
# gloss metadata, not speech. Strip before hashing/speaking so the audio says
# "fly", never "fly (v)".
_POS_SUFFIX_RE = re.compile(
    r"\s*\((?:v|n|adj|adv|prep|conj|pron|interj|phr|expr)\)\s*$", re.IGNORECASE)


def _speakable(term: str) -> str:
    return _POS_SUFFIX_RE.sub("", term).strip()


def term_for_audio(row: dict) -> str | None:
    """Return the English term to speak for a seed CSV row, or None."""
    nt = row["note_type"]
    if nt == "type_in":
        return None
    if nt == "cloze":
        m = _CLOZE_RE.search(row["front"])
        if not m:
            raise ValueError(f"{row['concept_id']}: cloze card without a c1 deletion")
        return _speakable(m.group(1))
    if nt == "basic":
        front = row["front"].strip()
        # HTML-augmented front (illustration tag): the term is the text around
        # the tag. Entities are decoded and a bare & is spoken as "and" so TTS
        # never says "amp".
        if _HTML_TAG_RE.search(front):
            text = re.sub(r"\s+", " ", _HTML_TAG_RE.sub(" ", front)).strip()
            if not text:
                raise ValueError(f"{row['concept_id']}: HTML-only basic front {front!r}")
            spoken = re.sub(r"\s+", " ", html.unescape(text).replace("&", " and "))
            return _speakable(spoken)
        if _BARE_TERM_RE.match(front):
            return _speakable(front)
        m = _QUOTED_RE.search(front)
        if m:
            return _speakable(m.group(1))
        raise ValueError(
            f"{row['concept_id']}: cannot locate the English term in basic front {front!r}"
        )
    raise ValueError(f"{row['concept_id']}: unknown note_type {nt!r}")


def audio_filename(term: str) -> str:
    """Deterministic cache filename for a term (term+voice+model keyed)."""
    key = f"{term}|{TTS_VOICE}|{TTS_MODEL}"
    digest = hashlib.sha256(key.encode("utf-8")).hexdigest()[:10]
    slug = re.sub(r"[^a-z0-9]+", "-", term.lower()).strip("-") or "term"
    return f"tts-{slug}-{digest}.mp3"


def audio_slugs() -> list[str]:
    """Slugs whose deck yaml carries the audio flag (single source of truth)."""
    out = []
    for path in sorted(DECKS_DIR.glob("*.yaml")):
        data = yaml.safe_load(path.read_text(encoding="utf-8"))
        if data.get("audio") == AUDIO_FLAG:
            out.append(path.stem)
    return out


def collect_terms(slugs: list[str]) -> dict[str, list[str]]:
    """Map every unique in-scope term to the slug-locale CSVs that use it."""
    terms: dict[str, list[str]] = {}
    for slug in slugs:
        for path in sorted(SOURCES_DIR.glob(f"{slug}-??.csv")):
            with path.open(newline="", encoding="utf-8") as fh:
                for row in csv.DictReader(fh):
                    term = term_for_audio(row)
                    if term is None:
                        continue
                    terms.setdefault(term, [])
                    if path.stem not in terms[term]:
                        terms[term].append(path.stem)
    return terms


def synthesize(term: str, key: str) -> bytes:
    """term -> mp3 bytes (22.05 kHz mono) via the English TTS route."""
    return _synthesize(term, "en", key, out_rate=OUT_RATE)


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--terms", help="comma-separated terms instead of scanning CSVs")
    ap.add_argument("--dry-run", action="store_true", help="list missing terms, no network")
    args = ap.parse_args()

    if args.terms:
        terms = {t.strip(): ["(cli)"] for t in args.terms.split(",") if t.strip()}
    else:
        slugs = audio_slugs()
        if not slugs:
            raise SystemExit("no deck yaml carries the audio flag; nothing in scope")
        print(f"audio slugs: {', '.join(slugs)}")
        terms = collect_terms(slugs)
    print(f"unique terms: {len(terms)}")

    MEDIA_DIR.mkdir(parents=True, exist_ok=True)
    missing = {t: srcs for t, srcs in terms.items()
               if not (MEDIA_DIR / audio_filename(t)).exists()}
    print(f"cached: {len(terms) - len(missing)}  missing: {len(missing)}")
    if args.dry_run:
        for t in sorted(missing):
            print(f"  would generate: {t!r} ({', '.join(missing[t])})")
        return 0
    if not missing:
        print("cache complete — nothing to do")
        return 0

    key = api_key()
    failures = []
    for i, (term, srcs) in enumerate(sorted(missing.items()), 1):
        fname = audio_filename(term)
        try:
            mp3 = synthesize(term, key)
            (MEDIA_DIR / fname).write_bytes(mp3)
            print(f"  [{i}/{len(missing)}] {term!r} -> {fname} ({len(mp3)} bytes)")
        except Exception as exc:  # noqa: BLE001 - report every failure, keep going
            failures.append((term, str(exc)))
            print(f"  [{i}/{len(missing)}] {term!r} FAILED: {exc}", file=sys.stderr)
    if failures:
        print(f"\n{len(failures)} failures:", file=sys.stderr)
        for term, err in failures:
            print(f"  {term!r}: {err}", file=sys.stderr)
        return 1
    print("cache complete")
    return 0


if __name__ == "__main__":
    sys.exit(main())
