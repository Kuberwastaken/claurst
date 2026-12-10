# claurst-watcher

A read-only watcher for claurst sessions, including stock claurst and the
`claurst -p` processes of a benchmark harness (planner, workers, racers,
integrator). It has two parts, and neither changes claurst itself.

**`plugin/`** is a claurst plugin with hooks only: `SessionStart`,
`PreToolUse`, `PostToolUse`, `SubagentStop` and `Stop`.
- Each hook event appends one JSON line to the user's own log file. The line
  holds the time, event, session id, claurst process id, cwd, user, tool, a
  short input / result preview and the stop message.
- The hook never blocks a session. It prints nothing, always exits 0 and
  ignores its own errors. An unwritable log, a symlink or a FIFO in the
  log's place, or a full disk cannot stop or slow claurst.

**`server/claurst_watch_server.py`** is a small web page. It uses only the
Python standard library and is meant to sit behind the claurst web login.
For each live claurst process it shows:
- the latest activity: the running tool and for how long, the last finished
  tool and its duration, or how the last turn ended;
- a tail of its recent events;
- a tail of its output, when its stdout is a file;
- buttons that send it SIGINT, SIGTERM or SIGKILL.

It cannot message a process. That needs the in-process agent panel of the
agents-panel build.

The watcher works with any claurst that runs plugin hooks (stock 0.2.1 and
later), because it only uses the standard hook fields.

## Security model

The server never offers an unauthenticated control surface.

- **Default: a Unix socket.** The server listens on a Unix socket with mode
  0660, so only its owner and group can connect. Put the proxy (nginx) in
  that group. There is no TCP port.
- **TCP is optional.** With `--port`, it listens on loopback only (127.0.0.1
  or ::1) and refuses to start without `--auth-file`. That file holds a
  secret of at least 16 characters and must not be readable by group or
  others (mode 600). Every request must carry the secret in `X-Watcher-Auth`,
  compared in constant time. Only the proxy injects that header.
- **The Host header is checked on every request** (GET and POST); anything
  else gets 403. Accepted values:
  - `127.0.0.1:<port>`, `localhost:<port>` and `[::1]:<port>` for TCP;
  - `claurst-watcher` and `localhost` for the socket;
  - any value given with `--proxy-host`.
- **Every request is authorized** (socket permissions or the secret) before
  `/api/processes` or the page is served. The page carries the per-start
  stop token, so the token reaches only authorized clients. `POST /api/stop`
  also needs that token in `X-Watcher-Token`, which a cross-site form cannot
  send.
- **Signals are limited.** The server signals only processes that are
  claurst at the moment of the kill: their executable or argv[0] is named
  `claurst*`. The process is pinned with a pidfd before the checks, so a
  reused pid cannot be hit. It signals only processes of its own user,
  unless it is started with `--allow-other-users`. **Without a user map,
  do not run it as root.** Run it as the user whose sessions it may stop.
  With `--user-map` (below) the map limits each web user instead.
- **The output tail is read safely.** It is read by opening
  `/proc/<pid>/fd/1` itself (`O_NOCTTY`, non-blocking), so the kernel checks
  access on the real stdout file. The path that fd points to is never opened
  by name.
