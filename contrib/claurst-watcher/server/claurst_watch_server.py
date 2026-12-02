#!/usr/bin/env python3
"""claurst watcher: a small read-only web page listing live claurst processes.

For every running claurst process (any program named claurst*, stock or
not: TUI sessions, `claurst -p` runs of a benchmark harness, ...) it shows
the process id, user, working directory, command line and age, its latest
activity from the watcher log (written by the claurst-watcher plugin hooks:
session start, each tool call with its duration, sub-agent and session
stops), a tail of its recent events, and a tail of its output when its
stdout is a file. A stop button sends it a signal (TERM, INT or KILL). It
cannot message a process; that needs the in-process agent panel.

Python standard library only. Listens on 127.0.0.1 only (put it behind the
claurst web login with a reverse proxy). Pages: / and /agents (the same
page), /api/processes (JSON), POST /api/stop (JSON {pid, signal}, with the
page's X-Watcher-Token header).

usage: claurst_watch_server.py [--port 30010] [--log PATH] [--host 127.0.0.1]
"""
import argparse
import json
import os
import pwd
import secrets
import signal
import sys
import time
from collections import defaultdict, deque
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

EVENT_TAIL = 15        # recent events shown per process
OUTPUT_TAIL_LINES = 40  # lines of a file-backed stdout shown per process
LOG_SCAN_BYTES = 4 * 1024 * 1024  # how much of the log end is read per refresh
SIGNALS = {"TERM": signal.SIGTERM, "INT": signal.SIGINT, "KILL": signal.SIGKILL}


def default_log_path():
    explicit = os.environ.get("CLAURST_WATCH_LOG")
    if explicit:
        return explicit
    directory = os.environ.get("CLAURST_WATCH_DIR") or os.path.join(
        os.path.expanduser("~"), ".claurst", "watcher"
    )
    return os.path.join(directory, "events.jsonl")


# ---------------------------------------------------------------------------
# Processes
# ---------------------------------------------------------------------------

def _read(path, mode="rb"):
    try:
        with open(path, mode) as f:
            return f.read()
    except OSError:
        return None


def cmdline(pid):
    raw = _read("/proc/%d/cmdline" % pid)
    if not raw:
        return []
    return [a.decode("utf-8", "replace") for a in raw.split(b"\0") if a]


def is_claurst(args):
    return bool(args) and os.path.basename(args[0]).startswith("claurst")


def boot_time():
    for line in (_read("/proc/stat") or b"").decode().splitlines():
        if line.startswith("btime "):
            return int(line.split()[1])
    return 0


def started_at(pid, btime, hz):
    stat = (_read("/proc/%d/stat" % pid) or b"").decode("utf-8", "replace")
    try:
        fields = stat.rsplit(")", 1)[1].split()
        return btime + int(fields[19]) / hz
    except (IndexError, ValueError):
        return None


def owner(pid):
    try:
        return pwd.getpwuid(os.stat("/proc/%d" % pid).st_uid).pw_name
    except (OSError, KeyError):
        return "?"


def readlink(path):
    try:
        return os.readlink(path)
    except OSError:
        return None


def claurst_processes():
    """Running claurst processes: [{pid, user, cwd, cmd, started, stdout}]."""
    btime = boot_time()
    hz = os.sysconf("SC_CLK_TCK")
    out = []
    for name in os.listdir("/proc"):
        if not name.isdigit():
            continue
        pid = int(name)
        args = cmdline(pid)
        if not is_claurst(args):
            continue
        out.append({
            "pid": pid,
            "user": owner(pid),
            "cwd": readlink("/proc/%d/cwd" % pid),
            "cmd": " ".join(args)[:400],
            "started": started_at(pid, btime, hz),
            "stdout": readlink("/proc/%d/fd/1" % pid),
        })
    out.sort(key=lambda p: p.get("started") or 0)
    return out


def tail_file(path, lines):
    """The last `lines` lines of a regular file (bounded read)."""
    try:
        if not os.path.isfile(path):
            return None
        size = os.path.getsize(path)
        with open(path, "rb") as f:
            f.seek(max(0, size - 64 * 1024))
            data = f.read().decode("utf-8", "replace")
        return "\n".join(data.splitlines()[-lines:])
    except OSError:
        return None


