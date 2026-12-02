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

Python standard library only. It is meant to sit behind the claurst web
login (a reverse proxy) and never exposes an unauthenticated control
surface:

- Default: it listens on a Unix socket (mode 0660 by default) that only
  its owner and group (the proxy) can connect to.
- TCP (--port, loopback only) needs --auth-file: every request must carry
  the secret in X-Watcher-Auth (the proxy injects it); compared in constant
  time. Without it the server refuses to start.
- The Host header must be a loopback name with the port, or a --proxy-host.
- Signals go only to processes that are claurst at the moment of the kill
  (checked through a pidfd), and only to the server's own user unless
  --allow-other-users is given.
- Several web users (--user-map FILE with --user-header, default
  X-Remote-User, set by the proxy from its login): each web user sees and
  stops only the processes of the unix user the map gives them; admin
  entries ("*") see all. A request without the header, or from a web user
  not in the map, is refused. The header is only as trustworthy as the
  clients that can connect, so a user map needs --auth-file (only the proxy
  knows the secret), or a socket only root can reach: the server runs as
  root and the socket is 0600, or 0660 with a dedicated --socket-group.
- Log files are read only when they are regular files owned by the uid in
  their name (events-<uid>.jsonl), opened without following symlinks, and
  an event is attached only to a process of the user whose file holds it.

Pages: / and /agents (the same page), /api/processes (JSON), POST /api/stop
(JSON {pid, signal}, with the page's X-Watcher-Token header).

usage: claurst_watch_server.py [--socket PATH [--socket-mode 0660]]
                               [--port N --auth-file FILE [--host 127.0.0.1|::1]]
                               [--proxy-host NAME]... [--log-dir DIR]
                               [--allow-other-users]
                               [--user-map FILE [--user-header X-Remote-User]]
"""
import argparse
import glob
import grp
import json
import re
import os
import pwd
import secrets
import signal
import socket
import socketserver
import stat
import sys
import time
from collections import defaultdict, deque
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

EVENT_TAIL = 15        # recent events shown per process
OUTPUT_TAIL_LINES = 40  # lines of a file-backed stdout shown per process
LOG_SCAN_BYTES = 4 * 1024 * 1024  # how much of the log end is read per refresh
SIGNALS = {"TERM": signal.SIGTERM, "INT": signal.SIGINT, "KILL": signal.SIGKILL}
MAX_BODY = 4096  # largest POST body accepted


def default_log_dir():
    return os.environ.get("CLAURST_WATCH_DIR") or os.path.join(
        os.path.expanduser("~"), ".claurst", "watcher"
    )


def default_socket_path():
    runtime = os.environ.get("XDG_RUNTIME_DIR")
    if runtime:
        return os.path.join(runtime, "claurst-watcher.sock")
    return os.path.join(default_log_dir(), "watcher.sock")


def log_files(log_dir, extra=()):
    """The hook logs to read: every user's events-<uid>.jsonl (and the
    rotated .1) in the log directory, plus explicitly named files."""
    files = sorted(glob.glob(os.path.join(log_dir, "events*.jsonl.1")))
    files += sorted(glob.glob(os.path.join(log_dir, "events*.jsonl")))
    for path in extra:
        files += [path + ".1", path]
    return files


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


def owner_uid(pid):
    try:
        return os.stat("/proc/%d" % pid).st_uid
    except OSError:
        return None


def user_name(uid):
    try:
        return pwd.getpwuid(uid).pw_name
    except (KeyError, TypeError):
        return "?"


def owner(pid):
    return user_name(owner_uid(pid))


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
        uid = owner_uid(pid)
        out.append({
            "pid": pid,
            "uid": uid,
            "user": user_name(uid),
            "cwd": readlink("/proc/%d/cwd" % pid),
            "cmd": " ".join(args)[:400],
            "started": started_at(pid, btime, hz),
            "stdout": readlink("/proc/%d/fd/1" % pid),  # shown only
        })
    out.sort(key=lambda p: p.get("started") or 0)
    return out


def tail_stdout(pid, lines):
    """The last `lines` lines of the process's stdout when it is a regular
    file. /proc/<pid>/fd/1 is opened itself (the real stdout inode, with the
    kernel's access check), never the path it resolves to, which another
    user could swap for a symlink."""
    try:
        fd = os.open("/proc/%d/fd/1" % pid,
                     os.O_RDONLY | os.O_NONBLOCK | os.O_NOCTTY | os.O_CLOEXEC)
    except OSError:
        return None
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            return None
        os.lseek(fd, max(0, st.st_size - 64 * 1024), os.SEEK_SET)
        data = os.read(fd, 64 * 1024).decode("utf-8", "replace")
        return "\n".join(data.splitlines()[-lines:])
    except OSError:
        return None
    finally:
        os.close(fd)


# ---------------------------------------------------------------------------
# Watcher log
# ---------------------------------------------------------------------------

READ_FLAGS = (os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_NOCTTY
              | getattr(os, "O_CLOEXEC", 0))
UID_IN_NAME = re.compile(r"^events-(\d+)\.jsonl(\.1)?$")


def expected_owner(path):
    """The uid that must own a log: the one in its name (events-<uid>.jsonl),
    else the server's own user (an explicitly named or legacy file)."""
    m = UID_IN_NAME.match(os.path.basename(path))
    return int(m.group(1)) if m else os.getuid()


def read_log_tail(path, max_bytes):
    """(owner uid, the last `max_bytes` of the file) when `path` is a regular
    file owned by its expected owner, opened without following a symlink
    and without blocking on a FIFO; None otherwise."""
    try:
        fd = os.open(path, READ_FLAGS)
    except OSError:
        return None
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode) or st.st_uid != expected_owner(path):
            return None
        size = st.st_size
        os.lseek(fd, max(0, size - max_bytes), os.SEEK_SET)
        parts, left = [], min(size, max_bytes)
        while left > 0:
            chunk = os.read(fd, min(left, 1 << 20))
            if not chunk:
                break
            parts.append(chunk)
            left -= len(chunk)
        data = b"".join(parts)
        if size > max_bytes:
            data = data.split(b"\n", 1)[-1]  # drop the cut first line
        return st.st_uid, data
    except OSError:
        return None
    finally:
        os.close(fd)


