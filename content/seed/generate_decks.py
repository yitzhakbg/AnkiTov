#!/usr/bin/env python3
"""AnkiTov seed deck generator - genanki build per P0 content plan v0.2, section 5.

Reads versioned CSV sources from content/seed/sources/ (one CSV per slug+locale,
named <slug>-<locale>.csv), builds the shared AnkiTov note types from plan
section 3, writes content/seed/packages/<slug>-<locale>.apkg, and updates
content/seed/manifest.json (schema v2: entries carry rules_version, plan section 4 + spec §8c).

Note types (plan section 3):
    AnkiTovBasic  { Front, Back }        qfmt: {{Front}}
    AnkiTovCloze  { Text, Back Extra }   qfmt: {{cloze:Text}}  (exactly one c1 deletion)
    AnkiTovTypeIn { Front, Back }        qfmt: {{Front}}<br>{{type:Back}}

This slice (plan section 7, step 1) authors ONLY the pattern-setter deck
en/math-definitions. The script validates structure/limits, never content
quality - the gate and operator spot-check own that (plan section 5).

Usage: python3 generate_decks.py [--only <slug-locale>...]
"""
from __future__ import annotations

import csv
import hashlib
import json
import re
import sqlite3
import sys
import tempfile
import unicodedata
import zipfile
from collections import Counter
from datetime import datetime, timezone
from pathlib import Path

import genanki
import yaml

SEED_DIR = Path(__file__).resolve().parent          # content/seed/
REPO_ROOT = SEED_DIR.parent.parent                  # monorepo root
SOURCES_DIR = SEED_DIR / "sources"
PACKAGES_DIR = SEED_DIR / "packages"
MANIFEST_PATH = SEED_DIR / "manifest.json"
RULES_PATH = REPO_ROOT / "specs" / "qa" / "bar1-rules.yaml"
MEDIA_DIR = SEED_DIR / "media"

# T-236: English pronunciation TTS. The tool owns the term->filename mapping
# and the cache; the compiler only consumes it (deterministic, network-free).
sys.path.insert(0, str(SEED_DIR / "tools"))
from tts_english import audio_filename, term_for_audio  # noqa: E402


def _rules_version() -> int:
    """BAR 1 rules_version stamped into every manifest entry (spec §8c control 5).

    The manifest records WHICH rules version a pack was last audited under;
    scripts/qa/grandfather_check.py re-runs the gate over packs stamped with an
    older version when the rules file bumps.
    """
    doc = yaml.safe_load(RULES_PATH.read_text(encoding="utf-8"))
    version = doc.get("rules_version")
    if not isinstance(version, int):
        raise RuntimeError(f"{RULES_PATH}: missing integer rules_version")
    return version

# ---------------------------------------------------------------------------
# Deck registry (plan sections 1.1, 3.2, 4). Titles are locale-keyed; the
# note-type mix targets come from plan section 3.2 and are enforced exactly.
# Titles must equal the Anki deck name (plan section 1.1).
# ---------------------------------------------------------------------------
# Deck descriptions follow the positioning doctrine (2026-09-03): lead with
# pace-disengagement / gap-closure, keep the only permitted claim ("SRS works"),
# never frame practice as in-class / teacher-led activity.
def _desc(en: str, **by_locale: str) -> dict:
    out = {"en": en}
    out.update(by_locale)
    for known in ("en", "he", "fr"):
        out.setdefault(known, en)  # an unlisted locale reuses the en string
    return out


class SourceError(Exception):
    pass


# Per-deck configs live in content/seed/decks/<slug>.yaml (B-0040 Phase 1):
# the former hardcoded DECKS literal was externalized verbatim (deep-equality
# verified at conversion time). The YAML files are the single source of truth
# for subject tags, titles, deck ids, descriptions, and census targets.
DECKS_DIR = SEED_DIR / "decks"


def _load_decks() -> dict:
    decks = {}
    for path in sorted(DECKS_DIR.glob("*.yaml")):
        data = yaml.safe_load(path.read_text(encoding="utf-8"))
        slug = path.stem
        if data.get("slug") != slug:
            raise SourceError(f"{path.name}: slug {data.get('slug')!r} != filename {slug!r}")
        cfg = {
            "subject_tag": data["subject_tag"],
            "title": data["title"],
            "deck_id": {loc: int(v) for loc, v in data["deck_id"].items()},
            "description": data["description"],
            "expected_census": data["expected_census"],
        }
        if data.get("expected_census_by_locale"):
            cfg["expected_census_by_locale"] = data["expected_census_by_locale"]
        if data.get("directions_by_locale"):
            cfg["directions_by_locale"] = data["directions_by_locale"]
        if "directions" in data:
            cfg["directions"] = data["directions"]
        if data.get("audio"):
            cfg["audio"] = data["audio"]  # T-236: e.g. "english-pronunciation"
        decks[slug] = cfg
    if not decks:
        raise SourceError(f"no deck configs under {DECKS_DIR}")
    return decks


DECKS = _load_decks()