# ---------------------------------------------------------------------------
# Watcher log
# ---------------------------------------------------------------------------

def read_events(path, max_bytes=LOG_SCAN_BYTES):
    """Events from the end of the log (and its rotated predecessor when the
    current file is short), oldest first. Bad lines are skipped."""
    chunks = []
    for candidate in (path + ".1", path):
        try:
            size = os.path.getsize(candidate)
        except OSError:
            continue
        with open(candidate, "rb") as f:
            f.seek(max(0, size - max_bytes))
            data = f.read()
            if size > max_bytes:
                data = data.split(b"\n", 1)[-1]  # drop the cut first line
            chunks.append(data)
    events = []
    for line in b"".join(chunks).decode("utf-8", "replace").splitlines():
        try:
            event = json.loads(line)
        except ValueError:
            continue
        if isinstance(event, dict):
            events.append(event)
    return events


def summarize(events):
    """Per pid: the latest activity, the recent events and the running tool.

    Tool durations pair each PostToolUse with the oldest open PreToolUse of
    the same session and tool."""
    per_pid = defaultdict(lambda: {"events": deque(maxlen=EVENT_TAIL), "sessions": set()})
    open_tools = defaultdict(deque)  # (session, tool) -> start times
    for e in events:
        pid = e.get("pid")
        if pid is None:
            continue
        info = per_pid[pid]
        if e.get("session_id"):
            info["sessions"].add(e["session_id"])
        key = (e.get("session_id"), e.get("tool"))
        if e.get("event") == "PreToolUse":
            open_tools[key].append(e.get("ts"))
            info["running_tool"] = {"tool": e.get("tool"), "since": e.get("ts"), "input": e.get("input")}
        elif e.get("event") == "PostToolUse":
            if open_tools[key]:
                started = open_tools[key].popleft()
                if isinstance(started, (int, float)) and isinstance(e.get("ts"), (int, float)):
                    e = dict(e, duration=round(e["ts"] - started, 2))
            running = info.get("running_tool")
            if running and running.get("tool") == e.get("tool"):
                info.pop("running_tool", None)
        elif e.get("event") in ("Stop", "SessionStart"):
            info.pop("running_tool", None)
        info["events"].append(e)
        info["last"] = e
    return per_pid


def describe(e):
    if not e:
        return "no activity logged (is the claurst-watcher plugin installed?)"
    event = e.get("event")
    if event == "PreToolUse":
        return "running %s %s" % (e.get("tool"), e.get("input") or "")
    if event == "PostToolUse":
        took = " (%ss)" % e["duration"] if "duration" in e else ""
        status = "failed" if e.get("is_error") else "done"
        return "%s %s%s" % (e.get("tool"), status, took)
    if event == "Stop":
        return "turn ended: %s" % (e.get("message") or "")
    if event == "SubagentStop":
        return "sub-agent finished: %s" % (e.get("message") or "")
    if event == "SessionStart":
        return "session started (%s)" % e.get("source", "")
    return event or "?"


def snapshot(log_path):
    now = time.time()
    per_pid = summarize(read_events(log_path))
    rows = []
    for p in claurst_processes():
        info = per_pid.get(p["pid"], {})
        last = info.get("last")
        output = tail_file(p["stdout"], OUTPUT_TAIL_LINES) if p.get("stdout") else None
        rows.append(dict(
            p,
            age=round(now - p["started"]) if p.get("started") else None,
            sessions=sorted(info.get("sessions", [])),
            activity=describe(last),
            last_ts=last.get("ts") if last else None,
            running_tool=info.get("running_tool"),
            events=list(info.get("events", [])),
            output=output,
        ))
    return {"now": now, "log": log_path, "processes": rows}