def read_events(paths, max_bytes=LOG_SCAN_BYTES):
    """Events from the end of each log file (rotated ones first), sorted by
    time, each tagged with the uid owning its file (`_uid`). Bad lines and
    unsafe files are skipped."""
    events = []
    for candidate in paths:
        got = read_log_tail(candidate, max_bytes)
        if got is None:
            continue
        uid, data = got
        for line in data.decode("utf-8", "replace").splitlines():
            try:
                event = json.loads(line)
            except ValueError:
                continue
            if isinstance(event, dict):
                event["_uid"] = uid
                events.append(event)
    events.sort(key=lambda e: e.get("ts") if isinstance(e.get("ts"), (int, float)) else 0)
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


def snapshot(log_dir, extra_logs=(), visible_uid=None):
    """The page's data. `visible_uid` limits it to one unix user's processes
    (a mapped web user); None shows all."""
    now = time.time()
    processes = [p for p in claurst_processes()
                 if visible_uid is None or p.get("uid") == visible_uid]
    events = read_events(log_files(log_dir, extra_logs))
    # An event counts only for a process of the user whose file holds it
    # (or root's): nobody can write activity into another user's row.
    owners = {p["pid"]: p.get("uid") for p in processes}
    events = [e for e in events
              if e.get("pid") in owners and e.get("_uid") in (owners[e.get("pid")], 0)]
    per_pid = summarize(events)
    rows = []
    for p in processes:
        info = per_pid.get(p["pid"], {})
        last = info.get("last")
        output = tail_stdout(p["pid"], OUTPUT_TAIL_LINES)
        rows.append(dict(
            p,
            age=round(now - p["started"]) if p.get("started") else None,
            sessions=sorted(info.get("sessions", [])),
            activity=describe(last),
            last_ts=last.get("ts") if last else None,
            running_tool=info.get("running_tool"),
            events=[{k: v for k, v in e.items() if k != "_uid"} for e in info.get("events", [])],
            output=output,
        ))
    return {"now": now, "log": log_dir, "processes": rows}


def is_claurst_process(pid):
    """`True` when pid runs a claurst program now: its executable or its
    argv[0] is named claurst*."""
    exe = readlink("/proc/%d/exe" % pid)
    if exe and os.path.basename(exe.replace(" (deleted)", "")).startswith("claurst"):
        return True
    return is_claurst(cmdline(pid))


