#!/usr/bin/env python3
"""Tests for the claurst watcher (hook writer and web server). Linux only
(they use /proc). Run: python3 -m unittest discover -s contrib/claurst-watcher/tests
"""
import json
import os
import signal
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


def run_hook(payload, log, wrapper=None):
    env = dict(os.environ, CLAURST_WATCH_LOG=log)
    data = json.dumps(payload).encode()
    cmd = [sys.executable, HOOK] if wrapper is None else wrapper
    return subprocess.run(cmd, input=data, env=env, capture_output=True, timeout=20)


def lines(log):
    with open(log, encoding="utf-8") as f:
        return [json.loads(line) for line in f if line.strip()]


class HookTests(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.mkdtemp()
        self.log = os.path.join(self.dir, "sub", "events.jsonl")

    def test_appends_one_line_per_event_and_never_writes_stdout(self):
        pre = {"session_id": "s1", "cwd": "/w", "hook_event_name": "PreToolUse",
               "tool_name": "Bash", "tool_input": {"command": "ls   -la\n"}}
        result = run_hook(pre, self.log)
        self.assertEqual(result.returncode, 0)
        self.assertEqual(result.stdout, b"", "stdout would be read as hook output")
        post = dict(pre, hook_event_name="PostToolUse",
                    tool_response={"content": "x" * 1000, "is_error": True})
        run_hook(post, self.log)
        run_hook({"session_id": "s1", "cwd": "/w", "hook_event_name": "Stop",
                  "stop_hook_active": False, "last_assistant_message": "all done"}, self.log)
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
                           "source": "startup"}, self.log, wrapper)
        self.assertEqual(result.returncode, 0, result.stderr)
        with open(pidfile) as f:
            fake = int(f.read())
        event = lines(self.log)[0]
        self.assertEqual(event["pid"], fake)
        self.assertEqual(event["source"], "startup")

    def test_bad_input_or_an_unwritable_log_never_fails_the_hook(self):
        env = dict(os.environ, CLAURST_WATCH_LOG="/proc/no/such/dir/events.jsonl")
        result = subprocess.run([sys.executable, HOOK], input=b"not json", env=env,
                                capture_output=True, timeout=20)
        self.assertEqual((result.returncode, result.stdout), (0, b""))

    def test_the_log_rotates(self):
        os.makedirs(os.path.dirname(self.log))
        with open(self.log, "w") as f:
            f.write("x" * 200 + "\n")
        env = dict(os.environ, CLAURST_WATCH_LOG=self.log, CLAURST_WATCH_MAX_BYTES="100")
        subprocess.run([sys.executable, HOOK], input=b'{"hook_event_name":"Stop"}', env=env, timeout=20)
        self.assertTrue(os.path.exists(self.log + ".1"))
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


class ServerTests(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.mkdtemp()
        self.log = os.path.join(self.dir, "events.jsonl")
        self.out = os.path.join(self.dir, "out.txt")
        # A stand-in claurst process (argv[0] "claurst-test") whose stdout
        # is a file, like a harness's `claurst -p ... > out.txt`.
        self.proc = subprocess.Popen(
            ["bash", "-c", 'exec -a claurst-test bash -c "echo started-output; sleep 60 & wait"'],
            stdout=open(self.out, "w"), start_new_session=True)
        for _ in range(100):
            if os.path.exists("/proc/%d/cmdline" % self.proc.pid) and server.is_claurst(server.cmdline(self.proc.pid)):
                break
            time.sleep(0.05)
        with open(self.log, "w") as f:
            f.write(json.dumps({"ts": time.time(), "time": "now", "event": "PreToolUse",
                                "pid": self.proc.pid, "session_id": "sess-1",
                                "tool": "Bash", "input": "cargo test"}) + "\n")
            f.write("garbage line\n")
        self.token = "test-token"
        self.httpd = server.ThreadingHTTPServer(("127.0.0.1", 0), server.make_handler(self.log, self.token))
        self.port = self.httpd.server_address[1]
        threading.Thread(target=self.httpd.serve_forever, daemon=True).start()

    def tearDown(self):
        self.httpd.shutdown()
        self.httpd.server_close()
        try:
            os.killpg(self.proc.pid, signal.SIGKILL)  # the stand-in and its sleep
        except ProcessLookupError:
            pass
        self.proc.wait(timeout=10)

    def url(self, path):
        return "http://127.0.0.1:%d%s" % (self.port, path)

    def post(self, body, token):
        req = urllib.request.Request(self.url("/api/stop"), data=json.dumps(body).encode(),
                                     headers={"Content-Type": "application/json", "X-Watcher-Token": token},
                                     method="POST")
        try:
            with urllib.request.urlopen(req, timeout=10) as r:
                return r.status, json.loads(r.read())
        except urllib.error.HTTPError as e:
            return e.code, json.loads(e.read())

    def test_lists_live_claurst_processes_with_activity_and_output(self):
        with urllib.request.urlopen(self.url("/agents"), timeout=10) as r:
            page = r.read().decode()
        self.assertIn("claurst agents", page)
        self.assertIn(self.token, page, "the page carries the stop token")
        time.sleep(0.2)
        with urllib.request.urlopen(self.url("/api/processes"), timeout=10) as r:
            data = json.loads(r.read())
        mine = [p for p in data["processes"] if p["pid"] == self.proc.pid]
        self.assertEqual(len(mine), 1, data)
        row = mine[0]
        self.assertEqual(row["activity"], "running Bash cargo test")
        self.assertEqual(row["sessions"], ["sess-1"])
        self.assertIn("started-output", row["output"] or "")
        self.assertTrue(row["cmd"].startswith("claurst-test"))

    def test_stop_needs_the_token_and_only_signals_claurst(self):
        status, body = self.post({"pid": self.proc.pid, "signal": "TERM"}, "wrong")
        self.assertEqual(status, 403)
        self.assertIsNone(self.proc.poll(), "not signalled without the token")
        status, body = self.post({"pid": os.getpid(), "signal": "TERM"}, self.token)
        self.assertEqual(status, 404, body)
        status, body = self.post({"pid": self.proc.pid, "signal": "HUP"}, self.token)
        self.assertEqual(status, 400, body)
        status, body = self.post({"pid": self.proc.pid, "signal": "TERM"}, self.token)
        self.assertEqual(status, 200, body)
        self.assertEqual(self.proc.wait(timeout=10), -signal.SIGTERM)

    def test_refuses_non_loopback_addresses(self):
        self.assertEqual(server.main(["--host", "0.0.0.0", "--port", "0"]), 2)


if __name__ == "__main__":
    unittest.main()
