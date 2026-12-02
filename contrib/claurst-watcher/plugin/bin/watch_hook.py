#!/usr/bin/env python3
"""claurst-watcher hook: append one JSON line per hook event to a shared log.

Runs as a claurst plugin hook (SessionStart, PreToolUse, PostToolUse,
SubagentStop, Stop). Reads the hook payload (JSON) on stdin and appends a
line with the session id, the claurst process id, cwd, tool and timing to
the watcher log. It never blocks or changes anything: it prints nothing,
always exits 0, and gives up silently on any error, so a broken log can
never get in the way of a session. Works with stock claurst (only standard
hook fields are used).

Log location: $CLAURST_WATCH_LOG, else $CLAURST_WATCH_DIR/events-<uid>.jsonl,
else ~/.claurst/watcher/events-<uid>.jsonl: one file per user, so users never
write to each other's files. It is rotated to <file>.1 when it passes
$CLAURST_WATCH_MAX_BYTES (default 20 MB); only one's own file is rotated.

Permissions: private by default (files 0600, existing files are fchmod'ed
back to 0600, the rotated file too; a directory the hook creates is 0700).
With CLAURST_WATCH_SHARED=1 (a shared directory, see the README) files are
0640, so the watcher's group can read them. The hook never changes the mode
of a directory it did not create (an existing one, $HOME, a shared one).
A log directory that is unsafe (private mode: not the user's own, or
writable by others; shared mode: writable by everyone without the sticky
bit) is not used: the hook warns on stderr and falls back to the private
default ~/.claurst/watcher, or logs nothing when that is unsafe too. Files
are opened with O_NOFOLLOW, O_NONBLOCK and O_NOCTTY, and anything but a
regular file the user owns is skipped, so a planted symlink, FIFO or tty can
neither redirect nor block the hook.
"""
import json
import os
import stat
import sys
import time

PREVIEW = 300  # characters kept of tool inputs, results and messages
DEFAULT_MAX_BYTES = 20 * 1024 * 1024


def shared_mode():
    return os.environ.get("CLAURST_WATCH_SHARED", "") not in ("", "0", "false")


def file_mode():
    return 0o640 if shared_mode() else 0o600


def default_dir():
    return os.path.join(os.path.expanduser("~"), ".claurst", "watcher")


def log_path():
    explicit = os.environ.get("CLAURST_WATCH_LOG")
    if explicit:
        return explicit
    directory = os.environ.get("CLAURST_WATCH_DIR") or default_dir()
    return os.path.join(directory, "events-%d.jsonl" % os.getuid())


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


OPEN_FLAGS = (os.O_WRONLY | os.O_APPEND | os.O_CREAT | os.O_NOFOLLOW
              | os.O_NONBLOCK | os.O_NOCTTY | getattr(os, "O_CLOEXEC", 0))


def unsafe_reason(directory, shared):
    """Why `directory` must not hold the log (None when it is fine)."""
    try:
        st = os.stat(directory)
    except OSError as e:
        return "cannot stat it (%s)" % e.strerror
    if not stat.S_ISDIR(st.st_mode):
        return "not a directory"
    open_to_all = st.st_mode & 0o002 and not st.st_mode & stat.S_ISVTX
    if shared:
        return "writable by everyone" if open_to_all else None
    if st.st_uid != os.getuid():
        return "owned by uid %d, not by this user" % st.st_uid
    if st.st_mode & 0o022 and not st.st_mode & stat.S_ISVTX:
        return "writable by group or others"
    return None


def ensure_dir(directory):
    """Make sure `directory` exists and is safe for the log. Only a directory
    created here gets a mode (0700, private mode); an existing one is never
    changed. Returns False when it cannot be used."""
    shared = shared_mode()
    created = False
    if not os.path.lexists(directory):
        parent = os.path.dirname(os.path.abspath(directory))
        os.makedirs(parent, exist_ok=True)
        try:
            os.mkdir(directory, 0o700)
            created = True
        except FileExistsError:
            pass  # a concurrent hook made it
    if created and not shared:
        os.chmod(directory, 0o700)  # mkdir's mode is masked by the umask
    return unsafe_reason(directory, shared) is None


def warn(message):
    try:
        sys.stderr.write("claurst-watcher: %s\n" % message)
    except Exception:
        pass


def usable_path(path):
    """`path`, or the private default when its directory is unsafe (with a
    warning); None when no safe place exists."""
    directory = os.path.dirname(path) or "."
    if ensure_dir(directory):
        return path
    why = unsafe_reason(directory, shared_mode())
    fallback_dir = default_dir()
    if os.path.abspath(directory) == os.path.abspath(fallback_dir):
        warn("not logging: %s is unsafe (%s)" % (directory, why))
        return None
    warn("%s is unsafe (%s); logging to %s instead" % (directory, why, fallback_dir))
    if shared_mode():
        os.environ["CLAURST_WATCH_SHARED"] = "0"  # the fallback is private
    if ensure_dir(fallback_dir):
        return os.path.join(fallback_dir, os.path.basename(path))
    warn("not logging: %s is unsafe too (%s)" % (fallback_dir, unsafe_reason(fallback_dir, False)))
    return None


def open_log(path, mode):
    """Open the log for appending: a regular file this user owns, with the
    right mode. None when it is anything else (symlink, FIFO, another
    user's file)."""
    fd = os.open(path, OPEN_FLAGS, mode)
    st = os.fstat(fd)
    if not stat.S_ISREG(st.st_mode) or st.st_uid != os.getuid():
        os.close(fd)
        return None, None
    if (st.st_mode & 0o777) != mode:
        os.fchmod(fd, mode)
    return fd, st


def append(path, record, max_bytes):
    path = usable_path(path)
    if path is None:
        return
    mode = file_mode()
    fd, st = open_log(path, mode)
    if fd is None:
        return
    try:
        if st.st_size > max_bytes:
            # Rotate our own file: the open fd keeps pointing at it under its
            # new name (fchmod'ed to the same mode); a fresh file follows.
            os.replace(path, path + ".1")
            os.fchmod(fd, mode)
            os.close(fd)
            fd, st = open_log(path, mode)
            if fd is None:
                return
        line = json.dumps(record, ensure_ascii=False) + "\n"
        # One write call on an O_APPEND file: lines from concurrent sessions
        # never interleave.
        os.write(fd, line.encode("utf-8"))
    finally:
        if fd is not None:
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
