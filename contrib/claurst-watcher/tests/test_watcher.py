#!/usr/bin/env python3
"""Tests for the claurst watcher (hook writer and web server). Linux only
(they use /proc). Run: python3 -B -m unittest discover -s contrib/claurst-watcher/tests
"""
import argparse
import json
import os
import signal
import socket
import stat
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import urllib.error
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
HOOK = os.path.join(ROOT, "plugin", "bin", "watch_hook.py")
sys.path.insert(0, os.path.join(ROOT, "server"))
import claurst_watch_server as server  # noqa: E402

CLEAN_ENV = {k: v for k, v in os.environ.items() if not k.startswith("CLAURST_WATCH")}


def run_hook(payload, env_extra, wrapper=None, raw=None):
    env = dict(CLEAN_ENV, **env_extra)
    data = raw if raw is not None else json.dumps(payload).encode()
    cmd = [sys.executable, HOOK] if wrapper is None else wrapper
    return subprocess.run(cmd, input=data, env=env, capture_output=True, timeout=20)


def lines(log):
    with open(log, encoding="utf-8") as f:
        return [json.loads(line) for line in f if line.strip()]


def mode(path):
    return stat.S_IMODE(os.lstat(path).st_mode)


class HookTests(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.mkdtemp()
        self.log = os.path.join(self.dir, "sub", "events.jsonl")
        self.env = {"CLAURST_WATCH_LOG": self.log}

    def test_appends_one_line_per_event_and_never_writes_stdout(self):
        pre = {"session_id": "s1", "cwd": "/w", "hook_event_name": "PreToolUse",
               "tool_name": "Bash", "tool_input": {"command": "ls   -la\n"}}
        result = run_hook(pre, self.env)
        self.assertEqual(result.returncode, 0)
        self.assertEqual(result.stdout, b"", "stdout would be read as hook output")
        post = dict(pre, hook_event_name="PostToolUse",
                    tool_response={"content": "x" * 1000, "is_error": True})
        run_hook(post, self.env)
        run_hook({"session_id": "s1", "cwd": "/w", "hook_event_name": "Stop",
                  "stop_hook_active": False, "last_assistant_message": "all done"}, self.env)
        events = lines(self.log)
        self.assertEqual([e["event"] for e in events], ["PreToolUse", "PostToolUse", "Stop"])
        first = events[0]
        self.assertEqual((first["session_id"], first["cwd"], first["tool"]), ("s1", "/w", "Bash"))
        self.assertIn('"command": "ls -la', first["input"], "whitespace runs collapsed")
        self.assertIsInstance(first["ts"], float)
        self.assertEqual(first["pid"], os.getpid(), "no claurst ancestor: the parent process")
        self.assertTrue(events[1]["is_error"])
        self.assertLessEqual(len(events[1]["result"]), 300)
        self.assertEqual(events[2]["message"], "all done")

    def test_the_pid_is_the_claurst_ancestor(self):
        pidfile = os.path.join(self.dir, "pid")
        # (The trailing `true` keeps bash from exec-ing the hook in its place.)
        inner = 'echo $$ > %s; %s %s; true' % (pidfile, sys.executable, HOOK)
        wrapper = ["bash", "-c", 'exec -a claurst-fake bash -c "$0"', inner]
        result = run_hook({"session_id": "s2", "hook_event_name": "SessionStart",
                           "source": "startup"}, self.env, wrapper)
        self.assertEqual(result.returncode, 0, result.stderr)
        with open(pidfile) as f:
            fake = int(f.read())
        event = lines(self.log)[0]
        self.assertEqual(event["pid"], fake)
        self.assertEqual(event["source"], "startup")

    def test_bad_input_or_an_unwritable_log_never_fails_the_hook(self):
        result = run_hook(None, {"CLAURST_WATCH_LOG": "/proc/no/such/dir/events.jsonl"}, raw=b"not json")
        self.assertEqual((result.returncode, result.stdout), (0, b""))

    def test_private_log_permissions_by_default(self):
        """No CLAURST_WATCH_* set: ~/.claurst/watcher (0700) /
        events-<uid>.jsonl (0600)."""
        home = os.path.join(self.dir, "home")
        os.makedirs(home)
        result = run_hook({"hook_event_name": "Stop"}, {"HOME": home})
        self.assertEqual(result.returncode, 0, result.stderr)
        directory = os.path.join(home, ".claurst", "watcher")
        log = os.path.join(directory, "events-%d.jsonl" % os.getuid())
        self.assertEqual(mode(directory), 0o700)
        self.assertEqual(mode(log), 0o600)
        self.assertEqual([e["event"] for e in lines(log)], ["Stop"])
        # An existing file that was too open is fchmod'ed back; an existing
        # directory is never chmod'ed (only one the hook created), nor $HOME.
        os.chmod(log, 0o644)
        os.chmod(directory, 0o755)
        os.chmod(home, 0o751)
        run_hook({"hook_event_name": "Stop"}, {"HOME": home})
        self.assertEqual((mode(directory), mode(log), mode(home)), (0o755, 0o600, 0o751))
        self.assertEqual(len(lines(log)), 2)

    def test_an_unsafe_log_directory_is_not_used_and_never_chmodded(self):
        """Final wave R1: a log directory writable by others (or not the
        user's) is left alone; the hook warns and falls back to the private
        default, or logs nothing when that is unsafe too."""
        home = os.path.join(self.dir, "home2")
        os.makedirs(home)
        open_dir = os.path.join(self.dir, "open")
        os.makedirs(open_dir)
        os.chmod(open_dir, 0o777)
        result = run_hook({"hook_event_name": "Stop"}, {"HOME": home, "CLAURST_WATCH_DIR": open_dir})
        self.assertEqual((result.returncode, result.stdout), (0, b""))
        self.assertIn(b"unsafe", result.stderr)
        self.assertEqual(mode(open_dir), 0o777, "an existing directory is never chmod'ed")
        self.assertEqual(os.listdir(open_dir), [], "nothing written to the unsafe directory")
        fallback = os.path.join(home, ".claurst", "watcher", "events-%d.jsonl" % os.getuid())
        self.assertEqual([e["event"] for e in lines(fallback)], ["Stop"])
        self.assertEqual(mode(os.path.dirname(fallback)), 0o700, "created by the hook: 0700")
        # The default itself unsafe: nothing is logged, nothing chmod'ed.
        os.chmod(os.path.dirname(fallback), 0o777)
        result = run_hook({"hook_event_name": "Stop"}, {"HOME": home})
        self.assertEqual(result.returncode, 0)
        self.assertIn(b"not logging", result.stderr)
        self.assertEqual(mode(os.path.dirname(fallback)), 0o777)
        self.assertEqual(len(lines(fallback)), 1)
        # Shared mode accepts a group-writable directory, not a world-writable one.
        result = run_hook({"hook_event_name": "Stop"},
                          {"HOME": home, "CLAURST_WATCH_DIR": open_dir, "CLAURST_WATCH_SHARED": "1"})
        self.assertIn(b"unsafe", result.stderr)
        self.assertEqual(os.listdir(open_dir), [])

    def test_symlinks_and_fifos_are_not_followed_and_never_block(self):
        target = os.path.join(self.dir, "victim")
        with open(target, "w") as f:
            f.write("keep\n")
        link = os.path.join(self.dir, "events.jsonl")
        os.symlink(target, link)
        result = run_hook({"hook_event_name": "Stop"}, {"CLAURST_WATCH_LOG": link})
        self.assertEqual(result.returncode, 0)
        with open(target) as f:
            self.assertEqual(f.read(), "keep\n", "the symlink target was not written")
        fifo = os.path.join(self.dir, "fifo.jsonl")
        os.mkfifo(fifo)
        started = time.time()
        result = run_hook({"hook_event_name": "Stop"}, {"CLAURST_WATCH_LOG": fifo})
        self.assertEqual(result.returncode, 0)
        self.assertLess(time.time() - started, 5, "a FIFO with no reader does not block the hook")

    def test_shared_mode_uses_per_user_group_readable_files(self):
        shared = os.path.join(self.dir, "shared")
        os.makedirs(shared)
        os.chmod(shared, 0o770)
        result = run_hook({"hook_event_name": "Stop"},
                          {"CLAURST_WATCH_DIR": shared, "CLAURST_WATCH_SHARED": "1"})
        self.assertEqual(result.returncode, 0, result.stderr)
        log = os.path.join(shared, "events-%d.jsonl" % os.getuid())
        self.assertEqual(mode(log), 0o640)
        self.assertEqual(mode(shared), 0o770, "a shared directory is left as it is")

    def test_the_log_rotates_with_the_same_mode(self):
        os.makedirs(os.path.dirname(self.log))
        with open(self.log, "w") as f:
            f.write("x" * 200 + "\n")
        os.chmod(self.log, 0o644)
        env = dict(self.env, CLAURST_WATCH_MAX_BYTES="100")
        run_hook({"hook_event_name": "Stop"}, env)
        self.assertTrue(os.path.exists(self.log + ".1"))
        self.assertEqual(mode(self.log + ".1"), 0o600)
        self.assertEqual(mode(self.log), 0o600)
        self.assertEqual([e["event"] for e in lines(self.log)], ["Stop"])


class SummaryTests(unittest.TestCase):
    def test_tool_durations_running_tool_and_descriptions(self):
        events = [
            {"ts": 10.0, "event": "SessionStart", "pid": 7, "session_id": "a", "source": "startup"},
            {"ts": 11.0, "event": "PreToolUse", "pid": 7, "session_id": "a", "tool": "Bash", "input": "make"},
            {"ts": 13.5, "event": "PostToolUse", "pid": 7, "session_id": "a", "tool": "Bash", "is_error": False},
            {"ts": 14.0, "event": "PreToolUse", "pid": 7, "session_id": "a", "tool": "Read", "input": "x.rs"},
            {"ts": 20.0, "event": "PreToolUse", "pid": 8, "session_id": "b", "tool": "Grep"},
        ]
        summary = server.summarize(events)
        seven = summary[7]
        self.assertEqual(seven["running_tool"]["tool"], "Read")
        post = [e for e in seven["events"] if e["event"] == "PostToolUse"][0]
        self.assertEqual(post["duration"], 2.5)
        self.assertEqual(server.describe(post), "Bash done (2.5s)")
        self.assertEqual(server.describe(seven["last"]), "running Read x.rs")
        self.assertEqual(sorted(seven["sessions"]), ["a"])
        self.assertIn(8, summary)
        self.assertIn("plugin", server.describe(None))

    def test_every_users_log_is_read_in_time_order(self):
        d = tempfile.mkdtemp()
        me = os.getuid()
        with open(os.path.join(d, "events-%d.jsonl" % me), "w") as f:
            f.write(json.dumps({"ts": 3.0, "event": "Stop", "pid": 1}) + "\n")
        with open(os.path.join(d, "events.jsonl"), "w") as f:  # legacy name: the server's user
            f.write(json.dumps({"ts": 1.0, "event": "SessionStart", "pid": 2}) + "\n")
        with open(os.path.join(d, "events-%d.jsonl.1" % me), "w") as f:
            f.write(json.dumps({"ts": 2.0, "event": "PreToolUse", "pid": 1}))  # no final newline
        events = server.read_events(server.log_files(d))
        self.assertEqual([e["ts"] for e in events], [1.0, 2.0, 3.0])
        self.assertEqual({e["_uid"] for e in events}, {me})

    def test_log_files_are_read_only_when_safe(self):
        """Final wave M5: a log is read only as a regular file owned by the
        uid in its name, never through a symlink, never blocking on a FIFO."""
        d = tempfile.mkdtemp()
        other = os.getuid() + 1
        # A file named for another uid but owned by us (a forged log).
        with open(os.path.join(d, "events-%d.jsonl" % other), "w") as f:
            f.write(json.dumps({"ts": 1.0, "event": "Stop", "pid": 1}) + "\n")
        # A symlink to a file.
        real = os.path.join(d, "real.txt")
        with open(real, "w") as f:
            f.write(json.dumps({"ts": 2.0, "event": "Stop", "pid": 2}) + "\n")
        os.symlink(real, os.path.join(d, "events-%d.jsonl" % os.getuid()))
        # A FIFO with no writer.
        os.mkfifo(os.path.join(d, "events-%d.jsonl.1" % os.getuid()))
        started = time.time()
        events = server.read_events(server.log_files(d))
        self.assertEqual(events, [])
        self.assertLess(time.time() - started, 5, "a FIFO never blocks the reader")


def raw_request(connect, request):
    """Send raw HTTP bytes; return (status, body)."""
    sock = connect()
    try:
        sock.sendall(request)
        data = b""
        while True:
            chunk = sock.recv(65536)
            if not chunk:
                break
            data += chunk
    finally:
        sock.close()
    head, _, body = data.partition(b"\r\n\r\n")
    return int(head.split()[1]), body


class ServerTests(unittest.TestCase):
    SECRET = "a-proxy-only-secret-0123456789"

    def setUp(self):
        self.dir = tempfile.mkdtemp()
        self.out = os.path.join(self.dir, "out.txt")
        self.out_file = open(self.out, "w")
        # A stand-in claurst process (argv[0] "claurst-test") whose stdout
        # is a file, like a harness's `claurst -p ... > out.txt`.
        self.proc = subprocess.Popen(
            ["bash", "-c", 'exec -a claurst-test bash -c "echo started-output; sleep 60 & wait"'],
            stdout=self.out_file, start_new_session=True)
        for _ in range(100):
            if server.is_claurst_process(self.proc.pid):
                break
            time.sleep(0.05)
        log = os.path.join(self.dir, "events-%d.jsonl" % os.getuid())
        with open(log, "w") as f:
            f.write(json.dumps({"ts": time.time(), "time": "now", "event": "PreToolUse",
                                "pid": self.proc.pid, "session_id": "sess-1",
                                "tool": "Bash", "input": "cargo test"}) + "\n")
            f.write("garbage line\n")
        self.token = "test-token"
        self.httpd = server.ThreadingHTTPServer(("127.0.0.1", 0), None)
        self.port = self.httpd.server_address[1]
        self.httpd.RequestHandlerClass = server.make_handler(
            self.dir, self.token, self.SECRET, ["127.0.0.1:%d" % self.port, "watch.example"])
        threading.Thread(target=self.httpd.serve_forever, daemon=True).start()

    def tearDown(self):
        self.httpd.shutdown()
        self.httpd.server_close()
        try:
            os.killpg(self.proc.pid, signal.SIGKILL)  # the stand-in and its sleep
        except ProcessLookupError:
            pass
        self.proc.wait(timeout=10)
        self.out_file.close()

    def url(self, path):
        return "http://127.0.0.1:%d%s" % (self.port, path)

    def get(self, path, auth=True, host=None):
        headers = {"X-Watcher-Auth": self.SECRET} if auth else {}
        if host:
            headers["Host"] = host
        req = urllib.request.Request(self.url(path), headers=headers)
        try:
            with urllib.request.urlopen(req, timeout=10) as r:
                return r.status, r.read()
        except urllib.error.HTTPError as e:
            return e.code, e.read()

    def post(self, body, token, auth=True, raw_body=None):
        headers = {"Content-Type": "application/json", "X-Watcher-Token": token}
        if auth:
            headers["X-Watcher-Auth"] = self.SECRET
        data = raw_body if raw_body is not None else json.dumps(body).encode()
        req = urllib.request.Request(self.url("/api/stop"), data=data, headers=headers, method="POST")
        try:
            with urllib.request.urlopen(req, timeout=10) as r:
                return r.status, json.loads(r.read())
        except urllib.error.HTTPError as e:
            return e.code, json.loads(e.read())

    def test_lists_live_claurst_processes_with_activity_and_output(self):
        status, page = self.get("/agents")
        self.assertEqual(status, 200)
        self.assertIn(b"claurst agents", page)
        self.assertIn(self.token.encode(), page, "the page carries the stop token")
        time.sleep(0.2)
        status, body = self.get("/api/processes")
        data = json.loads(body)
        mine = [p for p in data["processes"] if p["pid"] == self.proc.pid]
        self.assertEqual(len(mine), 1, data)
        row = mine[0]
        self.assertEqual(row["activity"], "running Bash cargo test")
        self.assertEqual(row["sessions"], ["sess-1"])
        self.assertIn("started-output", row["output"] or "")
        self.assertTrue(row["cmd"].startswith("claurst-test"))

    def test_every_request_needs_the_proxy_secret_and_an_allowed_host(self):
        for path in ("/agents", "/api/processes"):
            status, body = self.get(path, auth=False)
            self.assertEqual(status, 401, path)
            self.assertNotIn(self.token.encode(), body, "no token without auth")
        status, _ = self.post({"pid": self.proc.pid, "signal": "TERM"}, self.token, auth=False)
        self.assertEqual(status, 401)
        self.assertIsNone(self.proc.poll())
        # DNS rebinding: a foreign Host is refused, GET and POST alike.
        self.assertEqual(self.get("/agents", host="evil.example:%d" % self.port)[0], 403)
        self.assertEqual(self.get("/agents", host="watch.example")[0], 200, "a configured proxy host")
        status, _ = raw_request(
            lambda: socket.create_connection(("127.0.0.1", self.port)),
            b"POST /api/stop HTTP/1.1\r\nHost: evil.example\r\nX-Watcher-Auth: "
            + self.SECRET.encode() + b"\r\nX-Watcher-Token: test-token\r\nContent-Length: 2\r\n"
            b"Connection: close\r\n\r\n{}")
        self.assertEqual(status, 403)

    def test_bad_bodies_are_refused(self):
        host = ("127.0.0.1:%d" % self.port).encode()
        for length, expect in ((b"-5", 400), (b"999999", 413), (b"abc", 400)):
            status, _ = raw_request(
                lambda: socket.create_connection(("127.0.0.1", self.port)),
                b"POST /api/stop HTTP/1.1\r\nHost: " + host + b"\r\nX-Watcher-Auth: " + self.SECRET.encode()
                + b"\r\nX-Watcher-Token: test-token\r\nContent-Length: " + length
                + b"\r\nConnection: close\r\n\r\n")
            self.assertEqual(status, expect, length)
        for body in (b"[1, 2]", b"\"x\"", b"not json"):
            status, reply = self.post(None, self.token, raw_body=body)
            self.assertEqual(status, 400, (body, reply))
        status, _ = self.post({"pid": "12", "signal": "TERM"}, self.token)
        self.assertEqual(status, 400, "the pid must be a number")

    def test_stop_needs_the_token_and_only_signals_own_claurst_processes(self):
        status, body = self.post({"pid": self.proc.pid, "signal": "TERM"}, "wrong")
        self.assertEqual(status, 403)
        self.assertIsNone(self.proc.poll(), "not signalled without the token")
        status, body = self.post({"pid": os.getpid(), "signal": "TERM"}, self.token)
        self.assertEqual(status, 404, body)
        status, body = self.post({"pid": self.proc.pid, "signal": "HUP"}, self.token)
        self.assertEqual(status, 400, body)
        # Another user's process is refused unless allowed.
        real = server.os.getuid
        server.os.getuid = lambda: real() + 1
        try:
            code, message = server.stop_process(self.proc.pid, "TERM")
            self.assertEqual(code, 403, message)
        finally:
            server.os.getuid = real
        self.assertIsNone(self.proc.poll())
        status, body = self.post({"pid": self.proc.pid, "signal": "TERM"}, self.token)
        self.assertEqual(status, 200, body)
        self.assertEqual(self.proc.wait(timeout=10), -signal.SIGTERM)


class MultiUserTests(ServerTests):
    """Final wave M4: with a user map, each web user (from the proxy's
    X-Remote-User) sees and stops only their unix user's processes."""

    def setUp(self):
        super().setUp()
        import pwd
        self.me = pwd.getpwuid(os.getuid()).pw_name
        other = [p.pw_name for p in pwd.getpwall() if p.pw_uid != os.getuid()][0]
        path = os.path.join(self.dir, "users.map")
        with open(path, "w") as f:
            f.write("# web user  unix user\nalice %s\nbob %s  # someone else\nboss *\n" % (self.me, other))
        os.chmod(path, 0o644)
        self.httpd.RequestHandlerClass = server.make_handler(
            self.dir, self.token, self.SECRET, ["127.0.0.1:%d" % self.port],
            user_map=server.read_user_map(path))

    def as_user(self, method, path, user, body=None):
        headers = {"X-Watcher-Auth": self.SECRET, "Content-Type": "application/json",
                   "X-Watcher-Token": self.token}
        if user is not None:
            headers["X-Remote-User"] = user
        data = json.dumps(body).encode() if body is not None else None
        req = urllib.request.Request(self.url(path), data=data, headers=headers, method=method)
        try:
            with urllib.request.urlopen(req, timeout=10) as r:
                return r.status, json.loads(r.read() or b"{}")
        except urllib.error.HTTPError as e:
            return e.code, json.loads(e.read())

    def pids(self, user):
        status, data = self.as_user("GET", "/api/processes", user)
        self.assertEqual(status, 200, data)
        return [p["pid"] for p in data["processes"]]

    def test_each_web_user_sees_and_stops_only_their_processes(self):
        self.assertIn(self.proc.pid, self.pids("alice"))
        self.assertNotIn(self.proc.pid, self.pids("bob"))
        self.assertIn(self.proc.pid, self.pids("boss"), "an admin sees all")
        for user in (None, "", "mallory"):
            status, reply = self.as_user("GET", "/api/processes", user)
            self.assertEqual(status, 403, (user, reply))
        status, reply = self.as_user("POST", "/api/stop", "bob", {"pid": self.proc.pid, "signal": "TERM"})
        self.assertEqual(status, 403, reply)
        status, reply = self.as_user("POST", "/api/stop", None, {"pid": self.proc.pid, "signal": "TERM"})
        self.assertEqual(status, 403, reply)
        self.assertIsNone(self.proc.poll())
        status, reply = self.as_user("POST", "/api/stop", "alice", {"pid": self.proc.pid, "signal": "TERM"})
        self.assertEqual(status, 200, reply)
        self.assertEqual(self.proc.wait(timeout=10), -signal.SIGTERM)

    def test_the_user_map_must_be_private_and_valid(self):
        path = os.path.join(self.dir, "bad.map")
        with open(path, "w") as f:
            f.write("alice %s\n" % self.me)
        os.chmod(path, 0o666)
        with self.assertRaises(SystemExit):
            server.read_user_map(path)
        os.chmod(path, 0o600)
        self.assertEqual(server.read_user_map(path), {"alice": self.me})
        for bad in ("alice no-such-user-xyz\n", "alice\n", "# only a comment\n"):
            with open(path, "w") as f:
                f.write(bad)
            with self.assertRaises(SystemExit, msg=bad):
                server.read_user_map(path)

    # The single-user tests do not apply with a user map.
    test_lists_live_claurst_processes_with_activity_and_output = None
    test_every_request_needs_the_proxy_secret_and_an_allowed_host = None
    test_bad_bodies_are_refused = None
    test_stop_needs_the_token_and_only_signals_own_claurst_processes = None


class ListenTests(unittest.TestCase):
    def args(self, **kw):
        d = tempfile.mkdtemp()
        base = dict(socket=os.path.join(d, "w.sock"), socket_mode="0660", port=None,
                    host="127.0.0.1", auth_file=None, proxy_host=[], log_dir=d, log=None,
                    allow_other_users=False)
        base.update(kw)
        return argparse.Namespace(**base)

    def secret_file(self, perm=0o600):
        path = os.path.join(tempfile.mkdtemp(), "secret")
        with open(path, "w") as f:
            f.write("s" * 32)
        os.chmod(path, perm)
        return path

    def test_unix_socket_by_default_with_restricted_mode(self):
        args = self.args()
        httpd, where = server.build_server(args, "tok")
        threading.Thread(target=httpd.serve_forever, daemon=True).start()
        try:
            self.assertEqual(mode(args.socket), 0o660)
            self.assertTrue(where.startswith("unix:"))

            def connect():
                s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                s.connect(args.socket)
                return s
            status, body = raw_request(connect, b"GET /api/processes HTTP/1.1\r\nHost: claurst-watcher\r\nConnection: close\r\n\r\n")
            self.assertEqual(status, 200, body)
            self.assertIn(b"processes", body)
            status, _ = raw_request(connect, b"GET / HTTP/1.1\r\nHost: evil.example\r\nConnection: close\r\n\r\n")
            self.assertEqual(status, 403)
        finally:
            httpd.shutdown()
            httpd.server_close()

    def test_tcp_needs_a_private_auth_file_and_loopback(self):
        self.assertEqual(server.main(["--port", "0", "--socket", "/nonexistent/x.sock"]), 2)
        with self.assertRaises(SystemExit):
            server.build_server(self.args(port=0, auth_file=self.secret_file(0o644)), "tok")
        with self.assertRaises(SystemExit):
            server.build_server(self.args(port=0, host="0.0.0.0", auth_file=self.secret_file()), "tok")
        httpd, where = server.build_server(self.args(port=0, auth_file=self.secret_file()), "tok")
        httpd.server_close()
        self.assertTrue(where.startswith("http://127.0.0.1:"))

    def test_a_user_map_needs_the_secret_or_a_root_only_socket(self):
        """Residual pass FW-6: the web-user header is trusted only when only
        the proxy can send requests."""
        import pwd
        me = pwd.getpwuid(os.getuid()).pw_name
        d = tempfile.mkdtemp()
        users = os.path.join(d, "users.map")
        with open(users, "w") as f:
            f.write("alice %s\nboss *\n" % me)
        os.chmod(users, 0o644)
        real = server.os.geteuid
        try:
            server.os.geteuid = lambda: 1000 if real() == 0 else real()
            # Not root, no secret: refused (anyone reaching the socket could
            # claim to be "boss").
            with self.assertRaises(SystemExit) as refused:
                server.build_server(self.args(user_map=users, socket_mode="0660"), "tok")
            self.assertIn("--auth-file", str(refused.exception))
            # With the proxy's secret: fine.
            httpd, _ = server.build_server(
                self.args(user_map=users, auth_file=self.secret_file()), "tok")
            httpd.server_close()
            # As root (simulated): 0600 is fine; 0660 needs a dedicated group;
            # other modes are refused.
            server.os.geteuid = lambda: 0
            httpd, _ = server.build_server(self.args(user_map=users, socket_mode="0600"), "tok")
            httpd.server_close()
            with self.assertRaises(SystemExit):
                server.build_server(self.args(user_map=users, socket_mode="0660"), "tok")
            with self.assertRaises(SystemExit) as shared:
                server.build_server(self.args(user_map=users, socket_mode="0660", socket_group="users"), "tok")
            self.assertIn("shared group", str(shared.exception))
            with self.assertRaises(SystemExit):
                server.build_server(self.args(user_map=users, socket_mode="0640"), "tok")
            # A group that is someone's primary group is not dedicated.
            primary = __import__("grp").getgrgid(pwd.getpwuid(os.getuid()).pw_gid).gr_name
            if os.getuid() != 0 and primary not in server.SHARED_GROUPS:
                with self.assertRaises(SystemExit) as not_dedicated:
                    server.check_dedicated_group(primary)
                self.assertIn("primary group", str(not_dedicated.exception))
        finally:
            server.os.geteuid = real

    def test_ipv6_loopback(self):
        try:
            httpd, where = server.build_server(self.args(port=0, host="::1", auth_file=self.secret_file()), "tok")
        except OSError as e:
            self.skipTest("no IPv6 loopback here: %s" % e)
        httpd.server_close()
        self.assertTrue(where.startswith("http://[::1]:"))


if __name__ == "__main__":
    unittest.main()
