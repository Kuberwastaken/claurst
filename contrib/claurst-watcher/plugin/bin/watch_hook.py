#!/usr/bin/env python3
"""claurst-watcher hook: append one JSON line per hook event to a shared log.

Runs as a claurst plugin hook (SessionStart, PreToolUse, PostToolUse,
SubagentStop, Stop). Reads the hook payload (JSON) on stdin and appends a
line with the session id, the claurst process id, cwd, tool and timing to
the watcher log. It never blocks or changes anything: it prints nothing,
always exits 0, and gives up silently on any error, so a broken log can
never get in the way of a session. Works with stock claurst (only standard
hook fields are used).

Log location: $CLAURST_WATCH_LOG, else $CLAURST_WATCH_DIR/events.jsonl, else
~/.claurst/watcher/events.jsonl. The log is rotated to events.jsonl.1 when it
passes $CLAURST_WATCH_MAX_BYTES (default 20 MB).
"""
import json
import os
import sys
import time

PREVIEW = 300  # characters kept of tool inputs, results and messages
DEFAULT_MAX_BYTES = 20 * 1024 * 1024


def log_path():
    explicit = os.environ.get("CLAURST_WATCH_LOG")
    if explicit:
        return explicit
    directory = os.environ.get("CLAURST_WATCH_DIR") or os.path.join(
        os.path.expanduser("~"), ".claurst", "watcher"
    )
    return os.path.join(directory, "events.jsonl")


def preview(value, limit=PREVIEW):
    if value is None:
        return None
    if not isinstance(value, str):
        try:
            value = json.dumps(value, ensure_ascii=False, sort_keys=True)
        except (TypeError, ValueError):
            value = str(value)
    value = " ".join(value.split())
    return value if len(value) <= limit else value[: limit - 1] + "…"


def proc_cmdline(pid):
    try:
        with open("/proc/%d/cmdline" % pid, "rb") as f:
            return [a.decode("utf-8", "replace") for a in f.read().split(b"\0") if a]
    except OSError:
        return []


def proc_ppid(pid):
    try:
        with open("/proc/%d/stat" % pid, "rb") as f:
            stat = f.read().decode("utf-8", "replace")
        # The command name is in parentheses and may contain spaces.
        return int(stat.rsplit(")", 1)[1].split()[1])
    except (OSError, IndexError, ValueError):
        return 0


def is_claurst(cmdline):
    if not cmdline:
        return False
    return os.path.basename(cmdline[0]).startswith("claurst")


def claurst_pid():
    """The claurst process that runs this hook: the nearest ancestor whose
    program is named claurst*. Falls back to the parent process."""
    pid = os.getppid()
    seen = 0
    while pid > 1 and seen < 16:
        if is_claurst(proc_cmdline(pid)):
            return pid
        pid = proc_ppid(pid)
        seen += 1
    return os.getppid()


def event_record(payload, now, pid):
    event = payload.get("hook_event_name") or os.environ.get("CLAURST_WATCH_EVENT") or "?"
    record = {
        "ts": round(now, 3),
        "time": time.strftime("%Y-%m-%dT%H:%M:%S", time.localtime(now)),
        "event": event,
        "session_id": payload.get("session_id"),
        "pid": pid,
        "cwd": payload.get("cwd") or os.environ.get("CLAUDE_PROJECT_DIR"),
        "user": os.environ.get("USER") or os.environ.get("LOGNAME"),
    }
    if "tool_name" in payload:
        record["tool"] = payload.get("tool_name")
    if "tool_input" in payload:
        record["input"] = preview(payload.get("tool_input"))
    response = payload.get("tool_response")
    if isinstance(response, dict):
        record["is_error"] = bool(response.get("is_error"))
        record["result"] = preview(response.get("content"))
    for key in ("source", "stop_hook_active"):
        if key in payload:
            record[key] = payload[key]
    if "last_assistant_message" in payload:
        record["message"] = preview(payload.get("last_assistant_message"))
    return record


def append(path, record, max_bytes):
    os.makedirs(os.path.dirname(path) or ".", exist_ok=True)
    try:
        if os.path.getsize(path) > max_bytes:
            os.replace(path, path + ".1")
    except OSError:
        pass
    line = json.dumps(record, ensure_ascii=False) + "\n"
    # One write call on an O_APPEND file: lines from concurrent sessions
    # never interleave.
    fd = os.open(path, os.O_WRONLY | os.O_APPEND | os.O_CREAT, 0o666)
    try:
        os.write(fd, line.encode("utf-8"))
    finally:
        os.close(fd)


def main():
    try:
        raw = sys.stdin.read()
        payload = json.loads(raw) if raw.strip() else {}
        if not isinstance(payload, dict):
            payload = {}
        max_bytes = int(os.environ.get("CLAURST_WATCH_MAX_BYTES") or DEFAULT_MAX_BYTES)
        append(log_path(), event_record(payload, time.time(), claurst_pid()), max_bytes)
    except Exception:  # never disturb the session
        pass
    return 0


if __name__ == "__main__":
    sys.exit(main())