# Fixed IDs so rebuilds are stable (plan section 5: deterministic, re-runnable).
# Per-locale model IDs: each .apkg ships its own self-contained note types, so
# two locales importing into one Anki collection cannot collide on note type.
MODEL_IDS = {
    "en": {"basic": 1607392318001, "cloze": 1607392318002, "type_in": 1607392318003},
    "he": {"basic": 1607392318101, "cloze": 1607392318102, "type_in": 1607392318103},
    "fr": {"basic": 1607392318201, "cloze": 1607392318202, "type_in": 1607392318203},
    "es": {"basic": 1607392318301, "cloze": 1607392318302, "type_in": 1607392318303},
    # Wave-L1 locales (2026-11-17): de/it/pt/ru/ko model-ID blocks
    "de": {"basic": 1607392318401, "cloze": 1607392318402, "type_in": 1607392318403},
    "it": {"basic": 1607392318501, "cloze": 1607392318502, "type_in": 1607392318503},
    "pt": {"basic": 1607392318601, "cloze": 1607392318602, "type_in": 1607392318603},
    "ru": {"basic": 1607392318701, "cloze": 1607392318702, "type_in": 1607392318703},
    "ko": {"basic": 1607392318801, "cloze": 1607392318802, "type_in": 1607392318803},
    # T-217 pack #2 (2026-11-23): Arabic RTL model-ID block
    "ar": {"basic": 1607392318901, "cloze": 1607392318902, "type_in": 1607392318903},
}
# Locales whose card templates get the RTL wrapper + CSS scope (plan section 3.6).
RTL_LOCALES = ("he", "ar")
NOTE_TYPE_NAMES = {"basic": "AnkiTovBasic", "cloze": "AnkiTovCloze", "type_in": "AnkiTovTypeIn"}

# Shared CSS (T-274 card styling, 2026-11-30). One stylesheet for every locale:
# brand palette from the ankitov.org site, light + Anki night mode, a per-subject
# accent keyed off the note's subject:: tag (data-tags="{{Tags}}" on .tov), and
# phone tuning via Anki's .mobile class. The .ankitov-he/.ankitov-ar rules are the
# plan section 3.6 RTL scope: inert for LTR locales, required for RTL ones, so they
# ship in every package (R3 consistency).
SHARED_CSS = """.card {
  --tov-paper: #f6f5f0;
  --tov-sheet: #ffffff;
  --tov-ink: #1b231e;
  --tov-muted: #5d6b62;
  --tov-line: #e2e5de;
  --tov-line-strong: #c9cfc6;
  --tov-good: #1f7a4a;
  --tov-good-soft: #dff2e6;
  --tov-bad: #b3261e;
  --tov-bad-soft: #fbe3e1;
  font-family: system-ui, -apple-system, "Segoe UI", Roboto, "Helvetica Neue", Arial,
    "Noto Sans Hebrew", "Noto Sans Arabic", "Geeza Pro", sans-serif;
  font-size: 22px;
  line-height: 1.55;
  text-align: center;
  color: var(--tov-ink);
  background-color: var(--tov-paper);
}
.card.nightMode, .card.night_mode, .nightMode .card, .night_mode .card {
  --tov-paper: #0b100d;
  --tov-sheet: #161d18;
  --tov-ink: #eef3ee;
  --tov-muted: #a3aea6;
  --tov-line: #26302a;
  --tov-line-strong: #3a463e;
  --tov-good: #6fd69c;
  --tov-good-soft: #163524;
  --tov-bad: #f0a99f;
  --tov-bad-soft: #3a1d1b;
}
.tov {
  --tov-accent-l: #2e7d55;
  --tov-accent-d: #4fc98a;
  --tov-accent: var(--tov-accent-l);
  box-sizing: border-box;
  max-width: 34em;
  margin: 1.25em auto;
  padding: 1.4em 1.6em 1.5em;
  background: var(--tov-sheet);
  border: 1px solid var(--tov-line);
  border-top: 4px solid var(--tov-accent);
  border-radius: 16px;
  box-shadow: 0 1px 2px rgba(0, 0, 0, 0.06), 0 12px 32px -20px rgba(0, 0, 0, 0.35);
  overflow-wrap: break-word;
}
.nightMode .tov, .night_mode .tov { --tov-accent: var(--tov-accent-d); box-shadow: none; }
/* Per-subject accent: languages teal, math indigo, science green (brand),
   history amber, gemara gold, psychometric/GAT violet. All >= 4.5:1 on the sheet. */
.tov[data-tags~="subject::english"], .tov[data-tags~="subject::german"],
.tov[data-tags~="subject::italian"], .tov[data-tags~="subject::korean"],
.tov[data-tags~="subject::portuguese"], .tov[data-tags~="subject::russian"],
.tov[data-tags~="subject::french"], .tov[data-tags~="subject::spanish"],
.tov[data-tags~="subject::arabic"], .tov[data-tags~="subject::hebrew"] {
  --tov-accent-l: #0e7480; --tov-accent-d: #5cc8d4;
}
.tov[data-tags~="subject::math"] { --tov-accent-l: #4152c0; --tov-accent-d: #9aa5ff; }
.tov[data-tags~="subject::history"] { --tov-accent-l: #9c5318; --tov-accent-d: #f0a660; }
.tov[data-tags~="subject::gemara"] { --tov-accent-l: #7f6210; --tov-accent-d: #e2c463; }
.tov[data-tags~="subject::psychometric"], .tov[data-tags~="subject::gat"] {
  --tov-accent-l: #733cab; --tov-accent-d: #c7a2f2;
}
.tov-q { font-size: 1.18em; font-weight: 600; line-height: 1.45; }
.tov-q--recall { font-size: 0.95em; font-weight: 500; color: var(--tov-muted); }
.tov-a { font-size: 1.08em; font-weight: 500; }
.tov-extra { font-size: 0.9em; color: var(--tov-muted); }
hr#answer, .tov hr {
  border: 0;
  height: 1px;
  background: var(--tov-line);
  margin: 1em 0 1.1em;
}
.cloze {
  font-weight: 700;
  color: var(--tov-accent);
  background: rgba(127, 127, 127, 0.12);
  background: color-mix(in srgb, var(--tov-accent) 13%, transparent);
  padding: 0 0.3em;
  border-radius: 6px;
}
.tov-type { margin-top: 1em; }
#typeans {
  font-family: inherit;
  font-size: 0.95em;
  color: var(--tov-ink);
}
input#typeans {
  box-sizing: border-box;
  width: 100%;
  max-width: 20em;
  padding: 0.5em 0.75em;
  background: var(--tov-paper);
  border: 1.5px solid var(--tov-line-strong);
  border-radius: 10px;
  text-align: center;
}
input#typeans:focus { outline: none; border-color: var(--tov-accent); }
code#typeans { display: inline-block; line-height: 1.8; }
.typeGood { background: var(--tov-good-soft); color: var(--tov-good); }
.typeBad { background: var(--tov-bad-soft); color: var(--tov-bad); }
.typeMissed { background: var(--tov-line); color: var(--tov-muted); }
.replay-button { vertical-align: middle; }
.replay-button svg { width: 34px; height: 34px; }
.replay-button svg circle { fill: var(--tov-accent); }
.replay-button svg path { fill: var(--tov-sheet); stroke: none; }
.mobile.card, .mobile .card { font-size: 20px; }
.mobile .tov { margin: 0.4em auto; padding: 1em 1.05em 1.1em; border-radius: 14px; }
/* AnkiTov RTL scope (plan section 3.6) */
.card.ankitov-he { direction: rtl; text-align: right; }
.ankitov-he { direction: rtl; text-align: right; }
.ankitov-he .ltr { direction: ltr; unicode-bidi: isolate; }
.card.ankitov-ar { direction: rtl; text-align: right; }
.ankitov-ar { direction: rtl; text-align: right; }
.ankitov-ar .ltr { direction: ltr; unicode-bidi: isolate; }
"""