def stop_process(pid, sig_name):
    """Send a signal to a claurst process (never to anything else)."""
    sig = SIGNALS.get(str(sig_name).upper())
    if sig is None:
        return 400, "unknown signal %r (use TERM, INT or KILL)" % sig_name
    try:
        pid = int(pid)
    except (TypeError, ValueError):
        return 400, "bad pid"
    if not is_claurst(cmdline(pid)):
        return 404, "pid %d is not a running claurst process" % pid
    try:
        os.kill(pid, sig)
    except PermissionError:
        return 403, "not allowed to signal pid %d (another user's process?)" % pid
    except ProcessLookupError:
        return 404, "pid %d has exited" % pid
    return 200, "sent SIG%s to pid %d" % (str(sig_name).upper(), pid)


# ---------------------------------------------------------------------------
# HTTP
# ---------------------------------------------------------------------------

PAGE = """<!doctype html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>claurst agents</title>
<style>
:root { --bg:#fff; --fg:#1d1d1f; --dim:#6b6b70; --line:#e2e2e6; --card:#f7f7f9; --bad:#b3261e; --ok:#1e7d32; }
@media (prefers-color-scheme: dark) { :root { --bg:#151517; --fg:#ececf0; --dim:#9a9aa2; --line:#2c2c31; --card:#1d1d21; --bad:#ff7b72; --ok:#7ee787; } }
body { background:var(--bg); color:var(--fg); font:14px/1.45 system-ui, sans-serif; margin:0; padding:16px; }
h1 { font-size:18px; margin:0 0 4px; } .dim { color:var(--dim); }
.proc { border:1px solid var(--line); background:var(--card); border-radius:8px; padding:10px 12px; margin:12px 0; }
.head { display:flex; flex-wrap:wrap; gap:8px 16px; align-items:baseline; }
.pid { font-weight:600; } code, pre { font-family:ui-monospace, monospace; font-size:12px; }
pre { white-space:pre-wrap; word-break:break-word; margin:6px 0 0; max-height:260px; overflow:auto; }
button { font:inherit; padding:2px 10px; border-radius:6px; border:1px solid var(--line); background:var(--bg); color:var(--fg); cursor:pointer; }
button.kill { color:var(--bad); border-color:var(--bad); }
details summary { cursor:pointer; color:var(--dim); margin-top:6px; }
.err { color:var(--bad); } .ok { color:var(--ok); }
</style></head><body>
<h1>claurst agents</h1>
<div class="dim">Live claurst processes on this machine, refreshed every 3 s. Activity comes from the claurst-watcher plugin log <code id="log"></code>. Stop sends a signal; messaging needs the in-session agent panel.</div>
<div id="msg"></div>
<div id="list"></div>
<script>
const TOKEN = "__TOKEN__";
function esc(s) { return String(s ?? "").replace(/[&<>"']/g, c => ({"&":"&amp;","<":"&lt;",">":"&gt;",'"':"&quot;","'":"&#39;"}[c])); }
function ago(ts, now) { if (!ts) return ""; const s = Math.max(0, Math.round(now - ts)); return s < 60 ? s + "s ago" : s < 3600 ? Math.floor(s/60) + "m ago" : Math.floor(s/3600) + "h ago"; }
function dur(s) { if (s == null) return ""; return s < 60 ? s + "s" : s < 3600 ? Math.floor(s/60) + "m " + (s%60) + "s" : Math.floor(s/3600) + "h " + Math.floor((s%3600)/60) + "m"; }
async function stop(pid, sig) {
  if (!confirm("Send SIG" + sig + " to claurst pid " + pid + "?")) return;
  const r = await fetch("api/stop", {method:"POST", headers:{"Content-Type":"application/json","X-Watcher-Token":TOKEN}, body:JSON.stringify({pid, signal:sig})});
  const t = await r.json().catch(() => ({message: r.statusText}));
  document.getElementById("msg").innerHTML = '<p class="' + (r.ok ? "ok" : "err") + '">' + esc(t.message) + '</p>';
  refresh();
}
async function refresh() {
  let data;
  try { data = await (await fetch("api/processes")).json(); } catch (e) { document.getElementById("msg").innerHTML = '<p class="err">cannot reach the watcher</p>'; return; }
  document.getElementById("log").textContent = data.log;
  const list = document.getElementById("list");
  if (!data.processes.length) { list.innerHTML = '<p class="dim">No claurst processes are running.</p>'; return; }
  list.innerHTML = data.processes.map(p => {
    const events = p.events.slice().reverse().map(e => esc((e.time || "") + "  " + e.event + (e.tool ? " " + e.tool : "") + (e.duration != null ? " (" + e.duration + "s)" : "") + (e.input ? "  " + e.input : "") + (e.result ? "  -> " + e.result : "") + (e.message ? "  " + e.message : ""))).join("\\n");
    return '<div class="proc"><div class="head"><span class="pid">pid ' + p.pid + '</span><span>' + esc(p.user) + '</span><span class="dim">up ' + dur(p.age) + '</span><span class="dim">' + esc(p.cwd) + '</span>'
      + '<span><button onclick="stop(' + p.pid + ',\\'INT\\')">Interrupt</button> <button onclick="stop(' + p.pid + ',\\'TERM\\')">Stop</button> <button class="kill" onclick="stop(' + p.pid + ',\\'KILL\\')">Kill</button></span></div>'
      + '<div><code>' + esc(p.cmd) + '</code></div>'
      + '<div><b>' + esc(p.activity) + '</b> <span class="dim">' + ago(p.last_ts, data.now) + (p.sessions.length ? " · session " + esc(p.sessions[p.sessions.length-1]) : "") + '</span></div>'
      + (events ? '<details open><summary>recent events</summary><pre>' + events + '</pre></details>' : '')
      + (p.output != null ? '<details><summary>output (' + esc(p.stdout) + ')</summary><pre>' + esc(p.output) + '</pre></details>' : '')
      + '</div>';
  }).join("");
}
refresh(); setInterval(refresh, 3000);
</script></body></html>
"""


