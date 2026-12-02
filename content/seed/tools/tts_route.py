#!/usr/bin/env python3
"""Language-routed TTS over the OpenRouter speech endpoint.

Owner policy (2026-12-01): Kokoro-82M for every language it supports,
Gemini 3.8 Flash Lite TTS for every other language. Owner directive same
day: every voice male — ja/fr route to Gemini because Kokoro 1.0 has no
male voice for them (see KOKORO_VOICES comment).

Why: Kokoro bills ~$0.99 per 1M input characters with no output charge
(~$0.05 per audio hour). Gemini TTS bills its audio OUTPUT too ($6/1M audio
tokens for flash-lite, ~25 tokens per second of speech, ~$0.54 per audio
hour; the older flash tier was ~$0.81). Measured 2026-12-01 via
/api/v1/generation on the same 90-character sentence: flash $0.00161,
flash-lite $0.00106, kokoro $0.000089.

Every route returns mp3 bytes (mono, resampled to ``out_rate``). Callers
should key their caches on ``route(lang)`` (model + voice) so switching
models never reuses stale audio.

    python3 tts_route.py                      # print the routing table
    python3 tts_route.py he "שלום" out.mp3    # synthesize one clip
"""
from __future__ import annotations

import json
import os
import subprocess
import sys
import urllib.request
from dataclasses import dataclass

SPEECH_URL = "https://openrouter.ai/api/v1/audio/speech"

KOKORO = "hexgrad/kokoro-82m"
GEMINI_LITE = "google/gemini-3.8-flash-lite-tts"

# One male voice per language — owner directive 2026-12-01 (en first: af_heart
# → am_adam; remaining languages swapped same day). Each verified against
# OpenRouter on 2026-12-01 with male-register F0 (113–175 Hz). pt is Brazilian;
# pm_santa/em_santa avoided as novelty voices. Kokoro 1.0 has NO male voice for
# Japanese or French (ff_siwis is French's only voice, all 4 Japanese voices
# are female), so those two route to Gemini TTS with a male prebuilt voice —
# a deliberate deviation from the Kokoro-first cost policy below (Gemini audio
# output ~$0.54/audio hour is still trivial at term-clip scale).
KOKORO_VOICES = {
    "en": "am_adam",             # neutral tenor, F0 ~128 Hz
    "es": "em_alex",             # F0 ~133 Hz
    "hi": "hm_omega",            # F0 ~124 Hz
    "it": "im_nicola",           # F0 ~118 Hz
    "pt": "pm_alex",             # F0 ~133 Hz
    "zh": "zm_yunxi",            # conversational male, F0 ~175 Hz
}
# Languages with no Kokoro male voice → Gemini TTS, male prebuilt voice.
GEMINI_MALE_LANGS = {"ja", "fr"}
GEMINI_MALE_VOICE = "Charon"   # informative male, F0 ~113–125 Hz
GEMINI_VOICE = "Kore"          # remaining languages (de/ru/ar/he/…): female, not yet swapped


@dataclass(frozen=True)
class Route:
    model: str
    voice: str
    response_format: str   # what we request from OpenRouter
    pcm_rate: int | None   # set when the response is raw s16le PCM


def lang_code(lang: str) -> str:
    """'en-US' / 'pt_BR' / 'HE' -> 'en' / 'pt' / 'he'."""
    return lang.replace("_", "-").split("-")[0].strip().lower()


def route(lang: str) -> Route:
    code = lang_code(lang)
    if code in KOKORO_VOICES:
        return Route(KOKORO, KOKORO_VOICES[code], "mp3", None)
    voice = GEMINI_MALE_VOICE if code in GEMINI_MALE_LANGS else GEMINI_VOICE
    # Gemini TTS rejects mp3 requests (400); it returns 24 kHz mono s16le PCM.
    return Route(GEMINI_LITE, voice, "pcm", 24000)


def api_key() -> str:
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


def synthesize(text: str, lang: str, key: str, out_rate: int = 22050,
               instructions: str | None = None) -> bytes:
    """text -> mp3 bytes (mono, out_rate Hz) via the route for ``lang``.

    ``instructions`` (delivery style) is only sent on the Gemini route;
    Kokoro has no such parameter.
    """
    r = route(lang)
    payload = {"model": r.model, "input": text, "voice": r.voice,
               "response_format": r.response_format}
    if instructions and r.model == GEMINI_LITE:
        payload["instructions"] = instructions
    req = urllib.request.Request(
        SPEECH_URL, data=json.dumps(payload).encode("utf-8"), method="POST",
        headers={"Authorization": f"Bearer {key}",
                 "Content-Type": "application/json"},
    )
    with urllib.request.urlopen(req, timeout=120) as resp:
        audio = resp.read()
    if not audio:
        raise RuntimeError(f"{text[:40]!r}: empty audio from {r.model}")

    if r.pcm_rate:
        src = ["-f", "s16le", "-ar", str(r.pcm_rate), "-ac", "1"]
    else:
        src = ["-f", "mp3"]
    proc = subprocess.run(
        ["ffmpeg", "-hide_banner", "-loglevel", "error", *src, "-i", "pipe:0",
         "-ar", str(out_rate), "-ac", "1",
         "-codec:a", "libmp3lame", "-q:a", "4", "-f", "mp3", "pipe:1"],
        input=audio, capture_output=True,
    )
    if proc.returncode != 0 or not proc.stdout:
        raise RuntimeError(f"{text[:40]!r}: ffmpeg failed: "
                           f"{proc.stderr.decode(errors='replace')[:300]}")
    return proc.stdout


if __name__ == "__main__":
    if len(sys.argv) == 1:
        for code in sorted(KOKORO_VOICES):
            print(f"{code}: {route(code)}")
        print(f"*  (any other language): {route('xx')}")
    elif len(sys.argv) == 4:
        _, lang, text, out = sys.argv
        with open(out, "wb") as fh:
            fh.write(synthesize(text, lang, api_key()))
        print(f"{out}: {route(lang).model} / {route(lang).voice}")
    else:
        raise SystemExit(__doc__)