def _sheet(body: str) -> str:
    """T-274: every card renders inside one .tov sheet; data-tags drives the subject accent."""
    return '<div class="tov" data-tags="{{Tags}}">' + body + "</div>"


TYPEIN_QFMT = _sheet('<div class="tov-q">{{Front}}</div><div class="tov-type">{{type:Back}}</div>')


def _wrap(fmt: str, locale: str) -> str:
    """Per-locale template wrapper (plan section 3.6).

    RTL locales (he, ar): ``dir="rtl"`` + ``class="ankitov-<locale>"`` so the
    CSS scope applies even before the .card class is attached; formula spans
    stay LTR-isolated. LTR locales get no outer wrapper; every locale's
    card body sits in the T-274 .tov sheet (see _sheet).
    """
    if locale not in RTL_LOCALES:
        return fmt
    return f'<div dir="rtl" class="ankitov-{locale}">' + fmt + "</div>"


RTL_FIELD_LOCALES = {"he"}   # owner 2026-11-29: Hebrew deck fields are RTL

# Owner 2026-11-29: inside RTL decks, English reads LTR. A line (a field, or one
# <br>-separated segment of it) with Latin letters and no Hebrew/Arabic letters
# becomes its own left-aligned LTR block. In a mixed line, each stretch without
# Hebrew that holds Latin letters ("use (v)", "y = mx + b", an English example
# sentence) becomes ONE LTR isolate, trimmed of the surrounding guillemets,
# spaces and Hebrew-side punctuation; so brackets, formulas and the final "?"
# stay in place. Build time only: the source CSVs keep the plain text and
# strip_ltr_lines() is the exact inverse (used by the QA review merge).
LTR_OPEN = '<div dir="ltr" style="text-align: left;">'
ISO_OPEN = '<span dir="ltr">'
_BR_RE = re.compile(r"<br\s*/?>", re.I)
_LTR_BLOCK_RE = re.compile(re.escape(LTR_OPEN) + r"(.*?)</div>", re.S)
_ISO_RE = re.compile(re.escape(ISO_OPEN) + r"([^<]*)</span>")
_RTL_CHAR = r"֐-ۿ"
# tokens kept whole: entities (&gt;), cloze syntax, and T-236 sound refs — an
# isolated Latin stretch inside "[sound:file.mp3]" would break the literal
# [sound:...] syntax Anki requires, so refs must survive bidi isolation verbatim
_ATOM_RE = re.compile(r"&#?\w+;|\{\{c\d+::|::|\}\}|\[[^\]]*\]")
_TAG_RE = re.compile(r"(<[^>]+>)")
_PUA = 0xE000


def _is_ltr_line(seg: str) -> bool:
    text = _ATOM_RE.sub("", re.sub(r"<[^>]+>", "", seg))
    return bool(re.search(r"[A-Za-z]", text)) and not re.search(f"[{_RTL_CHAR}]", text)