def stop_process(pid, sig_name, allow_other_users=False, only_uid=None):
    """Send a signal to a claurst process (never to anything else). The
    process is pinned with a pidfd first, so the checks (still claurst,
    owner) and the signal refer to the same process even if the pid is
    reused meanwhile."""
    sig = SIGNALS.get(str(sig_name).upper())
    if sig is None:
        return 400, "unknown signal %r (use TERM, INT or KILL)" % sig_name
    if isinstance(pid, bool) or not isinstance(pid, int) or pid <= 1:
        return 400, "bad pid"
    pidfd = None
    if hasattr(os, "pidfd_open"):
        try:
            pidfd = os.pidfd_open(pid)
        except ProcessLookupError:
            return 404, "pid %d has exited" % pid
        except OSError:
            pidfd = None
    try:
        if not is_claurst_process(pid):
            return 404, "pid %d is not a running claurst process" % pid
        try:
            uid = os.stat("/proc/%d" % pid).st_uid
        except OSError:
            return 404, "pid %d has exited" % pid
        if only_uid is not None:
            # A mapped web user: only their unix user's processes.
            if uid != only_uid:
                return 403, "pid %d is not one of your processes" % pid
        elif uid != os.getuid() and not allow_other_users:
            return 403, "pid %d belongs to another user (start the server with --allow-other-users to allow that)" % pid
        try:
            if pidfd is not None and hasattr(signal, "pidfd_send_signal"):
                signal.pidfd_send_signal(pidfd, sig)
            else:
                os.kill(pid, sig)
        except PermissionError:
            return 403, "not allowed to signal pid %d" % pid
        except ProcessLookupError:
            return 404, "pid %d has exited" % pid
    finally:
        if pidfd is not None:
            os.close(pidfd)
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


ADMIN = "*"


def read_user_map(path):
    """web user -> unix user name (or "*" for an admin who sees all), from a
    file of "web_user unix_user" lines (# comments). The file must not be
    writable by group or others. Unix users must exist."""
    st = os.stat(path)
    if st.st_mode & 0o022:
        raise SystemExit("refusing %s: the user map must not be writable by group or others" % path)
    mapping = {}
    with open(path, encoding="utf-8") as f:
        for number, line in enumerate(f, 1):
            line = line.split("#", 1)[0].strip()
            if not line:
                continue
            parts = line.split()
            if len(parts) != 2:
                raise SystemExit("%s:%d: expected 'web_user unix_user' (or 'web_user *')" % (path, number))
            web, unix = parts
            if unix != ADMIN:
                try:
                    pwd.getpwnam(unix)
                except KeyError:
                    raise SystemExit("%s:%d: no unix user %r" % (path, number, unix))
            mapping[web] = unix
    if not mapping:
        raise SystemExit("refusing %s: the user map is empty" % path)
    return mapping


def make_handler(log_dir, token, auth_secret=None, allowed_hosts=(), allow_other_users=False,
                 extra_logs=(), user_map=None, user_header="X-Remote-User"):
    """The request handler. `token` guards POST against cross-site requests
    (the page carries it); `auth_secret`, when set, must be in every
    request's X-Watcher-Auth header (injected by the proxy); the Host
    header must be one of `allowed_hosts`. With `user_map` (web user ->
    unix user or "*"), every request must name its web user in
    `user_header` (set by the proxy) and sees only that unix user's
    processes."""
    allowed = {h.lower() for h in allowed_hosts}

    class Handler(BaseHTTPRequestHandler):
        server_version = "claurst-watcher/1.0"

        def log_message(self, fmt, *args):  # quiet access log
            pass

        def address_string(self):  # Unix sockets have no client address
            return "local"

        def _authorized(self):
            """Host and auth checks for every request; answers itself when
            refused."""
            host = (self.headers.get("Host") or "").strip().lower()
            if host not in allowed:
                self._json(403, {"message": "host not allowed"})
                return False
            if auth_secret is not None and not secrets.compare_digest(
                self.headers.get("X-Watcher-Auth", "").encode(), auth_secret.encode()
            ):
                self._json(401, {"message": "missing or wrong X-Watcher-Auth"})
                return False
            if user_map is not None:
                web_user = (self.headers.get(user_header) or "").strip()
                if not web_user:
                    self._json(403, {"message": "no %s header (multi-user mode needs the proxy to send it)" % user_header})
                    return False
                unix = user_map.get(web_user)
                if unix is None:
                    self._json(403, {"message": "web user %r is not in the user map" % web_user})
                    return False
                if unix == ADMIN:
                    self.visible_uid = None
                else:
                    try:
                        self.visible_uid = pwd.getpwnam(unix).pw_uid
                    except KeyError:
                        self._json(403, {"message": "unix user %r no longer exists" % unix})
                        return False
            else:
                self.visible_uid = None
            return True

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
            if not self._authorized():
                return
            path = self.path.split("?", 1)[0].rstrip("/") or "/"
            if path in ("/", "/agents"):
                # The stop token goes only to authorized requests.
                self._send(200, PAGE.replace("__TOKEN__", token), "text/html; charset=utf-8")
            elif path.endswith("/api/processes"):
                self._json(200, snapshot(log_dir, extra_logs, self.visible_uid))
            else:
                self._send(404, "not found", "text/plain")

        def do_POST(self):
            if not self._authorized():
                return
            path = self.path.split("?", 1)[0]
            if not path.endswith("/api/stop"):
                return self._send(404, "not found", "text/plain")
            # The page's token: a cross-site form cannot send this header.
            if not secrets.compare_digest(self.headers.get("X-Watcher-Token", "").encode(), token.encode()):
                return self._json(403, {"message": "missing or wrong X-Watcher-Token"})
            try:
                length = int(self.headers.get("Content-Length") or 0)
            except ValueError:
                return self._json(400, {"message": "bad Content-Length"})
            if length < 0:
                return self._json(400, {"message": "bad Content-Length"})
            if length > MAX_BODY:
                return self._json(413, {"message": "body too large"})
            try:
                body = json.loads(self.rfile.read(length) or b"{}")
            except ValueError:
                return self._json(400, {"message": "bad JSON"})
            if not isinstance(body, dict):
                return self._json(400, {"message": "the body must be a JSON object"})
            if user_map is not None:
                # The map decides: a mapped user stops their unix user's
                # processes, an admin any claurst process.
                code, message = stop_process(
                    body.get("pid"), body.get("signal", "TERM"),
                    allow_other_users=self.visible_uid is None, only_uid=self.visible_uid)
            else:
                code, message = stop_process(body.get("pid"), body.get("signal", "TERM"), allow_other_users)
            self._json(code, {"message": message})

    return Handler