- **Logs are read safely.** A log is read only when it is a regular file
  owned by the uid in its name (`events-<uid>.jsonl`; a file without a uid
  must be the server user's), opened with `O_NOFOLLOW`, `O_NONBLOCK` and
  `O_NOCTTY`, so a symlink, FIFO or forged file is skipped. An event shows
  only on a process of the user whose file holds it, so nobody can write
  activity into another user's row.
- **Several web users (optional).** With `--user-map FILE`, the proxy sends
  the web login in `X-Remote-User` (`--user-header` to change it). Each web
  user sees and stops only the processes of the unix user the map gives
  them; `*` marks an admin who sees and stops all. A request without the
  header, or from a web user not in the map, gets 403. See "Several users"
  below.

## Log files

Each user writes their own file, `events-<uid>.jsonl`, so users never write
to each other's files. Each user rotates only their own file, to `.1`, above
20 MB (`CLAURST_WATCH_MAX_BYTES`). Files are opened with `O_NOFOLLOW` and
`O_NONBLOCK`. The hook writes only to a regular file that the user owns.

**Private (default).** The log is `~/.claurst/watcher/events-<uid>.jsonl`.
The directory is 0700 and the files are 0600. Files that are already
present (including the rotated `.1`) are set back to 0600. The watcher then
sees the sessions of its own user.

**Shared (several users in one page).** Set up a directory that only a group
can use. The setgid bit makes new files inherit the group:

```sh
sudo groupadd claurstwatch
sudo usermod -aG claurstwatch alice
sudo usermod -aG claurstwatch bob        # each claurst user, and the watcher's user
sudo install -d -m 2770 -g claurstwatch /var/log/claurst-watch
```

Then set these variables for the claurst processes, for example in the
environment of the web terminal or harness that starts them:

```sh
export CLAURST_WATCH_DIR=/var/log/claurst-watch CLAURST_WATCH_SHARED=1
```

In shared mode the files are 0640, so the group can read them.

The hook never changes the mode of a directory it did not create (an
existing log directory, `$HOME`, a shared directory). It uses a log
directory only when it is safe: in private mode the user's own and not
writable by group or others; in shared mode not writable by everyone
(unless sticky). Otherwise it warns on stderr and falls back to the private
default `~/.claurst/watcher`, or logs nothing when that is unsafe too. Start the server with
`--log-dir /var/log/claurst-watch`. Signalling still covers only the
server's own user, unless you add `--allow-other-users`.

`CLAURST_WATCH_LOG=<file>` overrides the path entirely. Tests use it.

## Install

1. **Install the plugin for each user to be watched.** Only user plugins run
   hooks.

   ```sh
   mkdir -p ~/.claurst/plugins
   cp -r contrib/claurst-watcher/plugin ~/.claurst/plugins/claurst-watcher
   ```

   You can also install it from a running claurst session with
   `/plugin install /path/to/contrib/claurst-watcher/plugin`. Running
   sessions pick it up with `/reload-plugins`, or on their next start.
   `/hooks` then lists the five hooks under `claurst-watcher`. The hooks need
   `python3` on the PATH.

2. **Start the server** as the user whose sessions it may stop (not root):

   ```sh
   python3 contrib/claurst-watcher/server/claurst_watch_server.py \
       --socket /run/claurst-watcher/watcher.sock --socket-mode 0660 \
       [--log-dir /var/log/claurst-watch]
   ```

   Pages: `/` and `/agents` (the same page, refreshed every 3 s) and
   `/api/processes` (JSON).

   **Who must reach the socket.** Only the nginx worker that proxies to it.
   - **If nginx runs as root** (`user root;` in
     `/etc/nginx/nginx.conf`). Root can open any socket, so the socket
     needs no group at all: keep it private to the server's user.

     ```ini
     # /etc/systemd/system/claurst-watcher.service (nginx runs as root)
     [Unit]
     Description=claurst watcher page
     [Service]
     User=alice
     RuntimeDirectory=claurst-watcher
     RuntimeDirectoryMode=0700
     ExecStart=/usr/bin/python3 /path/to/contrib/claurst-watcher/server/claurst_watch_server.py --socket /run/claurst-watcher/watcher.sock --socket-mode 0600
     Restart=on-failure
     [Install]
     WantedBy=multi-user.target
     ```

   - **nginx running as an unprivileged user** (for example `www-data`):
     the server keeps its own group (no `Group=www-data`, which would give
     the server process that group's rights). Instead the socket's directory
     is setgid `www-data`, so the socket is created with group `www-data`,
     and mode 0660 lets nginx connect. systemd's `RuntimeDirectory=` cannot
     set a group other than the service's, so create the directory with
     tmpfiles.d:

     ```ini
     # /etc/tmpfiles.d/claurst-watcher.conf
     d /run/claurst-watcher 2750 alice www-data -
     ```

     ```ini
     # /etc/systemd/system/claurst-watcher.service (nginx as www-data)
     [Unit]
     Description=claurst watcher page
     After=systemd-tmpfiles-setup.service
     [Service]
     User=alice
     ExecStart=/usr/bin/python3 /path/to/contrib/claurst-watcher/server/claurst_watch_server.py --socket /run/claurst-watcher/watcher.sock --socket-mode 0660
     Restart=on-failure
     [Install]
     WantedBy=multi-user.target
     ```

     Then `sudo systemd-tmpfiles --create /etc/tmpfiles.d/claurst-watcher.conf`
     once (it runs at every boot by itself). The directory is 2750, so
     `www-data` can reach the socket but not create files there.

3. **Put it behind an existing web login** (`/etc/nginx/nginx.conf`,
   Basic auth). Add this block inside the `server { … }` that serves the
   claurst web terminal. Use the same `auth_basic` and
   `auth_basic_user_file` lines as the existing terminal location: copy them
   from that block.

   ```nginx
   location /agents/ {
       auth_basic           "claurst";                  # same as the terminal location
       auth_basic_user_file /etc/nginx/htpasswd;  # the file the terminal location uses
       proxy_pass           http://unix:/run/claurst-watcher/watcher.sock:/;
       proxy_set_header     Host claurst-watcher;       # the Host the watcher accepts
       proxy_http_version   1.1;
       proxy_buffering      off;
   }
   ```

   Then run `sudo nginx -t && sudo systemctl reload nginx`. The page uses
   relative URLs, so it works under `/agents/`.

   If the socket cannot be used, a TCP alternative is below. Make the
   secret 600 and readable by the server's user only:

   ```sh
   head -c 32 /dev/urandom | base64 > ~/.claurst/watcher/secret && chmod 600 ~/.claurst/watcher/secret
   python3 …/claurst_watch_server.py --port 30010 --auth-file ~/.claurst/watcher/secret
   ```

   ```nginx
   location /agents/ {
       auth_basic           "claurst";
       auth_basic_user_file /etc/nginx/htpasswd;
       proxy_pass           http://127.0.0.1:30010/;
       proxy_set_header     Host 127.0.0.1:30010;
       proxy_set_header     X-Watcher-Auth "<the secret>";   # nginx injects it; browsers never see it
   }
   ```

   This snippet is documentation only. It is not installed anywhere.

## Several users

By default the page shows every claurst process on the machine, and stops
only the server user's own (or any, with `--allow-other-users`). When
several people log in to the web terminal, give each one only their own
processes:

1. A map from web login to unix user, not writable by group or others. `*`
   marks an admin who sees and stops all processes:

   ```text
   # /etc/claurst-watcher/users (chmod 644, owned by root)
   alice   alice
   bob  bob
   admin   *
   ```

2. Start the server with the map. It needs the right to signal the mapped
   users' processes, so in this mode it runs as root (or with `CAP_KILL`
   and `--auth-file`; see below for why one of the two protections is
   required):

   ```sh
   python3 …/claurst_watch_server.py --socket /run/claurst-watcher/watcher.sock \
       --socket-mode 0600 --user-map /etc/claurst-watcher/users \
       --log-dir /var/log/claurst-watch
   ```

3. In the nginx location, pass the Basic-auth login to the watcher. nginx's
   `proxy_set_header` replaces any `X-Remote-User` a browser sends, so the
   header always holds the login nginx checked:

   ```nginx
   location /agents/ {
       auth_basic           "claurst";
       auth_basic_user_file /etc/nginx/htpasswd;
       proxy_pass           http://unix:/run/claurst-watcher/watcher.sock:/;
       proxy_set_header     Host claurst-watcher;
       proxy_set_header     X-Remote-User $remote_user;   # the Basic-auth login
       proxy_http_version   1.1;
       proxy_buffering      off;
   }
   ```

A request without the header, or from a login that is not in the map, is
refused with 403. Each user's events come only from their own log file.

**The header is only safe if only the proxy can send requests.** A client
that reaches the socket directly can set `X-Remote-User` itself, including
to an admin login. The server therefore refuses to start with `--user-map`
unless one of these holds:

- **`--auth-file`** is given and nginx injects the secret
  (`proxy_set_header X-Watcher-Auth "<the secret>";`): only the proxy knows
  it, whoever can reach the socket.
- **Only root can reach the socket:** the server runs as root and the
  socket is `--socket-mode 0600`, or `0660` with a dedicated
  `--socket-group`. A dedicated group is not a shared group (`users`,
  `www-data`, ...) and is nobody's primary group; only the proxy's user
  should be in it.

**Recommended when the nginx worker runs as root** (`user root;` in
`/etc/nginx/nginx.conf`), and multi-user mode needs root anyway to
signal other users' processes. Run the server as root with a root-only
socket, so no other account can reach it:

```ini
# /etc/systemd/system/claurst-watcher.service (several users)
[Unit]
Description=claurst watcher page
[Service]
User=root
RuntimeDirectory=claurst-watcher
RuntimeDirectoryMode=0700
ExecStart=/usr/bin/python3 /path/to/contrib/claurst-watcher/server/claurst_watch_server.py --socket /run/claurst-watcher/watcher.sock --socket-mode 0600 --user-map /etc/claurst-watcher/users --log-dir /var/log/claurst-watch
Restart=on-failure
[Install]
WantedBy=multi-user.target
```

Adding `--auth-file` as well does no harm: it also protects the page if
the socket's permissions are ever loosened.

## Remove

```sh
rm -r ~/.claurst/plugins/claurst-watcher   # then /reload-plugins in running sessions
```

Then stop the server and remove the nginx block. The logs can be deleted at
any time.

## Tests

```sh
python3 -B -m unittest discover -s contrib/claurst-watcher/tests
```