def _isolate_text(text: str) -> str:
    atoms: list[str] = []
    def keep(m):
        atoms.append(m.group(0))
        return chr(_PUA + len(atoms) - 1)
    t = _ATOM_RE.sub(keep, text)
    is_open = lambda c: _PUA <= ord(c) < _PUA + len(atoms) and atoms[ord(c) - _PUA].startswith("{{")
    is_close = lambda c: _PUA <= ord(c) < _PUA + len(atoms) and atoms[ord(c) - _PUA] == "}}"
    out, pos = [], 0
    for m in re.finditer(f"[^{_RTL_CHAR}]+", t):
        st, en = m.start(), m.end()
        while st < en and not re.match(r"[A-Za-z0-9(\-−]", t[st]):
            st += 1
        while en > st and not re.match(r"[A-Za-z0-9)%]", t[en - 1]):
            en -= 1
        core = t[st:en]
        if not re.search(r"[A-Za-z]", core):
            continue
        if len(re.findall(r"[A-Za-z]{2,}", core)) >= 3 and en < m.end() and t[en] in ".!?":
            en += 1   # an English sentence keeps its own full stop
        while sum(map(is_open, t[st:en])) > sum(map(is_close, t[st:en])) and en < m.end() and is_close(t[en]):
            en += 1
        span = t[st:en]
        if sum(map(is_open, span)) != sum(map(is_close, span)):
            continue   # would cut through cloze syntax: leave to the bidi algorithm
        out += [t[pos:st], ISO_OPEN, span, "</span>"]
        pos = en
    out.append(t[pos:])
    return re.sub("[-]", lambda m: atoms[ord(m.group(0)) - _PUA], "".join(out))


def _isolate_runs(seg: str) -> str:
    parts = _TAG_RE.split(seg)
    return "".join(x if i % 2 else _isolate_text(x) for i, x in enumerate(parts))


def ltr_lines(field: str) -> str:
    if not re.search(r"[A-Za-z]", _ATOM_RE.sub("", re.sub(r"<[^>]+>", "", field))):
        return field
    out, prev_block = "", None
    for seg in _BR_RE.split(field):
        block = _is_ltr_line(seg)
        if prev_block is not None and not block and not prev_block:
            out += "<br>"
        out += f"{LTR_OPEN}{seg}</div>" if block else _isolate_runs(seg)
        prev_block = block
    return out


def strip_ltr_lines(field: str) -> str:
    """Inverse of ltr_lines() for fields whose only <br> spelling is '<br>'."""
    s = _ISO_RE.sub(r"\1", field)
    if LTR_OPEN not in s:
        return s
    s = _LTR_BLOCK_RE.sub(lambda m: "\x00" + m.group(1) + "\x00", s)
    return s.strip("\x00").replace("\x00\x00", "<br>").replace("\x00", "<br>")


def build_models(locale: str) -> dict:
    """Build the locale's three note models with that locale's fixed IDs.

    The he package carries dir="rtl" template wrappers + the .ankitov-he
    CSS scope (plan section 3.6); en keeps the original LTR models verbatim.
    """
    ids = MODEL_IDS[locale]
    wrap = lambda fmt: _wrap(fmt, locale)
    # Hebrew decks: the content fields are right-to-left in the Anki editor too (the
    # templates already render dir="rtl"); genanki defaults every field to rtl=False.
    rtl = locale in RTL_FIELD_LOCALES
    fld = lambda name: {"name": name, "rtl": True} if rtl else {"name": name}
    basic = genanki.Model(
        ids["basic"],
        NOTE_TYPE_NAMES["basic"],
        fields=[fld("Front"), fld("Back")],
        templates=[{
            "name": "AnkiTov Basic",
            "qfmt": wrap(_sheet('<div class="tov-q">{{Front}}</div>')),
            # Plan section 3.4: the rendered back repeats the full front question first.
            "afmt": wrap(_sheet('<div class="tov-q tov-q--recall">{{Front}}</div>'
                                '<hr id=answer><div class="tov-a">{{Back}}</div>')),
        }],
        css=SHARED_CSS,
    )
    cloze = genanki.Model(
        ids["cloze"],
        NOTE_TYPE_NAMES["cloze"],
        fields=[fld("Text"), fld("Back Extra")],
        templates=[{
            "name": "AnkiTov Cloze",
            "qfmt": wrap(_sheet('<div class="tov-q">{{cloze:Text}}</div>')),
            "afmt": wrap(_sheet('<div class="tov-q">{{cloze:Text}}</div>'
                                '{{#Back Extra}}<hr id=answer><div class="tov-extra">{{Back Extra}}</div>{{/Back Extra}}')),
        }],
        css=SHARED_CSS,
        model_type=genanki.Model.CLOZE,
    )
    typein = genanki.Model(
        ids["type_in"],
        NOTE_TYPE_NAMES["type_in"],
        fields=[fld("Front"), fld("Back")],
        templates=[{
            # Plan section 3.8: typed-answer input + inline diff grading.
            "name": "AnkiTov TypeIn",
            "qfmt": wrap(TYPEIN_QFMT),
            "afmt": wrap(_sheet('<div class="tov-q tov-q--recall">{{Front}}</div>'
                                '<hr id=answer><div class="tov-a">{{type:Back}}</div>')),
        }],
        css=SHARED_CSS,
    )
    return {"basic": basic, "cloze": cloze, "type_in": typein}