class UnixHTTPServer(socketserver.ThreadingMixIn, socketserver.UnixStreamServer):
    daemon_threads = True


class IPv6HTTPServer(ThreadingHTTPServer):
    address_family = socket.AF_INET6


def read_secret(path):
    """The auth secret from a file only its owner can read."""
    st = os.stat(path)
    if st.st_mode & 0o077:
        raise SystemExit("refusing %s: the auth file must not be readable by group or others (chmod 600)" % path)
    with open(path, encoding="utf-8") as f:
        secret = f.read().strip()
    if len(secret) < 16:
        raise SystemExit("refusing %s: the secret must be at least 16 characters" % path)
    return secret


# Groups shared by many accounts or services: never a "dedicated" socket
# group for the user-map mode.
SHARED_GROUPS = {"users", "www-data", "nginx", "http", "nogroup", "nobody", "staff",
                 "wheel", "sudo", "adm", "admin", "daemon", "systemd-journal"}


def check_dedicated_group(name):
    """The gid of `name` when it is a group fit to guard a user-map socket:
    it exists, is not a shared system group, and is nobody's primary group
    except root's. SystemExit otherwise."""
    try:
        group = grp.getgrnam(name)
    except KeyError:
        raise SystemExit("refusing --socket-group %s: no such group" % name)
    if name in SHARED_GROUPS:
        raise SystemExit("refusing --socket-group %s: a shared group; create a dedicated one "
                         "(e.g. claurstwatch) with only the proxy's user in it" % name)
    primary = [p.pw_name for p in pwd.getpwall() if p.pw_gid == group.gr_gid and p.pw_uid != 0]
    if primary:
        raise SystemExit("refusing --socket-group %s: it is the primary group of %s; use a "
                         "dedicated group" % (name, ", ".join(sorted(primary))))
    return group.gr_gid


def check_user_map_trust(args, secret):
    """--user-map trusts the web-user header, so only the proxy may be able
    to send requests: with --auth-file the secret proves it; without one
    the socket must be reachable by root only (server running as root,
    socket 0600, or 0660 with a dedicated --socket-group). Returns the
    socket group's gid to apply, or None."""
    if secret is not None:
        return None
    mode_bits = int(args.socket_mode, 8)
    if args.port is not None:
        raise SystemExit("refusing --user-map over TCP without --auth-file")
    if os.geteuid() != 0:
        raise SystemExit(
            "refusing --user-map without --auth-file: anyone who can reach the socket could claim "
            "any web user. Give --auth-file (the proxy sends the secret in X-Watcher-Auth), or run "
            "the server as root with --socket-mode 0600 (or 0660 and a dedicated --socket-group)")
    if mode_bits == 0o600:
        return None
    if mode_bits == 0o660:
        name = getattr(args, "socket_group", None)
        if not name:
            raise SystemExit("refusing --user-map with --socket-mode 0660 and no --socket-group: "
                             "the socket's group must be a dedicated one")
        return check_dedicated_group(name)
    raise SystemExit("refusing --user-map with --socket-mode %s: use 0600, or 0660 with a "
                     "dedicated --socket-group" % args.socket_mode)


