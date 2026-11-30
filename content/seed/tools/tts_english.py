#!/usr/bin/env python3
"""T-236: English pronunciation TTS for vocabulary-type seed decks.

One mp3 per UNIQUE English term, shared across packs/locales, cached
idempotently under content/seed/media/ keyed by term+voice+model hash.
Voice comes from the OpenRouter speech endpoint (gemini flash-tts tier,
one consistent voice). Output: mp3, 22.05 kHz mono.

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
import io
import json
import os
import re
import subprocess
import sys
import urllib.request
import wave
from pathlib import Path

import yaml

SEED_DIR = Path(__file__).resolve().parent.parent      # content/seed/
DECKS_DIR = SEED_DIR / "decks"
SOURCES_DIR = SEED_DIR / "sources"
MEDIA_DIR = SEED_DIR / "media"

AUDIO_FLAG = "english-pronunciation"
TTS_MODEL = "google/gemini-3.8-flash-tts"
TTS_VOICE = "Kore"                 # single consistent voice across all packs
SPEECH_URL = "https://openrouter.ai/api/v1/audio/speech"
PCM_RATE = 24000                   # gemini flash-tts via OpenRouter: raw 24 kHz mono s16le PCM
OUT_RATE = 22050                   # spec: 22 kHz mono mp3

# Term extraction (shared with the compiler). A card's English term:
#   cloze   -> the c1 deletion content (authoritative; also covers the
#              concept_id '-2' double-card suffix, where c1 holds the term)
#   basic   -> the bare-term front (english-vocabulary) or the quoted term
#              («term» in he bagrut fronts, "term" in ela fronts)
#   type_in -> None (no audio; see module docstring)
_BARE_TERM_RE = re.compile(r"^[A-Za-z][A-Za-z'’ -]*$")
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


def _api_key() -> str:
    key = os.environ.get("OPENROUTER_API_KEY", "")
    if key:
        return key
    # macOS Keychain fallback (the operator's standard key location).
    out = subprocess.run(
        ["security", "find-generic-password", "-s", "OpenRouter_API_Key", "-w"],
        capture_output=True, text=True,
    )
    if out.returncode == 0 and out.stdout.strip():
        return out.stdout.strip()
    raise SystemExit("no OpenRouter API key: set OPENROUTER_API_KEY or unlock the Keychain item")


def synthesize(term: str, api_key: str) -> bytes:
    """term -> mp3 bytes via OpenRouter speech (PCM) + ffmpeg resample."""
    body = json.dumps({
        "model": TTS_MODEL,
        "input": term,
        "voice": TTS_VOICE,
        "response_format": "pcm",   # gemini tier: mp3 requests are rejected (400)
    }).encode("utf-8")
    req = urllib.request.Request(
        SPEECH_URL, data=body, method="POST",
        headers={
            "Authorization": f"Bearer {api_key}",
            "Content-Type": "application/json",
        },
    )
    with urllib.request.urlopen(req, timeout=60) as resp:
        pcm = resp.read()
    if not pcm:
        raise RuntimeError(f"{term!r}: empty PCM response")

    buf = io.BytesIO()
    with wave.open(buf, "wb") as wav:
        wav.setnchannels(1)
        wav.setsampwidth(2)
        wav.setframerate(PCM_RATE)
        wav.writeframes(pcm)
    proc = subprocess.run(
        ["ffmpeg", "-hide_banner", "-loglevel", "error",
         "-f", "wav", "-i", "pipe:0",
         "-ar", str(OUT_RATE), "-ac", "1",
         "-codec:a", "libmp3lame", "-q:a", "4",
         "-f", "mp3", "pipe:1"],
        input=buf.getvalue(), capture_output=True,
    )
    if proc.returncode != 0 or not proc.stdout:
        raise RuntimeError(f"{term!r}: ffmpeg failed: {proc.stderr.decode(errors='replace')[:300]}")
    return proc.stdout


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

    api_key = _api_key()
    failures = []
    for i, (term, srcs) in enumerate(sorted(missing.items()), 1):
        fname = audio_filename(term)
        try:
            mp3 = synthesize(term, api_key)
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