# ---------------------------------------------------------------------------
# Validation (plan sections 3.3-3.5, 3.8; R4, R5, R7). Fail loudly, never warn.
# ---------------------------------------------------------------------------
CONCEPT_RE = re.compile(r"^[a-z][a-z0-9-]*$")
# Phase A grade band (spec 2026-11-08 §9 Q3, owner correction 2026-11-11): 7-12 default.
# K-2 kept as the recorded exception for public-domain sight-word lists (Dolch/Fry).
# HE = higher-learning band (owner ruling 2026-12-22, T-332): post-secondary content
# (e.g. the neuroanatomy concepts deck) is not K-12 and must not carry a 7-12 tag.
ALLOWED_GRADES = {str(g) for g in range(7, 13)} | {"K", "1", "2", "HE"}
CLOZE_TAG_RE = re.compile(r"\{\{c(\d+)::")

# T-291: a word whose letters come from two scripts is generation corruption (`סкала`,
# `שמונהHis`). Greek+Latin is the one legitimate mix (formulas such as `πr²h`).
_SCRIPTS = ("LATIN", "GREEK", "CYRILLIC", "HEBREW", "ARABIC", "HANGUL", "CJK",
            "HIRAGANA", "KATAKANA", "DEVANAGARI")
# Japanese kana belong to the CJK family: mixed kanji+kana (and the U+30FC
# prolonged sound mark, named KATAKANA-...) is legitimate Japanese, not
# corruption (T-315 bug 5a — parity with scripts/qa/review_cards.py).
_SCRIPT_FAMILIES = {"HIRAGANA": "CJK", "KATAKANA": "CJK"}
_ALLOWED_MIXES = ({"LATIN", "GREEK"},)
# Hebrew points/cantillation and Arabic harakat: combining marks a student does not type.
_TYPEIN_STRIP = {"he": re.compile(r"[\u0591-\u05BD\u05BF\u05C1\u05C2\u05C4\u05C5\u05C7]"),
                 "ar": re.compile(r"[\u0610-\u061A\u064B-\u065F\u0670\u06D6-\u06ED]")}
TYPEIN_MAX_WORDS = 3


def _script(ch: str) -> str | None:
    name = unicodedata.name(ch, "")
    script = next((s for s in _SCRIPTS if name.startswith(s)), None)
    return _SCRIPT_FAMILIES.get(script, script) if script else None


def mixed_script_words(text: str) -> list[str]:
    bad = []
    for word in re.findall(r"\w+", text):
        scripts = {s for s in map(_script, word) if s}
        if len(scripts) > 1 and scripts not in _ALLOWED_MIXES:
            bad.append(word)
    return bad


def typein_answer(back: str, locale: str) -> str:
    """The string written into {{type:Back}}: Anki compares it exactly with what the
    student types, so vocalization marks a keyboard user never enters are stripped."""
    pattern = _TYPEIN_STRIP.get(locale)
    return pattern.sub("", back) if pattern else back



def validate_row(row: dict, seen: set, locale: str, directions: bool = False) -> None:
    nt = row["note_type"]
    concept = row["concept_id"]
    unit = row["unit"]
    grades = row["grades"].split()

    if nt not in ("basic", "cloze", "type_in"):
        raise SourceError(f"{concept}: bad note_type {nt!r}")
    if not CONCEPT_RE.match(concept):
        raise SourceError(f"bad concept_id {concept!r}")
    if concept in seen:
        raise SourceError(f"duplicate concept_id {concept!r} (R5: one concept, one note)")
    seen.add(concept)
    if not re.match(r"^\d{2}$", unit):
        raise SourceError(f"{concept}: unit must be two digits, got {unit!r}")
    # Grade band per spec 2026-11-08 §9 Q3 (owner correction 2026-11-11): the default is
    # the junior-high/high-school / bagrut-matriculation band, grades 7-12. K-2 is allowed
    # as the recorded exception for public-domain sight-word lists (Dolch/Fry); HE for
    # higher-learning content (owner ruling 2026-12-22, T-332).
    if not grades or any(g not in ALLOWED_GRADES for g in grades):
        raise SourceError(f"{concept}: grades must be in {sorted(ALLOWED_GRADES)}, got {grades!r}")

    for key in ("front", "back", "extra"):
        val = row[key]
        if "\n" in val or "\r" in val:
            raise SourceError(f"{concept}: newline in {key} (one-line rule)")
        if locale == "en" and not val.isascii():
            raise SourceError(f"{concept}: non-ASCII in {key} (en-US deck)")
        if "{{" in val and not (nt == "cloze" and key == "front"):
            raise SourceError(f"{concept}: template markup outside cloze Text field")
        # T-291: a leading/trailing space is the signature of a comma-split fragment.
        if val != val.strip():
            raise SourceError(f"{concept}: leading/trailing whitespace in {key} "
                              f"(comma-split fragment?): {val!r}")
        mixed = mixed_script_words(val)
        if mixed:
            raise SourceError(f"{concept}: mixed-script word in {key}: {mixed}")

    front, back, extra = row["front"], row["back"], row["extra"]
    if not front:
        raise SourceError(f"{concept}: empty front")

    if nt == "basic":
        if len(front) > 240:
            raise SourceError(f"{concept}: basic front {len(front)} > 240 chars")
        if len(back) > 400:
            raise SourceError(f"{concept}: basic back {len(back)} > 400 chars")
        if not back:
            raise SourceError(f"{concept}: empty basic back")
    elif nt == "cloze":
        tags = CLOZE_TAG_RE.findall(front)
        if tags != ["1"]:
            # Exactly one deletion, and it must be c1 (plan section 3.5).
            raise SourceError(f"{concept}: expected exactly one {{c1::}} deletion, got {tags}")
        rendered = re.sub(r"\{\{c1::(.*?)\}\}", r"\1", front)
        if len(rendered) > 120:
            raise SourceError(f"{concept}: rendered cloze text {len(rendered)} > 120 chars")
        if len(front) > 240:
            raise SourceError(f"{concept}: cloze Text {len(front)} > 240 chars")
        if len(extra) > 400:
            raise SourceError(f"{concept}: cloze extra {len(extra)} > 400 chars")
    else:  # type_in - plan section 3.8 limits
        if len(front) > 120:
            raise SourceError(f"{concept}: type-in front {len(front)} > 120 chars")
        if not back or len(back) > 60:
            raise SourceError(f"{concept}: type-in back must be 1-60 chars, got {len(back)}")
        if extra:
            raise SourceError(f"{concept}: type-in cards carry no extra line")
        if len(back.split()) > TYPEIN_MAX_WORDS or back.rstrip()[-1:] in (".", "!", "?"):
            raise SourceError(f"{concept}: type-in answer must be a term of at most "
                              f"{TYPEIN_MAX_WORDS} words, not a sentence: {back!r}")


