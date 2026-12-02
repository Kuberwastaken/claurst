# claurst-watcher

A read-only watcher for claurst sessions, including stock claurst and the
`claurst -p` processes of a benchmark harness (planner, workers, racers,
integrator). Two parts, neither of which changes claurst itself:

- **`plugin/`**: a claurst plugin with hooks only (`SessionStart`,
  `PreToolUse`, `PostToolUse`, `SubagentStop`, `Stop`). Each hook event
  appends one JSON line (time, event, session id, claurst process id, cwd,
  user, tool, a short input / result preview, stop message) to a shared log.
  The hook never blocks a session: it prints nothing, always exits 0 and
  ignores its own errors.
- **`server/claurst_watch_server.py`**: a small web page (Python standard
  library only, listens on 127.0.0.1 only) listing the live claurst processes
  with their latest activity (the running tool and for how long, the last
  finished tool and its duration, the last turn's end), a tail of each one's
  recent events, a tail of its output when its stdout is a file, and buttons
  that send it SIGINT, SIGTERM or SIGKILL. It cannot message a process
  (that needs the in-process agent panel of the agents-panel build).

The watcher works with any claurst that runs plugin hooks (stock 0.2.1 and
later); it only uses the standard hook fields.

## Log location

`$CLAURST_WATCH_LOG`, else `$CLAURST_WATCH_DIR/events.jsonl`, else
`~/.claurst/watcher/events.jsonl` (of the user running claurst). The log is
rotated to `events.jsonl.1` above 20 MB (`CLAURST_WATCH_MAX_BYTES`).

To watch several users' sessions in one page, give them one shared
directory and set `CLAURST_WATCH_DIR` for their claurst processes (for
example in the environment of the web terminal or harness that starts them):

```sh
sudo install -d -m 1777 /var/log/claurst-watch
export CLAURST_WATCH_DIR=/var/log/claurst-watch
```

## Install

1. Install the plugin for each user whose claurst sessions should be
   watched (user plugins only: hooks of project plugins are not run):

   ```sh
   mkdir -p ~/.claurst/plugins
   cp -r contrib/claurst-watcher/plugin ~/.claurst/plugins/claurst-watcher
   ```

   or, from a running claurst session: `/plugin install /path/to/contrib/claurst-watcher/plugin`.
   Running sessions pick it up with `/reload-plugins` (or on their next
   start). `/hooks` lists the five hooks under `claurst-watcher`. The hooks
   need `python3` on the PATH.

2. Start the web page (as a user allowed to signal the processes it should
   be able to stop; it can list everyone's):

   ```sh
   python3 contrib/claurst-watcher/server/claurst_watch_server.py --port 30010
   # optional: --log /var/log/claurst-watch/events.jsonl
   ```

   It listens on `127.0.0.1:30010` only. Pages: `/` and `/agents` (the same
   page, refreshed every 3 s), `/api/processes` (JSON). Stop requests are
   `POST /api/stop` with `{"pid": N, "signal": "TERM"|"INT"|"KILL"}` and the
   page's `X-Watcher-Token` header; only processes whose program is named
   `claurst*` can be signalled.

3. Put it behind the existing claurst web login with the reverse proxy that
   serves that login (for example a `location /agents/ { proxy_pass
   http://127.0.0.1:30010/; }` block behind the same authentication). The
   page uses relative URLs, so it works under a sub-path.

   As a systemd user service (optional):

   ```ini
   # ~/.config/systemd/user/claurst-watcher.service
   [Unit]
   Description=claurst watcher page
   [Service]
   ExecStart=/usr/bin/python3 /path/to/contrib/claurst-watcher/server/claurst_watch_server.py --port 30010
   Restart=on-failure
   [Install]
   WantedBy=default.target
   ```

## Remove

```sh
rm -r ~/.claurst/plugins/claurst-watcher   # then /reload-plugins in running sessions
```

and stop the server. The log can be deleted at any time.

## Tests

```sh
python3 -m unittest discover -s contrib/claurst-watcher/tests
```
