#!/usr/bin/env python3
"""AnkiTov kiosk watchdog.

Chromium is started with --remote-debugging-port=9222; this script asks it over
CDP what the page is showing and re-opens the drill link whenever the seat page
is denied or the stream dies.

Why this exists: drill seats are ephemeral (preview TTL ~120 s). When one is
reaped the kiosk stays parked on /seat/<port>/ with the old seat cookie. The
authz endpoint compares the cookie token against the LIVE seat on that port and
answers a hard 401 ("seat token required"/"no live seat on this port") — it does
NOT re-exchange. Only going back through /drill/<token> mints a fresh seat and
a fresh cookie, so without this watchdog the appliance is stuck until a human
intervenes.

Modes:
  (default)      loop forever, recovering as needed
  --once         single check, recover if needed, then exit
  --probe        print the current page state as JSON and exit
  --nav URL      navigate the page to URL and exit (manual/testing)
"""
import base64
import json
import os
import socket
import struct
import sys
import time
import urllib.request

CDP = "http://127.0.0.1:9222"
COOLDOWN = 90          # never re-drill more often than this (s)
INTERVAL = 20          # loop period (s)
STRIKES = 3            # consecutive bad checks before acting (non-denial)

STATE_JS = r"""(() => {
  const v = document.querySelector('video');
  // Selkies 2 websockets mode paints into an OffscreenCanvas
  // ("videoWorkerCanvas") whose context can't be getImageData'd directly, and
  // keeps a sibling "videoCanvas" that stays BLACK in this build — sampling
  // canvas[0] misreads a healthy seat as a blank screen (2026-12-09 mint
  // storm). Sample EVERY canvas >500px wide: direct getImageData first, and
  // when that fails (context transferred to offscreen), drawImage into a
  // throwaway canvas and read that. Report all samples.
  const samples = [];
  for (const c of document.querySelectorAll('canvas')) {
    if (c.width <= 500) continue;
    let px = null;
    try {
      const d = c.getContext('2d').getImageData(0, 0, c.width, c.height).data;
      px = d;
    } catch (e) {
      try {
        const t = document.createElement('canvas');
        t.width = c.width; t.height = c.height;
        const tc = t.getContext('2d');
        tc.drawImage(c, 0, 0);
        px = tc.getImageData(0, 0, t.width, t.height).data;
      } catch (e2) {
        samples.push({id: c.id, w: c.width, h: c.height,
                      err: String((e2 && e2.message) || e2)});
        continue;
      }
    }
    if (px) {
      let s = 0, s2 = 0, n = 0;
      for (let i = 0; i < px.length; i += 4 * 53) {
        const g = (px[i] + px[i + 1] + px[i + 2]) / 3;
        s += g; s2 += g * g; n++;
      }
      const m = s / n;
      samples.push({id: c.id, w: c.width, h: c.height,
                    mean: Math.round(m * 10) / 10,
                    sd: Math.round(Math.sqrt(Math.max(0, s2 / n - m * m)) * 10) / 10});
    }
  }
  // The informative sample = highest sd (blank canvases are all ~0).
  const px = samples.length
    ? samples.reduce((a, b) => ((b.sd || 0) > (a.sd || 0) ? b : a))
    : null;
  return {
    url: location.href,
    text: ((document.body && document.body.innerText) || '').slice(0, 400),
    vid: v ? {rs: v.readyState, ct: Math.round(v.currentTime * 10) / 10,
              err: v.error ? v.error.code : null} : null,
    px: px,
    all: samples
  };
})()"""


def http_json(path):
    with urllib.request.urlopen(CDP + path, timeout=8) as r:
        return json.load(r)


def page_target():
    for t in http_json("/json"):
        if t.get("type") == "page" and t.get("webSocketDebuggerUrl"):
            return t
    return None


def ws_connect(url):
    rest = url.split("ws://", 1)[1]
    hostport, path = rest.split("/", 1)
    host, port = hostport.split(":")
    key = base64.b64encode(os.urandom(16)).decode()
    s = socket.create_connection((host, int(port)), timeout=15)
    s.sendall(("GET /%s HTTP/1.1\r\nHost: %s\r\nUpgrade: websocket\r\n"
               "Connection: Upgrade\r\nSec-WebSocket-Key: %s\r\n"
               "Sec-WebSocket-Version: 13\r\n\r\n" % (path, hostport, key)).encode())
    buf = b""
    while b"\r\n\r\n" not in buf:
        chunk = s.recv(4096)
        if not chunk:
            raise RuntimeError("handshake closed")
        buf += chunk
    head, _, tail = buf.partition(b"\r\n\r\n")
    if b"101" not in head.split(b"\r\n")[0]:
        raise RuntimeError("ws handshake failed: %r" % head[:120])
    return s, tail


def send_text(s, obj):
    data = json.dumps(obj).encode()
    hdr = bytearray([0x81])
    n = len(data)
    if n < 126:
        hdr.append(0x80 | n)
    elif n < 65536:
        hdr.append(0x80 | 126)
        hdr += struct.pack(">H", n)
    else:
        hdr.append(0x80 | 127)
        hdr += struct.pack(">Q", n)
    mask = os.urandom(4)
    hdr += mask
    s.sendall(bytes(hdr) + bytes(b ^ mask[i % 4] for i, b in enumerate(data)))