def build_tags(concept: str, unit: str, grades: list, subject_tag: str,
               direction: str = "") -> list:
    tags = [subject_tag] + [f"grade::{g}" for g in grades] + [f"unit::{unit}"]
    if direction:
        if direction not in ("direction::en-he", "direction::he-en"):
            raise SourceError(f"{concept}: bad direction tag {direction!r} (R4)")
        tags.append(direction)
    for t in tags:
        if " " in t or not t.isascii():
            raise SourceError(f"{concept}: taxonomy tag violation {t!r} (R4)")
    return tags


def read_rows(csv_path: Path, directions: bool = False) -> list:
    with csv_path.open(newline="", encoding="utf-8") as fh:
        reader = csv.DictReader(fh)
        required = {"note_type", "concept_id", "unit", "grades", "front", "back", "extra"}
        if directions:
            required.add("direction")
        missing = required - set(reader.fieldnames or [])
        if missing:
            raise SourceError(f"{csv_path.name}: missing columns {sorted(missing)}")
        width = len(reader.fieldnames or [])
        rows = []
        for r in reader:
            # T-291: DictReader parks surplus fields under None and pads short rows with None.
            # Both mean an unquoted comma (or a cut row): refuse instead of guessing.
            if None in r or None in r.values():
                got = width + len(r.get(None) or []) - sum(1 for v in r.values() if v is None)
                raise SourceError(f"{csv_path.name}: line {reader.line_num} has {got} fields, "
                                  f"header has {width} (unquoted comma or truncated row)")
            rows.append(dict(r))
        return rows