def build_server(args, token):
    """The listening server for the parsed `args` (see main)."""
    secret = read_secret(args.auth_file) if args.auth_file else None
    user_map = read_user_map(args.user_map) if getattr(args, "user_map", None) else None
    map_gid = check_user_map_trust(args, secret) if user_map is not None else None
    user_header = getattr(args, "user_header", None) or "X-Remote-User"
    proxy_hosts = [h.lower() for h in args.proxy_host]
    extra_logs = [args.log] if args.log else []
    if args.port is not None:
        if args.host == "localhost":
            args.host = "127.0.0.1"
        if args.host not in ("127.0.0.1", "::1"):
            raise SystemExit("refusing to listen on %s: TCP binds to loopback only" % args.host)
        if secret is None:
            raise SystemExit("refusing TCP without --auth-file: the port would be an unauthenticated control surface")
        cls = IPv6HTTPServer if args.host == "::1" else ThreadingHTTPServer
        server = cls((args.host, args.port), None)
        port = server.server_address[1]
        hosts = ["127.0.0.1:%d" % port, "localhost:%d" % port, "[::1]:%d" % port] + proxy_hosts
        server.RequestHandlerClass = make_handler(
            args.log_dir, token, secret, hosts, args.allow_other_users, extra_logs,
            user_map, user_header)
        return server, "http://%s:%d/" % ("[::1]" if args.host == "::1" else args.host, port)
    path = args.socket
    os.makedirs(os.path.dirname(path) or ".", exist_ok=True)
    if os.path.exists(path):
        if not stat.S_ISSOCK(os.lstat(path).st_mode):
            raise SystemExit("refusing to replace %s: not a socket" % path)
        os.unlink(path)
    old_umask = os.umask(0o177)  # no window where the socket is open to others
    try:
        server = UnixHTTPServer(path, make_handler(
            args.log_dir, token, secret, ["claurst-watcher", "localhost"] + proxy_hosts,
            args.allow_other_users, extra_logs, user_map, user_header))
    finally:
        os.umask(old_umask)
    group = getattr(args, "socket_group", None)
    gid = map_gid
    if gid is None and group:
        try:
            gid = grp.getgrnam(group).gr_gid
        except KeyError:
            server.server_close()
            raise SystemExit("refusing --socket-group %s: no such group" % group)
    if gid is not None:
        os.chown(path, -1, gid)
    os.chmod(path, int(args.socket_mode, 8))
    return server, "unix:%s (mode %s)" % (path, args.socket_mode)


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--socket", default=default_socket_path(),
                    help="Unix socket to listen on (default: %(default)s)")
    ap.add_argument("--socket-mode", default="0660", help="socket permissions (default 0660)")
    ap.add_argument("--port", type=int, default=None,
                    help="listen on TCP instead (loopback only; needs --auth-file)")
    ap.add_argument("--host", default="127.0.0.1", help="TCP bind address: 127.0.0.1 or ::1")
    ap.add_argument("--auth-file", default=None,
                    help="file (mode 600) with the secret the proxy sends in X-Watcher-Auth")
    ap.add_argument("--proxy-host", action="append", default=[],
                    help="Host header value the proxy sends (repeatable)")
    ap.add_argument("--log-dir", default=default_log_dir(),
                    help="directory of the hook logs events-<uid>.jsonl (default: %(default)s)")
    ap.add_argument("--log", default=None, help="an extra log file to read")
    ap.add_argument("--allow-other-users", action="store_true",
                    help="allow signalling claurst processes of other users")
    ap.add_argument("--user-map", default=None,
                    help="file of 'web_user unix_user' lines ('web_user *' = admin): multi-user "
                         "mode, each web user sees and stops only their unix user's processes")
    ap.add_argument("--socket-group", default=None,
                    help="group to give the socket (with --socket-mode 0660); with --user-map and "
                         "no --auth-file it must be a dedicated group")
    ap.add_argument("--user-header", default="X-Remote-User",
                    help="header the proxy puts the web login in (default %(default)s)")
    args = ap.parse_args(argv)
    try:
        if int(args.socket_mode, 8) & 0o007:
            raise SystemExit("refusing socket mode %s: no access for others" % args.socket_mode)
        server, where = build_server(args, secrets.token_urlsafe(24))
    except SystemExit as e:
        print(e, file=sys.stderr)
        return 2
    print("claurst watcher on %s (logs %s)" % (where, args.log_dir), flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    return 0


if __name__ == "__main__":
    sys.exit(main())
