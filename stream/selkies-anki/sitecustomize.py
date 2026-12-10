import threading, time, traceback
def _log(m):
    try:
        with open("/tmp/sc.log","a") as f: f.write(str(m)+"\n")
    except Exception: pass
_log("sitecustomize loaded")
def _worker():
    import sys
    for _ in range(180):
        time.sleep(1)
        aqt = sys.modules.get("aqt")
        mw = getattr(aqt, "mw", None) if aqt else None
        if mw is not None and getattr(mw, "col", None) is not None:
            _log("mw ready")
            def go():
                try:
                    did=None
                    for d in mw.col.decks.all_names_and_ids():
                        if "English Vocabulary" in d.name:
                            did=d.id; break
                    _log("deck=%s"%did)
                    if did is not None:
                        mw.col.decks.select(did)
                        mw.moveToState("review")
                        _log("moved to review")
                    try:
                        mb = mw.form.menubar
                        _log("menubar height=%s (0 == hidden)" % mb.height())
                    except Exception:
                        _log("menubar check fail " + traceback.format_exc())
                    try:
                        from anki.lang import current_lang
                        _log("lang=%s" % current_lang)
                    except Exception:
                        _log("lang check fail " + traceback.format_exc())
                except Exception:
                    _log("go fail "+traceback.format_exc())
            try:
                mw.taskman.run_on_main(go)
                _log("scheduled via taskman")
            except Exception:
                _log("sched fail "+traceback.format_exc())
            return
threading.Thread(target=_worker, daemon=True).start()

# ── Crash traceback capture (2026-12-09) ──────────────────────────────────
# The seat's modal "Anki encountered a problem" dialog hid its traceback:
# s6 routes stderr to an unreadable log socket and the in-app crash hook
# leaves crash.log at 0 bytes. This wraps whatever excepthook is active
# (re-wrapping after aqt installs its own) and appends the traceback to a
# file inside the bind-mounted collection dir, host-readable at
# data/collections/<preview|students>/<id>/anki-crash-trace.log.
import sys
def _trace_log():
    return "/home/ubuntu/.local/share/Anki2/anki-crash-trace.log"

def _write_trace(text):
    try:
        with open(_trace_log(), "a") as f:
            f.write(text)
    except Exception:
        pass

_prev_hook = sys.excepthook

def _capturing_hook(t, v, tb, _chain_to=_prev_hook):
    _write_trace("".join(traceback.format_exception(t, v, tb)))
    try:
        _chain_to(t, v, tb)
    except Exception:
        pass

sys.excepthook = _capturing_hook

def _rewrap_worker():
    # aqt installs its own excepthook at import/startup; wrap it so the
    # dialog traceback also lands in our file.
    seen = sys.excepthook
    for _ in range(180):
        time.sleep(1)
        hook = sys.excepthook
        if hook is _capturing_hook:
            continue
        seen = hook

        def _capturing_hook2(t, v, tb, _chain_to=seen):
            _write_trace("".join(traceback.format_exception(t, v, tb)))
            try:
                _chain_to(t, v, tb)
            except Exception:
                pass

        sys.excepthook = _capturing_hook2
        if sys.modules.get("aqt") is not None:
            _write_trace("[capture] aqt excepthook wrapped at %s" % time.strftime("%F %T"))
            return

threading.Thread(target=_rewrap_worker, daemon=True).start()