def verify_apkg(path: Path, expected_cards: int, expected_models: list, locale: str = "en",
                expect_audio: bool = False) -> dict:
    """Independent check: reopen the .apkg and count what Anki would see.

    T-236: when expect_audio is set, every basic/cloze note must carry a
    [sound:] ref, type_in notes must carry none, and every referenced file
    must exist inside the package media with non-empty bytes. When unset,
    NO note may carry a sound ref (catches accidental scope leaks).
    """
    with zipfile.ZipFile(path) as zf:
        db_bytes = zf.read("collection.anki2")
        media_names: dict[str, str] = {}
        if expect_audio:
            media_doc = json.loads(zf.read("media"))
            # genanki writes {"0": "file.mp3", ...}; member "0" holds the bytes.
            media_names = {name: idx for idx, name in media_doc.items()}
            media_sizes = {name: len(zf.read(idx)) for name, idx in media_names.items()}
    tmp = Path(tempfile.mkdtemp()) / "collection.anki2"
    tmp.write_bytes(db_bytes)
    con = sqlite3.connect(str(tmp))
    notes = con.execute("SELECT count(*) FROM notes").fetchone()[0]
    cards = con.execute("SELECT count(*) FROM cards").fetchone()[0]
    note_rows = con.execute("SELECT mid, flds FROM notes").fetchall()
    (models_json,) = con.execute("SELECT models FROM col").fetchone()
    models_raw = json.loads(models_json)
    # genanki writes models as a JSON object keyed by model id (Anki schema);
    # accept a plain list too for safety.
    models_iter = models_raw.values() if isinstance(models_raw, dict) else models_raw
    model_names = sorted(m["name"] for m in models_iter)
    mid_to_name = {int(mid): m["name"] for mid, m in
                   ((k, v) for k, v in models_raw.items())} if isinstance(models_raw, dict) else {
        i["id"]: i["name"] for i in models_raw}
    typein_qfmt = None
    for m in models_iter:
        if m["name"] == NOTE_TYPE_NAMES["type_in"]:
            typein_qfmt = m["tmpls"][0]["qfmt"]
    con.close()
    tmp.unlink()
    if model_names != sorted(expected_models):
        raise RuntimeError(f"{path.name}: models in apkg are {model_names}, expected {expected_models}")
    if NOTE_TYPE_NAMES["type_in"] in expected_models:
        expected_typein = _wrap(TYPEIN_QFMT, locale)
        if typein_qfmt != expected_typein:
            raise RuntimeError(f"{path.name}: AnkiTovTypeIn qfmt is {typein_qfmt!r}, expected {expected_typein!r} (plan sections 3.8/3.6)")
    if locale in RTL_LOCALES:
        wrapper = f'<div dir="rtl" class="ankitov-{locale}">'
        for m in models_iter:
            if wrapper not in m["tmpls"][0]["qfmt"]:
                raise RuntimeError(f"{path.name}: {m['name']} question template missing dir=rtl wrapper (plan section 3.6)")
        if not any(f".ankitov-{locale}" in m.get("css", "") for m in models_iter):
            raise RuntimeError(f"{path.name}: no .ankitov-{locale} CSS scope in models (plan section 3.6)")
    if cards != expected_cards or notes != expected_cards:
        raise RuntimeError(f"{path.name}: apkg has notes={notes} cards={cards}, expected {expected_cards}")
    # T-236 audio contract: basic/cloze notes speak the term, type_in notes
    # never do (their term is the typed answer), and every referenced file
    # must ship inside the package.
    for mid, flds in note_rows:
        name = mid_to_name.get(int(mid), "")
        has_sound = "[sound:" in flds
        if expect_audio:
            if name == NOTE_TYPE_NAMES["type_in"] and has_sound:
                raise RuntimeError(f"{path.name}: type_in note carries a [sound:] ref (would corrupt {{type:Back}})")
            if name in (NOTE_TYPE_NAMES["basic"], NOTE_TYPE_NAMES["cloze"]) and not has_sound:
                raise RuntimeError(f"{path.name}: {name} note missing [sound:] ref (audio deck)")
        elif has_sound:
            raise RuntimeError(f"{path.name}: [sound:] ref in non-audio deck note")
    if expect_audio:
        for mid, flds in note_rows:
            for ref in re.findall(r"\[sound:([^\]]+)\]", flds):
                if ref not in media_names:
                    raise RuntimeError(f"{path.name}: [sound:{ref}] not in package media")
                if media_sizes.get(ref, 0) == 0:
                    raise RuntimeError(f"{path.name}: package media {ref} is empty")
    return {"notes": notes, "cards": cards}


