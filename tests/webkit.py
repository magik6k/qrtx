#!/usr/bin/env python3
"""Pair two real qrtx devices from a WebKit browser (WebKitGTK), then have the
page itself receive something, to catch Safari-engine problems that
Chromium-based e2e tests miss.

    xvfb-run -a python3 tests/webkit.py path/to/qrtx [--relaydots]

Needs PyGObject with WebKit2 4.1 (webkit2gtk-4.1) and network access to the
n0 relays. Prints the page state as it changes and the Diagnostics log at the end.
"""
import functools
import http.server
import json
import os
import re
import subprocess
import sys
import threading
import time

import gi

gi.require_version("Gtk", "3.0")
gi.require_version("WebKit2", "4.1")
from gi.repository import GLib, Gtk, WebKit2  # noqa: E402

SITE = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "site")
QRTX = os.path.abspath(sys.argv[1] if len(sys.argv) > 1 else "target/release/qrtx")
RELAYDOTS = "--relaydots" in sys.argv
TIMEOUT = 120
TEXT = "line one\n\tżółć 🦀\n"
PAGE_STATE = {
    "pair": "JSON.stringify(window.qrtx ? {phase: qrtx.state.phase, slots: qrtx.state.slots.map(s => [s.status, s.error || ''])} : null)",
    "receive": """JSON.stringify(window.qrtx ? {
        phase: qrtx.state.phase, ticket: qrtx.state.code?.ticket,
        received: qrtx.state.received.map(r => [r.path, r.text ?? null]),
        message: document.querySelector('#message').textContent,
    } : null)""",
}


class Handler(http.server.SimpleHTTPRequestHandler):
    extensions_map = {**http.server.SimpleHTTPRequestHandler.extensions_map, ".wasm": "application/wasm"}

    def log_message(self, *args):
        pass


def serve():
    httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), functools.partial(Handler, directory=SITE))
    threading.Thread(target=httpd.serve_forever, daemon=True).start()
    return f"http://127.0.0.1:{httpd.server_address[1]}/"


def start_device(name, site):
    env = {**os.environ, "QRTX_SITE": site, "QRTX_NAME": name}
    p = subprocess.Popen([QRTX, "pipe"], env=env, stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    p.stdin.close()
    buf = b""
    deadline = time.time() + 30
    while time.time() < deadline:
        buf += p.stderr.read1(4096)
        m = re.search(rb"(https?://\S+#Q1\S+)", buf)
        if m:
            threading.Thread(target=lambda: p.stderr.read(), daemon=True).start()
            return p, m.group(1).decode()
    raise SystemExit(f"{name} printed no code:\n{buf.decode(errors='replace')}")


def main():
    site = serve()
    a, url_a = start_device("wk-a", site)
    b, url_b = start_device("wk-b", site)
    page_url = url_a.replace(site, site + ("?relaydots" if RELAYDOTS else ""), 1)
    print(f"site {site}; opening the first code in WebKit {WebKit2.get_major_version()}.{WebKit2.get_minor_version()}{' (relaydots)' if RELAYDOTS else ''}")

    win = Gtk.Window()
    view = WebKit2.WebView()
    view.get_settings().set_enable_write_console_messages_to_stdout(False)
    win.add(view)
    win.set_default_size(420, 900)
    win.show_all()
    view.load_uri(page_url)

    started = time.time()
    state = {"stage": "pair", "added": False, "last": None, "result": 1}

    def js(script, then=None):
        def done(v, res):
            try:
                value = v.evaluate_javascript_finish(res)
                out = value.to_string() if value is not None else None
            except GLib.Error as e:
                out = f"<js error: {e.message}>"
            if then:
                then(out)
        view.evaluate_javascript(script, -1, None, None, None, done)

    sender = None

    def start_receiving():
        """Second part: the page shows a code, and `qrtx send --connect` uses it."""
        print("now receiving in the page")
        state.update(stage="receive", last=None)
        view.load_uri("about:blank")
        GLib.timeout_add(300, lambda: view.load_uri(site + ("?relaydots" if RELAYDOTS else "") + "#recv"))

    def poll_receiving(s):
        nonlocal sender
        page = json.loads(s) if s and s.startswith("{") else {}
        if page.get("ticket") and sender is None:
            args = [QRTX, "send", "--connect", page["ticket"], "-t", TEXT, __file__]
            sender = subprocess.Popen(args, stdin=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        if page.get("phase") == "done":
            got = page["received"]
            want = [["snippet.txt", TEXT], [os.path.basename(__file__), None]]
            ok = got == want and sender.wait(10) == 0
            print("received as sent" if ok else f"WRONG: got {got}, sender exited {sender.poll()}")
            finish(0 if ok else 1)
        elif page.get("phase") == "failed":
            finish(1)

    def finish(code):
        state["stage"] = "finished"
        state["result"] = code
        def show(log):
            print("\n===== Diagnostics log =====")
            print(log)
            Gtk.main_quit()
        js("document.querySelector('#diag-log').textContent", show)

    def poll():
        if state["stage"] == "finished":
            return False
        if time.time() - started > TIMEOUT:
            print("TIMEOUT")
            finish(1)
            return False
        if state["stage"] == "pair" and not state["added"] and time.time() - started > 3:
            state["added"] = True
            js(f"window.qrtx && window.qrtx.addTicket({url_b!r})")

        def got(s):
            if s and s != state["last"]:
                print(f"{time.time() - started:6.1f}s {s}")
                state["last"] = s
            if state["stage"] == "receive":
                poll_receiving(s)
            elif state["stage"] == "pair" and s and '"phase":"done"' in s:
                start_receiving()
            elif state["stage"] == "pair" and s and '"phase":"failed"' in s:
                finish(1)
        js(PAGE_STATE[state["stage"]], got)
        return True

    GLib.timeout_add(1000, poll)
    Gtk.main()
    for p in (a, b):
        p.kill()
    sys.exit(state["result"])


main()