def read_reply(s, tail, want_id, maxframes=200):
    buf = bytearray(tail)

    def need(n):
        while len(buf) < n:
            chunk = s.recv(65536)
            if not chunk:
                raise RuntimeError("ws closed")
            buf.extend(chunk)

    for _ in range(maxframes):
        need(2)
        b1, b2 = buf[0], buf[1]
        ln, off = b2 & 0x7F, 2
        if ln == 126:
            need(4)
            ln = struct.unpack(">H", bytes(buf[2:4]))[0]
            off = 4
        elif ln == 127:
            need(10)
            ln = struct.unpack(">Q", bytes(buf[2:10]))[0]
            off = 10
        need(off + ln)
        payload = bytes(buf[off:off + ln])
        del buf[:off + ln]
        op = b1 & 0x0F
        if op == 1:
            try:
                msg = json.loads(payload)
            except Exception:
                continue
            if msg.get("id") == want_id:
                return msg
        elif op == 8:
            raise RuntimeError("ws closed by peer")
    return {}


def _call(method, params=None, tid=1):
    tgt = page_target()
    if not tgt:
        return {}
    s, tail = ws_connect(tgt["webSocketDebuggerUrl"])
    try:
        send_text(s, {"id": tid, "method": method, "params": params or {}})
        return read_reply(s, tail, tid)
    finally:
        try:
            s.close()
        except Exception:
            pass


def probe():
    m = _call("Runtime.evaluate",
              {"expression": STATE_JS, "returnByValue": True})
    return (m.get("result", {}) or {}).get("result", {}).get("value")


def navigate(url):
    return bool(_call("Page.navigate", {"url": url}, tid=2))


def verdict(st):
    """(bad, why) for a probe result.

    Liveness comes from the CANVAS, not the <video> element. Selkies 2 in
    websockets mode paints decoded frames into a 2D canvas and never fills the
    <video>, so readyState stays 0 on a perfectly healthy stream. The old
    "video rs==0 => stream dead" rule declared every good seat dead and re-drove
    the drill link every COOLDOWN, reloading the page mid-card: on ybg-6 that
    looked exactly like the appliance coming up and going down again, and it
    happened 81 times in 2 hours while the stream was in fact fine
    (canvas mean 90.8, sigma 120.8).
    """
    if not st:
        return False, "no target"
    text = (st.get("text") or "").lower()
    url = st.get("url") or ""
    px = st.get("px")
    if "seat access" in text or "seat token" in text:
        return True, "denied"
    if "/seat/" not in url:
        return False, "not a seat page"
    if "waiting for stream" in text:
        return True, "no stream"
    if not px:
        return True, "no canvas"
    if px.get("err"):
        return True, "canvas unreadable"
    if (px.get("sd") if px.get("sd") is not None else 99) < 1.0:
        return True, "blank canvas"
    return False, "ok"


def recover(url, why):
    print("watch: recovering (%s) -> drill" % why, flush=True)
    try:
        navigate(url)
        return True
    except Exception as e:  # noqa: BLE001
        print("watch: navigate failed: %s" % e, flush=True)
        return False


def main():
    argv = sys.argv[1:]
    url = os.environ.get("ANKITOV_KIOSK_URL", "")
    if "--nav" in argv:
        target = argv[argv.index("--nav") + 1]
        print("nav:", target, "->", navigate(target))
        return
    if "--probe" in argv:
        print(json.dumps(probe(), indent=1))
        return
    once = "--once" in argv
    strikes = 0
    last_nav = 0.0
    prev = False
    grace = int(os.environ.get("ANKITOV_KIOSK_BOOT_GRACE", "300"))
    grace_deadline = time.time() + grace  # covers watchdog start + first nav
    graced = False
    while True:
        try:
            st = probe()
        except Exception as e:  # noqa: BLE001
            st = None
            print("watch: probe failed: %s" % e, flush=True)
        bad, why = verdict(st)
        if bad and not prev:
            print("watch: bad (%s) px=%s" % (why, json.dumps((st or {}).get("px"))),
                  flush=True)
        prev = bad
        # Boot grace: a drill seat's Anki takes 2-4 min to first paint under
        # load (pack imports + Qt init). Blank/no-stream during the grace
        # window must NOT count as stream death — acting on it re-mints the
        # seat before Anki ever paints, which under load loops forever
        # (2026-12-09 mint storm: new drill every ~3 min, load 7.86 on
        # hetzner). "denied" still acts immediately: it means a stale
        # cookie/port-recycle, which waiting cannot heal.
        if bad and why != "denied" and time.time() < grace_deadline:
            if not graced:
                print("watch: boot grace (%s) — waiting" % why, flush=True)
                graced = True
            strikes = 0
            if once:
                print(json.dumps({"state": st, "verdict": why, "grace": True}, indent=1))
                return
            time.sleep(INTERVAL)
            continue
        strikes = strikes + 1 if bad else 0
        need = 1 if why == "denied" else STRIKES
        if bad and strikes >= need and url and time.time() - last_nav > COOLDOWN:
            if recover(url, why):
                last_nav = time.time()
                strikes = 0
                grace_deadline = time.time() + grace
                graced = False
        if once:
            print(json.dumps({"state": st, "verdict": why, "acted": strikes == 0}, indent=1))
            return
        time.sleep(INTERVAL)


if __name__ == "__main__":
    main()