def make_handler(log_path, token):
    class Handler(BaseHTTPRequestHandler):
        server_version = "claurst-watcher/1.0"

        def log_message(self, fmt, *args):  # quiet access log
            pass

        def _send(self, code, body, ctype):
            data = body.encode("utf-8") if isinstance(body, str) else body
            self.send_response(code)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(data)))
            self.send_header("Cache-Control", "no-store")
            self.send_header("X-Content-Type-Options", "nosniff")
            self.end_headers()
            self.wfile.write(data)

        def _json(self, code, obj):
            self._send(code, json.dumps(obj), "application/json")

        def do_GET(self):
            path = self.path.split("?", 1)[0].rstrip("/") or "/"
            if path in ("/", "/agents"):
                self._send(200, PAGE.replace("__TOKEN__", token), "text/html; charset=utf-8")
            elif path.endswith("/api/processes"):
                self._json(200, snapshot(log_path))
            else:
                self._send(404, "not found", "text/plain")

        def do_POST(self):
            path = self.path.split("?", 1)[0]
            if not path.endswith("/api/stop"):
                return self._send(404, "not found", "text/plain")
            # The page's token: a cross-site form cannot send this header.
            if not secrets.compare_digest(self.headers.get("X-Watcher-Token", ""), token):
                return self._json(403, {"message": "missing or wrong X-Watcher-Token"})
            try:
                length = min(int(self.headers.get("Content-Length") or 0), 4096)
                body = json.loads(self.rfile.read(length) or b"{}")
            except ValueError:
                return self._json(400, {"message": "bad JSON"})
            code, message = stop_process(body.get("pid"), body.get("signal", "TERM"))
            self._json(code, {"message": message})

    return Handler


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--host", default="127.0.0.1", help="bind address (default 127.0.0.1)")
    ap.add_argument("--port", type=int, default=30010)
    ap.add_argument("--log", default=default_log_path(), help="watcher log (default: %(default)s)")
    args = ap.parse_args(argv)
    if args.host not in ("127.0.0.1", "::1", "localhost"):
        print("refusing to listen on %s: the watcher binds to loopback only" % args.host, file=sys.stderr)
        return 2
    token = secrets.token_urlsafe(24)
    server = ThreadingHTTPServer((args.host, args.port), make_handler(args.log, token))
    print("claurst watcher on http://%s:%d/ (log %s)" % (args.host, args.port, args.log), flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    return 0


if __name__ == "__main__":
    sys.exit(main())