def update_manifest(entry: dict) -> None:
    if MANIFEST_PATH.exists():
        doc = json.loads(MANIFEST_PATH.read_text(encoding="utf-8"))
    else:
        doc = {
            "schema_version": 2,
            "author_name": "AnkiTov Pilot Seed",
            "license": "TBC-OWNER-DECISION",
            "source_url": None,
            "decks": [],
        }
    # Manifest v2 (spec §8c control 5): every entry carries the rules_version
    # it was last audited under; schema_version rides along.
    doc["schema_version"] = 2
    doc["generated_at"] = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    decks = [d for d in doc["decks"]
             if not (d["locale"] == entry["locale"] and d["slug"] == entry["slug"])]
    decks.append(entry)
    decks.sort(key=lambda d: (d["locale"], d["slug"]))   # plan section 4: sorted by (locale, slug)
    doc["decks"] = decks
    MANIFEST_PATH.write_text(json.dumps(doc, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")


def build_deck(csv_path: Path, slug: str, locale: str, cfg: dict) -> tuple:
    """Build one .apkg from a source CSV; return (out, census, verify, entry, samples).

    Extracted from main() so tests can rebuild a deck deterministically and
    assert the GUID re-import contract (spec section 4.3) without touching
    the manifest.
    """
    models = build_models(locale)

    directions = cfg.get("directions_by_locale", {}).get(locale, cfg.get("directions", False))
    rows = read_rows(csv_path, directions)
    seen: set = set()
    audio = cfg.get("audio")  # T-236: e.g. "english-pronunciation"
    deck = genanki.Deck(
        cfg["deck_id"][locale], cfg["title"][locale], description=cfg["description"][locale]
    )
    census: Counter = Counter()
    samples = {}
    media: set[str] = set()
    for row in rows:
        nt = row["note_type"]
        validate_row(row, seen, locale, directions)
        if audio and nt != "type_in":
            # T-236: speak the English term. basic fronts show the term, so the
            # ref rides the question side; cloze deletions HIDE the term, so
            # the ref rides the answer side (Back Extra) — a question-side ref
            # would leak the answer. type_in cards get none (their term is the
            # typed answer; a ref there would also corrupt {{type:Back}}).
            try:
                term = term_for_audio(row)
            except ValueError as exc:
                raise SourceError(str(exc)) from exc
            fname = audio_filename(term)
            media.add(fname)
            ref = f" [sound:{fname}]"
            if nt == "cloze":
                row = {**row, "extra": (row["extra"] + ref).strip()}
            else:
                row = {**row, "front": (row["front"] + ref).strip()}
        direction = row.get("direction", "") if directions else ""
        if direction:
            direction = f"direction::{direction}"
        tags = build_tags(row["concept_id"], row["unit"], row["grades"].split(),
                          cfg["subject_tag"], direction)
        fields = [row["front"], row["extra"]] if nt == "cloze" else [row["front"], row["back"]]
        if nt == "type_in":
            fields[1] = typein_answer(fields[1], locale)
        if locale in RTL_FIELD_LOCALES:
            # type_in Back is the typed answer ({{type:Back}}): it must stay plain text.
            fields = [ltr_lines(f) if not (nt == "type_in" and i == 1) else f
                      for i, f in enumerate(fields)]
        # 2026-12-22 (neuroanatomy-terms): illustrations ride the fields as
        # <img src="...">; the referenced files must ship inside the package
        # media map, so collect them next to the audio cache names.
        for f in fields:
            for src in re.findall(r'<img[^>]+src="([^"]+)"', f, re.I):
                media.add(src)
        note = genanki.Note(
            model=models[nt],
            fields=fields,
            tags=tags,
            # Plan section 5: explicit GUID from concept_id + locale + slug
            # so rebuilds never duplicate notes on re-import.
            guid=genanki.guid_for(f"{row['concept_id']}|{locale}|{slug}"),
        )
        deck.add_note(note)
        census[nt] += 1
        samples.setdefault(nt, row)

    actual = {k: census.get(k, 0) for k in ("basic", "cloze", "type_in")}
    expected = cfg.get("expected_census_by_locale", {}).get(
        locale, cfg["expected_census"])
    if actual != expected:
        raise SourceError(f"{slug}/{locale}: census {actual} != plan target {cfg['expected_census']}")
    if sum(actual.values()) != len(rows):
        raise SourceError(f"{slug}/{locale}: census does not sum to row count")

    out = PACKAGES_DIR / f"{slug}-{locale}.apkg"
    out.parent.mkdir(parents=True, exist_ok=True)
    pkg = genanki.Package(deck)
    if media:
        paths = []
        for name in sorted(media):
            p = MEDIA_DIR / name
            if not p.is_file() or p.stat().st_size == 0:
                raise SourceError(
                    f"{slug}/{locale}: media cache missing {name} — audio: run "
                    "content/seed/tools/tts_english.py; images: place the file "
                    "under content/seed/media/")
            paths.append(str(p))
        pkg.media_files = paths
    pkg.write_to_file(str(out))

    expected_models = [NOTE_TYPE_NAMES[nt] for nt, count in actual.items() if count > 0]
    v = verify_apkg(out, len(rows), expected_models, locale, expect_audio=bool(audio))
    sha = hashlib.sha256(out.read_bytes()).hexdigest()
    entry = {
        "locale": locale,
        "slug": slug,
        "file": f"packages/{out.name}",
        "title": cfg["title"][locale],
        "card_count": v["cards"],
        "note_type_census": actual,
        "sha256": sha,
        "rtl": locale in RTL_LOCALES,
        "rules_version": _rules_version(),
    }
    if audio:
        entry["audio"] = audio
    return out, actual, v, entry, samples


def main(argv: list[str] | None = None) -> int:
    args = sys.argv[1:] if argv is None else argv
    only: set[str] = set()
    if args[:1] == ["--only"]:
        only = set(args[1:])
        if not only:
            print("usage: generate_decks.py [--only <slug-locale>...]", file=sys.stderr)
            return 2
    elif args:
        print("usage: generate_decks.py [--only <slug-locale>...]", file=sys.stderr)
        return 2
    csvs = sorted(SOURCES_DIR.glob("*.csv"))
    if only:
        # Rebuilds are not byte-stable: build (and rewrite manifest entries for) only these.
        unknown = only - {p.stem for p in csvs}
        if unknown:
            print(f"--only: no source CSV for {sorted(unknown)}", file=sys.stderr)
            return 2
        csvs = [p for p in csvs if p.stem in only]
    if not csvs:
        print("no source CSVs found under sources/", file=sys.stderr)
        return 1

    for csv_path in csvs:
        m = re.match(r"^([a-z0-9-]+)-([a-z]{2})\.csv$", csv_path.name)
        if not m:
            raise SourceError(f"unparseable source filename: {csv_path.name}")
        slug, locale = m.group(1), m.group(2)
        cfg = DECKS.get(slug)
        if cfg is None or locale not in cfg["title"]:
            raise SourceError(f"no deck config for {slug}/{locale}; add it to DECKS first")
        out, actual, v, entry, samples = build_deck(csv_path, slug, locale, cfg)
        update_manifest(entry)

        print(f"== {slug}/{locale} ==")
        print(f"  notes={v['notes']} cards={v['cards']} census={actual} (sum={sum(actual.values())})")
        print(f"  file: {out}")
        print(f"  sha256: {entry['sha256']}")
        for nt in ("basic", "cloze", "type_in"):
            s = samples.get(nt)
            if not s:
                continue
            tail = s["back"] or s["extra"]
            print(f"  sample {nt} [{s['concept_id']}]: front={s['front']!r} back={tail!r}")

    deck_count = len(json.loads(MANIFEST_PATH.read_text(encoding="utf-8"))["decks"])
    print(f"manifest: {MANIFEST_PATH} ({deck_count} deck entries, schema v2, rules v{_rules_version()})")
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (SourceError, RuntimeError) as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        sys.exit(1)
