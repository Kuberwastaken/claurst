// PTY-backed Bash tool: wraps every command in a real pseudo-terminal so that
// programs that query isatty() (npm, cargo, git, pytest, …) behave correctly.
//
// Shell state (cwd + env) is persisted across calls through the same sentinel
// mechanism as the original BashTool, so `cd` and `export` work as expected.
//
// Platform notes
// ──────────────
//  Unix  → portable_pty (native openpty)
//  Windows → falls back to the existing cmd.exe approach; ConPTY is available
//             in portable_pty but adds complexity for minimal gain on Windows.

use crate::sandbox::SeatbeltProfile;
use crate::{CompletionNotifier, PermissionLevel, Tool, ToolContext, ToolResult, session_shell_state};
use async_trait::async_trait;
use claurst_core::bash_classifier::{BashRiskLevel, classify_bash_command};
use claurst_core::sandbox::SEATBELT_EXECUTABLE;
use claurst_core::tasks::{BackgroundTask, global_registry};
use claurst_core::truncate::bound_head_tail;
use crate::output_spill::{
    Captured, OutputAccumulator, RAW_HEAD_BYTES, RAW_TAIL_BYTES, finish_spill, spill_bytes,
    with_output_trailer,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tracing::debug;

// Unix-only imports used by the shell-state helpers.
#[cfg(unix)]
use crate::ShellState;
#[cfg(unix)]
use regex::Regex;
#[cfg(unix)]
use std::collections::HashMap;
use claurst_core::truncate::{head_window, join_head_tail, tail_window, OUTPUT_WINDOW_BYTES, OUTPUT_WINDOW_LINES};

/// Sentinel appended to the shell wrapper script (Unix only).
#[cfg(unix)]
const SHELL_STATE_SENTINEL: &str = "__CC_SHELL_STATE__";

pub struct PtyBashTool;

/// Environment every shell child gets (#442): pagers are disabled so
/// `git log`, `git diff` or `man` cannot hang in `less`, git never prompts for
/// credentials on the terminal, and scripts can tell they run under an agent.
/// `NO_COLOR` keeps children from emitting ANSI colors (#465): the raw windows
/// and spill files are read by the model, so escape bytes only eat into its
/// caps and the PTY path would strip most of them again anyway.
/// On the PTY path these are forced after the restored session env: the PTY
/// has no stdin writer, so an earlier `export PAGER=less` would only hang the
/// next `git log` until timeout (codex forces them the same way).
const CHILD_ENV: [(&str, &str); 7] = [
    ("PAGER", "cat"),
    ("GIT_PAGER", "cat"),
    ("GH_PAGER", "cat"),
    ("GIT_TERMINAL_PROMPT", "0"),
    ("NO_COLOR", "1"),
    ("CLAURST", "1"),
    ("AGENT", "1"),
];

/// `TERM` for the child when the parent environment has none.
const DEFAULT_TERM: &str = "dumb";

#[derive(Debug, Deserialize)]
struct BashInput {
    command: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default = "default_timeout")]
    timeout: u64,
    #[serde(default)]
    run_in_background: bool,
    /// Background only: whether finishing should notify the session (#444).
    /// `None` follows the `completionWakeups.shell` setting (default off).
    #[serde(default)]
    notify: Option<bool>,
}

fn default_timeout() -> u64 {
    120_000
}

/// Execute a shell command explicitly submitted by the user (for example
/// `!command`). The caller owns opt-in/plan-mode checks; model-issued calls
/// must continue through `PtyBashTool` and its permission gates.
/// Uses the same bounded capture, spill files, deadline and owned-process
/// cleanup as the Bash tool, with fresh shell state for each invocation.
pub async fn run_user_shell(
    command: &str,
    working_dir: &Path,
    timeout: Duration,
    spill_dir: &Path,
) -> ToolResult {
    let cwd = working_dir.to_path_buf();
    let timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
    #[cfg(unix)]
    {
        let state = parking_lot::Mutex::new(ShellState::new());
        run_pty_foreground(command, &state, &cwd, timeout, timeout_ms, spill_dir).await
    }
    #[cfg(windows)]
    {
        run_windows_fallback(command, &cwd, timeout, timeout_ms, spill_dir).await
    }
}

// ---------------------------------------------------------------------------
// Shell state helpers — Unix only (used by the PTY wrapper script)
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn parse_shell_state_block(lines: &[String]) -> Option<(PathBuf, HashMap<String, String>)> {
    let mut iter = lines.iter();
    let cwd_line = iter.next()?;
    let cwd = PathBuf::from(cwd_line.trim());

    let mut env_vars = HashMap::new();
    for line in iter {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(eq) = line.find('=') {
            let key = line[..eq].to_string();
            let val = line[eq + 1..].to_string();
            if !key.starts_with('_')
                && !["SHLVL", "BASH_LINENO", "BASH_SOURCE", "FUNCNAME", "PIPESTATUS", "OLDPWD"]
                    .contains(&key.as_str())
            {
                env_vars.insert(key, val);
            }
        }
    }

    Some((cwd, env_vars))
}

#[cfg(unix)]
fn extract_exports_from_command(command: &str) -> HashMap<String, String> {
    let re = Regex::new(
        r#"(?m)^\s*export\s+([A-Za-z_][A-Za-z0-9_]*)=(?:"([^"]*)"|'([^']*)'|(\S*))"#,
    )
    .unwrap();
    let mut map = HashMap::new();
    for cap in re.captures_iter(command) {
        let key = cap[1].to_string();
        let val = cap
            .get(2)
            .or_else(|| cap.get(3))
            .or_else(|| cap.get(4))
            .map(|m| m.as_str())
            .unwrap_or("")
            .to_string();
        map.insert(key, val);
    }
    map
}

// SECURITY (#211): restored env vars are NEVER emitted into this script.
// The script becomes an argv element (`bash -c "<script>"`), which is readable
// by any local user via `ps auxww` / `/proc/<pid>/cmdline`. Instead the restored
// vars are handed to the child through its ENVIRONMENT via `apply_restored_env`
// (portable_pty `CommandBuilder::env`), so secret values never touch a command line.
#[cfg(unix)]
fn build_wrapper_script(command: &str, state: &ShellState, base_cwd: &PathBuf) -> String {
    let effective_cwd = state.cwd.as_ref().unwrap_or(base_cwd);
    let cwd_escaped: String = effective_cwd.to_string_lossy().replace('\'', "'\\''");

    format!(
        r#"set -e
cd '{cwd}'
set +e
{user_cmd}
__CC_EXIT_CODE=$?
printf '\n%s\n' '{sentinel}'
pwd
env | grep -E '^[A-Za-z_][A-Za-z0-9_]*=' || true
exit $__CC_EXIT_CODE
"#,
        cwd = cwd_escaped,
        user_cmd = command,
        sentinel = SHELL_STATE_SENTINEL,
    )
}

/// Build the PTY child's environment (#442): [`DEFAULT_TERM`] when no `TERM`
/// is inherited, then the restored session env (which may set `TERM`), then
/// [`CHILD_ENV`], which always wins.
#[cfg(unix)]
fn apply_child_env(
    cmd: &mut portable_pty::CommandBuilder,
    restored: &HashMap<String, String>,
) {
    if cmd.get_env("TERM").is_none() {
        cmd.env("TERM", DEFAULT_TERM);
    }
    apply_restored_env(cmd, restored);
    for (key, value) in CHILD_ENV {
        cmd.env(key, value);
    }
}

/// Plumb the persisted shell env vars into the child process's environment
/// (NOT its argv). Each var is set with `CommandBuilder::env`, so the child
/// inherits it exactly as `export` would have — but the value never appears on
/// any command line. This is the sole path through which restored values reach
/// the child (#211).
#[cfg(unix)]
fn apply_restored_env(cmd: &mut portable_pty::CommandBuilder, env_vars: &HashMap<String, String>) {
    for (k, v) in env_vars {
        cmd.env(k, v);
    }
}

// ---------------------------------------------------------------------------
// Background execution (identical to bash.rs — no PTY needed for background)
// ---------------------------------------------------------------------------

async fn run_in_background(
    command: String,
    cwd: PathBuf,
    timeout_ms: u64,
    spill_dir: &Path,
    sandbox: Option<SeatbeltProfile>,
    notifier: Option<CompletionNotifier>,
) -> ToolResult {
    let task_name = format!("bg: {}", &command[..command.floor_char_boundary(60)]);
    let mut task = BackgroundTask::new(&task_name);
    task.pid = None;
    let cancel = tokio_util::sync::CancellationToken::new();
    task.cancel_token = Some(cancel.clone());
    let task_id = global_registry().register(task);
    let task_id_clone = task_id.clone();
    let command_clone = command.clone();
    let notify = notifier.is_some();
    let spill_path = spill_dir.join(format!("{task_id}.txt"));
    let term = std::env::var_os("TERM").unwrap_or_else(|| DEFAULT_TERM.into());

    tokio::spawn(async move {
        if cancel.is_cancelled() {
            return;
        }
        // kill_on_drop: should this task ever be dropped mid-future (stop via
        // the monitor tool), the child must die with it, not leak (#220). The
        // in-command timeout below kills it explicitly (#465).
        let child = if cfg!(windows) {
            Command::new("cmd")
                .arg("/C")
                .arg(&command_clone)
                .current_dir(&cwd)
                .envs(CHILD_ENV)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .stdin(Stdio::null())
                .kill_on_drop(true)
                .spawn()
        } else {
            // Sandboxed: `sandbox-exec <profile args> -- bash -c <command>`.
            let mut bash = match &sandbox {
                Some(profile) => {
                    let mut cmd = Command::new(SEATBELT_EXECUTABLE);
                    cmd.args(profile.args()).arg("bash");
                    cmd
                }
                None => Command::new("bash"),
            };
            #[cfg(unix)]
            bash.process_group(0);
            bash.arg("-c")
                .arg(&command_clone)
                .current_dir(&cwd)
                .envs(CHILD_ENV)
                .env("TERM", &term)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .stdin(Stdio::null())
                .kill_on_drop(true)
                .spawn()
        };

        match child {
            Ok(mut c) => {
                #[cfg(unix)]
                let mut group_guard = UnixProcessGroupGuard::new(c.id());
                #[cfg(windows)]
                let mut group_guard = WindowsProcessTreeGuard::new(c.id());
                if let Some(pid) = c.id() {
                    global_registry().set_pid(&task_id_clone, pid);
                }
                // Capture raw pipe chunks before display-line truncation, so
                // newline-free output remains complete in the spill file.
                let full = Arc::new(parking_lot::Mutex::new(OutputAccumulator::new(
                    RAW_HEAD_BYTES,
                    RAW_TAIL_BYTES,
                    Some(spill_path.clone()),
                )));
                let mut stdout = c
                    .stdout
                    .take()
                    .map(|s| BgLineReader::new(BufReader::new(s)).capture(full.clone(), b""));
                let mut stderr = c.stderr.take().map(|s| {
                    BgLineReader::new(BufReader::new(s)).capture(full.clone(), b"STDERR: ")
                });
                // Drain both pipes concurrently until both close. Reading
                // stdout to EOF first let a child that filled the stderr pipe
                // block forever (#442).
                //
                // The timeout no longer aborts the drain mid-stream: it kills
                // the child, and the drain then finishes and spills whatever
                // the command printed before the deadline onto the task instead
                // of orphaning that data until the 7-day sweep (#465).
                let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
                let mut timed_out = {
                    let drain = async {
                        while stdout.is_some() || stderr.is_some() {
                            let line = tokio::select! {
                                line = async {
                                    match stdout.as_mut() {
                                        Some(reader) => reader.next_line().await,
                                        None => None,
                                    }
                                }, if stdout.is_some() => match line {
                                    Some(line) => line,
                                    None => {
                                        stdout = None;
                                        continue;
                                    }
                                },
                                line = async {
                                    match stderr.as_mut() {
                                        Some(reader) => reader.next_line().await,
                                        None => None,
                                    }
                                }, if stderr.is_some() => match line {
                                    Some(line) => format!("STDERR: {}", line),
                                    None => {
                                        stderr = None;
                                        continue;
                                    }
                                },
                            };
                            global_registry().append_output(&task_id_clone, &line);
                        }
                    };
                    tokio::pin!(drain);
                    let drifted = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => true,
                        result = tokio::time::timeout_at(deadline, &mut drain) => result.is_err(),
                    };
                    if drifted {
                        // Kill the child so the pipes close and the drain
                        // finishes; a child that leaks its fds elsewhere only
                        // costs the grace window below.
                        group_guard.kill_now();
                        let _ = c.kill().await;
                        if tokio::time::timeout(BG_DRAIN_GRACE, &mut drain)
                            .await
                            .is_err()
                        {
                            debug!(
                                task = %task_id_clone,
                                "background drain still open after its child was killed"
                            );
                        }
                    }
                    drifted
                };
                // Pipe EOF does not imply process exit: commands can close
                // both streams and keep running. Keep the wait on the same
                // deadline rather than giving it an unbounded second phase.
                let wait = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => None,
                    result = tokio::time::timeout_at(deadline, c.wait()) => Some(result),
                };
                let status = match wait {
                    Some(Ok(status)) => status,
                    _ => {
                        timed_out = true;
                        group_guard.kill_now();
                        let _ = c.kill().await;
                        c.wait().await
                    }
                };
                if status.is_ok() && !timed_out {
                    group_guard.disarm();
                }
                let captured = full.lock().finish();
                let spilled = match captured {
                    Captured::Truncated { tail, spill, .. } => finish_spill(spill, &tail),
                    Captured::Complete(bytes) => {
                        if !bytes.is_empty()
                            && (timed_out
                                || bound_head_tail(&String::from_utf8_lossy(&bytes)).is_some())
                        {
                            spill_bytes(&spill_path, &bytes)
                        } else {
                            None
                        }
                    }
                };
                if let Some(path) = spilled {
                    global_registry().set_output_file(&task_id_clone, path, timed_out);
                }
                if cancel.is_cancelled() {
                    global_registry()
                        .update_status(&task_id_clone, claurst_core::tasks::TaskStatus::Cancelled);
                } else if timed_out {
                    global_registry().update_status(
                        &task_id_clone,
                        claurst_core::tasks::TaskStatus::Failed(format!(
                            "timed out after {}ms",
                            timeout_ms
                        )),
                    );
                } else {
                    match status {
                        Ok(status) if status.success() => {
                            global_registry().complete(&task_id_clone);
                        }
                        Ok(status) => {
                            let code = status.code().unwrap_or(-1);
                            global_registry().update_status(
                                &task_id_clone,
                                claurst_core::tasks::TaskStatus::Failed(format!(
                                    "exit code {}",
                                    code
                                )),
                            );
                        }
                        Err(e) => {
                            global_registry().update_status(
                                &task_id_clone,
                                claurst_core::tasks::TaskStatus::Failed(e.to_string()),
                            );
                        }
                    }
                }
            }
            Err(e) => {
                global_registry().update_status(
                    &task_id_clone,
                    claurst_core::tasks::TaskStatus::Failed(e.to_string()),
                );
            }
        }

        // Completion wake-up (#444). A task cancelled through the monitor
        // tool was stopped on purpose and does not report back.
        if let Some(notifier) = notifier {
            if let Some(task) = global_registry().get(&task_id_clone) {
                if !cancel.is_cancelled()
                    && task.status != claurst_core::tasks::TaskStatus::Cancelled
                {
                    let state = task.status.to_string();
                    notifier.notify(crate::completion_notice(
                        "background-shell",
                        &[
                            ("id", &task.id),
                            ("state", &state),
                            ("command", &command_clone),
                        ],
                        &task.render_output(),
                    ));
                }
            }
        }
    });

    let follow_up = if notify {
        "You will be notified with its output when it finishes; do not poll or sleep for it."
    } else {
        "Check on it with the monitor tool."
    };
    ToolResult::success(format!(
        "Command started in background.\nTask ID: {}\nCommand: {}\n{}",
        task_id, command, follow_up
    ))
}

/// Maximum bytes one background output line contributes before it is cut
/// (#465): the registry's line-count bound and the accumulator's windows are
/// bounded per push, so a newline-free stream would otherwise grow them with
/// a single unbounded line.
const MAX_BG_LINE_BYTES: usize = 256 * 1024;

/// Line reader over a background child's pipe. Reads raw bytes and decodes
/// lossily, so non-UTF-8 output cannot end the drain early (#465: `Lines`
/// turned `InvalidData` into EOF), and cuts every line at
/// [`MAX_BG_LINE_BYTES`] for display. Every consumed raw byte is captured
/// separately, so trimming display lines never loses spill-file content.
struct BgLineReader<R> {
    reader: R,
    /// Bytes scanned from the stream since the last newline but not yet
    /// returned as a line. Lives in `self` — not in the polled future — so a
    /// `tokio::select!` may poll and drop this future freely without losing
    /// partial bytes.
    line: Vec<u8>,
    capture: Option<Arc<parking_lot::Mutex<OutputAccumulator>>>,
    capture_prefix: &'static [u8],
    capture_line_start: bool,
}

impl<R: tokio::io::AsyncBufRead + Unpin> BgLineReader<R> {
    fn new(reader: R) -> Self {
        Self {
            reader,
            line: Vec::new(),
            capture: None,
            capture_prefix: b"",
            capture_line_start: true,
        }
    }

    fn capture(
        mut self,
        capture: Arc<parking_lot::Mutex<OutputAccumulator>>,
        prefix: &'static [u8],
    ) -> Self {
        self.capture = Some(capture);
        self.capture_prefix = prefix;
        self
    }

    /// Next line without its newline, lossily decoded as UTF-8. `None` at EOF
    /// or on a read error — both end the drain, as before. An unterminated
    /// final line is still returned, and once a line fills
    /// [`MAX_BG_LINE_BYTES`] the remainder of it is read and dropped.
    async fn next_line(&mut self) -> Option<String> {
        let mut ended_with_newline = false;
        loop {
            // (`fill_buf` borrows the reader; the slice is only used inside
            // this block, ending the borrow before `consume` below.)
            let step: Option<(bool, usize)> = {
                let buf = match self.reader.fill_buf().await {
                    // EOF or a read error ends the scan; an unterminated
                    // pending line is still returned below.
                    Ok(buf) if !buf.is_empty() => Some(buf),
                    _ => None,
                };
                match buf {
                    None => None,
                    Some(buf) => {
                        let delim = buf.iter().position(|&b| b == b'\n');
                        let room = MAX_BG_LINE_BYTES.saturating_sub(self.line.len());
                        let take = delim.unwrap_or(buf.len()).min(room);
                        self.line.extend_from_slice(&buf[..take]);
                        // This capture is independent of the display cap. It
                        // happens before consume, with no await in between,
                        // so cancelling next_line cannot duplicate or lose it.
                        if let Some(capture) = &self.capture {
                            let mut capture = capture.lock();
                            if self.capture_line_start {
                                capture.push(self.capture_prefix);
                            }
                            let consumed = delim.map_or(buf.len(), |p| p + 1);
                            capture.push(&buf[..consumed]);
                            self.capture_line_start = delim.is_some();
                        }
                        Some(match delim {
                            // Line done: consume it plus the newline.
                            Some(p) => (true, p + 1),
                            // No newline in this chunk: keep the prefix up to
                            // the cap and drop the rest of the chunk; the cap
                            // is reached, so nothing past `room` is wanted.
                            None => (false, buf.len()),
                        })
                    }
                }
            };
            match step {
                None => break,
                Some((done, n)) => {
                    if n > 0 {
                        self.reader.consume(n);
                    }
                    if done {
                        ended_with_newline = true;
                        break;
                    }
                }
            }
        }
        if self.line.is_empty() && !ended_with_newline {
            None
        } else {
            let out = String::from_utf8_lossy(&self.line).into_owned();
            self.line.clear();
            Some(out)
        }
    }
}

// ---------------------------------------------------------------------------
// ANSI stripping (Unix only — PTY output only happens on Unix)
// ---------------------------------------------------------------------------

/// Remove ANSI/VT escape sequences from PTY output, producing clean text.
#[cfg(unix)]
fn strip_ansi(s: &str) -> String {
    let mut result = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek() {
                Some('[') => {
                    chars.next(); // consume '['
                    // CSI: consume parameter + intermediate bytes, stop at final byte
                    for c in &mut chars {
                        if c.is_ascii_alphabetic() || c == '@' {
                            break;
                        }
                    }
                }
                Some(']') => {
                    // OSC: consume until ST (ESC \) or BEL
                    chars.next(); // consume ']'
                    let mut prev = '\0';
                    for c in &mut chars {
                        if c == '\x07' {
                            break; // BEL terminates OSC
                        }
                        if prev == '\x1b' && c == '\\' {
                            break; // ST = ESC \ terminates OSC
                        }
                        prev = c;
                    }
                }
                Some('(') | Some(')') | Some('*') | Some('+') => {
                    chars.next(); // consume designator introducer
                    chars.next(); // consume charset code
                }
                _ => {
                    // Two-character escape (ESC X): skip next char
                    chars.next();
                }
            }
        } else if ch == '\r' {
            // CR without LF: treat as line reset (discard pending partial line)
            // CR+LF is fine: LF will follow and push the newline
        } else {
            result.push(ch);
        }
    }
    result
}

// ---------------------------------------------------------------------------
// Unix PTY execution
// ---------------------------------------------------------------------------

/// Outcome of a single foreground PTY run.
#[cfg(unix)]
enum PtyOutcome {
    /// The command finished; carries (bounded raw PTY output, exit code).
    Completed(Captured, i32),
    /// The command exceeded its timeout. The child has been KILLED (#220).
    /// `partial` is the output captured up to the kill, rendered with the
    /// windows' bounds and spilled as `Partial output: <path>` (#465).
    TimedOut(Option<String>),
    /// The PTY could not be set up / the command could not be spawned.
    Failed(String),
}

/// Owns a dedicated Unix process group created by process_group(0) or the
/// PTY session's setsid(). A negative PID targets that group, never ours.
#[cfg(unix)]
struct UnixProcessGroupGuard {
    pgid: Arc<parking_lot::Mutex<Option<libc::pid_t>>>,
}

#[cfg(unix)]
impl UnixProcessGroupGuard {
    fn new(pid: Option<u32>) -> Self {
        Self {
            pgid: Arc::new(parking_lot::Mutex::new(
                pid.and_then(|pid| libc::pid_t::try_from(pid).ok())
                    .filter(|pid| *pid > 0),
            )),
        }
    }

    fn disarm(&mut self) {
        *self.pgid.lock() = None;
    }

    fn kill_now(&mut self) {
        let mut owned = self.pgid.lock();
        if let Some(pgid) = owned.take() {
            // SAFETY: pgid is positive and names the isolated group created
            // for this child. Negating it signals only that owned group.
            let _ = unsafe { libc::kill(-pgid, libc::SIGKILL) };
        }
    }
}

#[cfg(unix)]
impl Drop for UnixProcessGroupGuard {
    fn drop(&mut self) {
        self.kill_now();
    }
}

/// Guard that guarantees the PTY child is killed if the running future is
/// dropped before the command completes — e.g. the turn is cancelled or the
/// task is aborted mid-command. This is the PTY analogue of tokio's
/// `kill_on_drop(true)`: portable_pty's child is NOT killed on drop, so without
/// this a cancelled command would orphan its child (#220).
///
/// The guard is disarmed on normal completion and fired explicitly on timeout.
#[cfg(unix)]
struct PtyKillGuard {
    killer: Box<dyn portable_pty::ChildKiller + Send + Sync>,
    armed: bool,
    group: UnixProcessGroupGuard,
    has_group: bool,
}

#[cfg(unix)]
impl PtyKillGuard {
    fn new(killer: Box<dyn portable_pty::ChildKiller + Send + Sync>, pid: Option<u32>) -> Self {
        Self {
            killer,
            armed: true,
            group: UnixProcessGroupGuard::new(pid),
            has_group: pid.is_some(),
        }
    }

    /// The command finished on its own — there is nothing left to kill.
    fn disarm(&mut self) {
        self.armed = false;
        self.group.disarm();
    }

    /// Kill the child now (timeout path) and disarm so `Drop` is a no-op.
    fn kill_now(&mut self) {
        if self.armed {
            if self.has_group {
                self.group.kill_now();
            } else {
                // Native Unix PTYs have a PID; retain the trait fallback only
                // for an implementation that cannot expose its group.
                let _ = self.killer.kill();
            }
            self.armed = false;
        }
    }
}

#[cfg(unix)]
impl Drop for PtyKillGuard {
    fn drop(&mut self) {
        if self.armed {
            // Future dropped before completion: kill the owned process group.
            self.kill_now();
        }
    }
}

#[cfg(unix)]
async fn run_in_pty(
    script: &str,
    working_dir: &str,
    env_vars: &HashMap<String, String>,
    timeout: Duration,
    spill_path: PathBuf,
    sandbox: Option<&SeatbeltProfile>,
) -> PtyOutcome {
    use portable_pty::{CommandBuilder, PtySize, native_pty_system};

    let pty_system = native_pty_system();

    let pair = match pty_system.openpty(PtySize {
        rows: 50,
        cols: 220,
        pixel_width: 0,
        pixel_height: 0,
    }) {
        Ok(p) => p,
        Err(e) => return PtyOutcome::Failed(format!("Failed to open PTY: {}", e)),
    };

    // Sandboxed (#470): `sandbox-exec -p <profile> -D... -- bash -c <script>`.
    // The wrapper script, its sentinel and the child env are unchanged.
    let mut cmd = match sandbox {
        Some(profile) => {
            let mut cmd = CommandBuilder::new(SEATBELT_EXECUTABLE);
            cmd.args(profile.args());
            cmd.arg("bash");
            cmd
        }
        None => CommandBuilder::new("bash"),
    };
    cmd.args(["-c", script]);
    cmd.cwd(working_dir);
    // Restored shell vars go through the child's ENVIRONMENT, never its argv (#211).
    apply_child_env(&mut cmd, env_vars);

    let mut child = match pair.slave.spawn_command(cmd) {
        Ok(c) => c,
        Err(e) => return PtyOutcome::Failed(format!("Failed to spawn in PTY: {}", e)),
    };

    // A killer handle cloned from the child. This is how a timed-out or
    // cancelled command is explicitly KILLED (portable_pty does not kill on
    // drop, so without this the child would orphan) (#220).
    let killer = child.clone_killer();
    let child_pid = child.process_id();

    let mut guard = PtyKillGuard::new(killer, child_pid);

    // Grab the reader *before* dropping slave so the fd stays valid.
    let reader = match pair.master.try_clone_reader() {
        Ok(r) => r,
        Err(e) => {
            guard.kill_now();
            let _ = tokio::task::spawn_blocking(move || child.wait()).await;
            return PtyOutcome::Failed(format!("Failed to clone PTY reader: {}", e));
        }
    };

    // Drop slave after spawn — once the child's controlling terminal is gone,
    // the master side will see EOF when the child exits.
    drop(pair.slave);
    // Keep master alive (inside the read thread) until reading is done.
    let master = pair.master;

    // Read all PTY output in a blocking thread (portable_pty reader is sync) and
    // reap the child there so we can return its exit code. drive_pty_child stops
    // reading as soon as the DIRECT child exits rather than waiting for pty EOF,
    // which a detached grandchild would hold open forever (#184).
    let spill_for_thread = spill_path.clone();
    let group_ownership = guard.group.pgid.clone();
    let mut read_handle = tokio::task::spawn_blocking(move || {
        let master_fd = master.as_raw_fd();
        let result = drive_pty_child(child, reader, master_fd, spill_for_thread, group_ownership);
        // Keep the master fd alive until reading + reaping is complete.
        drop(master);
        result
    });

    // Kill-on-drop guard: if this future is dropped mid-command (turn cancelled)
    // the guard fires and kills the child instead of leaking it (#220).
    match tokio::time::timeout(timeout, &mut read_handle).await {
        Ok(Ok((captured, exit_code))) => {
            guard.disarm();
            PtyOutcome::Completed(captured, exit_code)
        }
        Ok(Err(e)) => {
            guard.disarm();
            PtyOutcome::Failed(format!("PTY read thread panicked: {}", e))
        }
        Err(_) => {
            // Timed out: explicitly KILL the child so it can't linger as an
            // orphan (#220). The read thread then observes the exit and finishes.
            guard.kill_now();
            // Give the read thread a moment to notice the kill and hand back
            // what it captured, so the result names the already-spilled partial
            // output instead of orphaning the file until the 7-day sweep (#465).
            let partial = match tokio::time::timeout(PTY_PARTIAL_GRACE, &mut read_handle).await {
                Ok(Ok((captured, _))) => {
                    let (text, _) = render_captured_pty(captured, &spill_path, "Partial output");
                    (!text.trim().is_empty()).then_some(text)
                }
                _ => None,
            };
            PtyOutcome::TimedOut(partial)
        }
    }
}

/// Poll interval used to wake the PTY read loop so it can notice that the direct
/// child has exited even while a detached grandchild still holds the pty open.
#[cfg(unix)]
const PTY_POLL_INTERVAL_MS: i32 = 20;

/// How long the PTY read thread gets, once the timed-out child has been killed,
/// to observe the exit and hand back the output it captured: rendered as the
/// timeout error's partial output (#465).
#[cfg(unix)]
const PTY_PARTIAL_GRACE: Duration = Duration::from_secs(2);

/// Same for the background drain (#465): how long it gets to observe the
/// killed child's EOF and still spill the partial output onto the task.
const BG_DRAIN_GRACE: Duration = Duration::from_secs(2);

/// Wait up to `timeout_ms` for `fd` to become readable. Returns `true` when the
/// caller should attempt a read — data ready, EOF/hangup, or a poll error we'd
/// rather surface through `read` — and `false` on a clean timeout with nothing
/// pending.
#[cfg(unix)]
fn poll_readable(fd: std::os::unix::io::RawFd, timeout_ms: i32) -> bool {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        let rc = unsafe { libc::poll(&mut pfd as *mut libc::pollfd, 1, timeout_ms) };
        if rc < 0 {
            // Retry on EINTR; on any other error let the subsequent `read` surface it.
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return true;
        }
        // rc == 0 → clean timeout, nothing ready. rc > 0 → POLLIN/POLLHUP/POLLERR.
        return rc > 0;
    }
}

/// Drive a spawned PTY child to completion: read its output while it runs, reap
/// it, and return `(captured output, exit_code)`.
///
/// The pty is drained to the end however much the child writes: output past
/// the in-memory head + tail windows is dropped from the middle rather than
/// left unread, which would block the child on a full pty until timeout (#442).
///
/// Crucially — and mirroring bash.rs's `drive_child` — the loop stops as soon as
/// the DIRECT child exits rather than waiting for pty EOF. A grandchild that
/// detached into its own session (`setsid`) inherits the pty slave and would
/// otherwise hold it open indefinitely, hanging the tool for the grandchild's
/// full lifetime (#184). `poll_readable` lets the blocking read wake up
/// periodically so we can re-check `try_wait()` without spinning.
#[cfg(unix)]
fn drive_pty_child(
    mut child: Box<dyn portable_pty::Child + Send + Sync>,
    mut reader: Box<dyn std::io::Read + Send>,
    master_fd: Option<std::os::unix::io::RawFd>,
    spill_path: PathBuf,
    group_ownership: Arc<parking_lot::Mutex<Option<libc::pid_t>>>,
) -> (Captured, i32) {
    use std::io::Read;

    let mut output = OutputAccumulator::new(RAW_HEAD_BYTES, RAW_TAIL_BYTES, Some(spill_path));
    let mut buf = vec![0u8; 64 * 1024];

    // Set once the direct child has exited. We then drain any already-buffered
    // pty output and stop — we never block waiting for EOF that a detached
    // grandchild would hold open forever (#184).
    let mut child_exited = false;

    loop {
        // Wait briefly for data. When we can poll, this lets the loop wake up to
        // re-check the child's liveness even while the pty is held open elsewhere.
        let data_ready = match master_fd {
            Some(fd) => poll_readable(fd, PTY_POLL_INTERVAL_MS),
            None => true, // can't poll — fall back to a plain blocking read
        };

        if data_ready {
            match reader.read(&mut buf) {
                Ok(0) => break, // EOF: every pty writer (incl. the child) is gone
                Ok(n) => {
                    output.push(&buf[..n]);
                    continue; // keep draining while bytes remain
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => break,
            }
        }

        // Nothing was ready this cycle.
        if child_exited {
            // Direct child already exited and the pty is now idle → stop instead
            // of hanging on a detached grandchild still holding it open (#184).
            break;
        }
        // Reaping and signalling share this lock: once try_wait reaps the
        // leader, the timeout guard must never signal a recycled group ID.
        let mut owned = group_ownership.lock();
        match child.try_wait() {
            Ok(Some(_)) => {
                *owned = None;
                // Direct child is done. Loop once more to drain any final buffered
                // bytes; the `child_exited` guard above then breaks us out.
                child_exited = true;
            }
            Ok(None) => {}   // still running
            Err(_) => {
                *owned = None;
                break; // child identity is no longer observable; never signal it
            }
        }
    }

    let exit_code = loop {
        let mut owned = group_ownership.lock();
        match child.try_wait() {
            Ok(Some(status)) => {
                *owned = None;
                break status.exit_code() as i32;
            }
            Err(_) => {
                *owned = None;
                break -1;
            }
            Ok(None) => {}
        }
        drop(owned);
        // EOF can precede exit; never hold the ownership lock across a
        // blocking wait, or the timeout guard could not kill the child.
        std::thread::sleep(Duration::from_millis(PTY_POLL_INTERVAL_MS as u64));
    };
    (output.finish(), exit_code)
}

/// Split raw PTY output at the wrapper's shell-state sentinel: returns the
/// user's output and the state lines that follow the sentinel (`pwd`, then the
/// `env` dump). Works on raw bytes so it also applies to a retained tail (#442).
///
/// The sentinel line counts when nothing but escape sequences and whitespace
/// precede it since the last `\n` or `\r` (a spinner's `\r\x1b[K` or a
/// reset-on-exit `\x1b[0m` must not hide it) and a line ending or the end of
/// the stream follows; the last such line wins. The wrapper prints a newline
/// before the sentinel so output without a trailing newline cannot glue onto
/// it; one trailing line ending is dropped from the user's output to undo that.
#[cfg(unix)]
fn split_state_block(raw: &[u8]) -> (&[u8], Vec<String>) {
    let needle = SHELL_STATE_SENTINEL.as_bytes();
    let mut end = raw.len();
    while let Some(pos) = raw[..end].windows(needle.len()).rposition(|w| w == needle) {
        let line_start = raw[..pos]
            .iter()
            .rposition(|&b| b == b'\n' || b == b'\r')
            .map_or(0, |i| i + 1);
        let rest = &raw[pos + needle.len()..];
        let own_line = strip_ansi(&String::from_utf8_lossy(&raw[line_start..pos]))
            .trim()
            .is_empty()
            && (rest.is_empty() || rest.starts_with(b"\n") || rest.starts_with(b"\r\n"));
        if own_line {
            let state = strip_ansi(&String::from_utf8_lossy(rest));
            let user = &raw[..line_start];
            let user = user
                .strip_suffix(b"\r\n")
                .or_else(|| user.strip_suffix(b"\n"))
                .unwrap_or(user);
            // `rest` opens with the sentinel line's own line ending; skip it.
            return (user, state.lines().skip(1).map(str::to_string).collect());
        }
        end = pos + needle.len() - 1;
    }
    (raw, Vec::new())
}

/// Turn captured PTY output into the text shown to the model plus the shell
/// state lines, with the spill trailer labelled `Full output:`.
#[cfg(unix)]
fn render_pty_output(captured: Captured, spill_path: &Path) -> (String, Vec<String>) {
    render_captured_pty(captured, spill_path, "Full output")
}

/// Turn captured PTY output into the text shown to the model plus the shell
/// state lines. ANSI codes are stripped and the final newline dropped; output
/// larger than the head + tail windows keeps only those windows, and the full
/// output is spilled to `spill_path` with a `<spill_label>:` trailer (#442). The
/// shell-state block (it carries the environment) is never written to disk.
#[cfg(unix)]
fn render_captured_pty(
    captured: Captured,
    spill_path: &Path,
    spill_label: &str,
) -> (String, Vec<String>) {
    match captured {
        Captured::Complete(raw) => {
            let (user, state) = split_state_block(&raw);
            let text = strip_ansi(&String::from_utf8_lossy(user));
            let text = text.strip_suffix('\n').unwrap_or(&text);
            let output = match bound_head_tail(text) {
                Some(bounded) => with_output_trailer(
                    bounded,
                    spill_bytes(spill_path, text.as_bytes()),
                    spill_label,
                ),
                None => text.to_string(),
            };
            (output, state)
        }
        Captured::Truncated {
            head,
            tail,
            omitted,
            spill,
        } => {
            let (tail, state) = split_state_block(&tail);
            // The stream overflowed memory: the spill file holds the raw PTY
            // bytes (head + dropped middle); finish it with the user's tail.
            let spilled = finish_spill(spill, tail);
            // The rolling tail starts mid-line (possibly mid-char or mid-escape):
            // begin at the next full line.
            let tail = match tail.iter().position(|&b| b == b'\n') {
                Some(i) => &tail[i + 1..],
                None => tail,
            };
            let head_text = strip_ansi(&String::from_utf8_lossy(&head));
            let tail_text = strip_ansi(&String::from_utf8_lossy(tail));
            let tail_text = tail_text.strip_suffix('\n').unwrap_or(&tail_text);
            let head = head_window(&head_text, OUTPUT_WINDOW_LINES, OUTPUT_WINDOW_BYTES);
            let tail = tail_window(tail_text, OUTPUT_WINDOW_LINES, OUTPUT_WINDOW_BYTES);
            let omitted =
                omitted + (head_text.len() - head.len() + tail_text.len() - tail.len()) as u64;
            let output = join_head_tail(head, tail, &format!("about {omitted} bytes"));
            (with_output_trailer(output, spilled, spill_label), state)
        }
    }
}

/// Kills a spawned child's whole process tree when dropped (a cancelled
/// tool call drops its future), unless disarmed after a normal exit. Used by
/// the tools that spawn plain child processes (PowerShell, formatters); the
/// child must be started with [`isolate_process_group`] on Unix so its
/// descendants share its group. `kill_on_drop(true)` alone only kills the
/// direct child.
pub(crate) struct ChildTreeGuard {
    #[cfg(unix)]
    inner: UnixProcessGroupGuard,
    #[cfg(windows)]
    inner: WindowsProcessTreeGuard,
}

impl ChildTreeGuard {
    pub(crate) fn new(pid: Option<u32>) -> Self {
        #[cfg(not(any(unix, windows)))]
        let _ = pid;
        Self {
            #[cfg(unix)]
            inner: UnixProcessGroupGuard::new(pid),
            #[cfg(windows)]
            inner: WindowsProcessTreeGuard::new(pid),
        }
    }

    /// The child exited on its own: nothing left to kill.
    pub(crate) fn disarm(&mut self) {
        #[cfg(any(unix, windows))]
        self.inner.disarm();
    }

    /// Kill the tree now (timeout path).
    pub(crate) fn kill_now(&mut self) {
        #[cfg(any(unix, windows))]
        self.inner.kill_now();
    }
}

/// Start the child in its own process group (Unix) so [`ChildTreeGuard`]
/// can kill it with its descendants; a no-op elsewhere.
pub(crate) fn isolate_process_group(cmd: &mut Command) {
    #[cfg(unix)]
    cmd.process_group(0);
    #[cfg(not(unix))]
    let _ = cmd;
}

// ---------------------------------------------------------------------------
// Windows fallback (cmd.exe, no PTY)
// ---------------------------------------------------------------------------

/// Windows counterpart of `PtyKillGuard` (#391). `tokio::process::Child` is not
/// killed on drop, and even `kill_on_drop(true)` / `Child::kill` only terminate
/// `cmd.exe` itself — its children (e.g. `python.exe`) would keep running. If
/// the future driving `run_windows_fallback` is dropped mid-command (turn
/// cancelled / task aborted), this guard kills the whole process tree with
/// `taskkill /T /F`.
///
/// The guard is disarmed on normal completion and fired explicitly on timeout.
#[cfg(windows)]
struct WindowsProcessTreeGuard {
    /// Root PID of the tree; `None` when there is nothing (left) to kill.
    pid: Option<u32>,
}

#[cfg(windows)]
impl WindowsProcessTreeGuard {
    fn new(pid: Option<u32>) -> Self {
        Self { pid }
    }

    /// The command finished on its own — there is nothing left to kill.
    fn disarm(&mut self) {
        self.pid = None;
    }

    /// Kill the process tree now (timeout path) and disarm so `Drop` is a no-op.
    fn kill_now(&mut self) {
        if let Some(pid) = self.pid.take() {
            kill_process_tree(pid);
        }
    }
}

#[cfg(windows)]
impl Drop for WindowsProcessTreeGuard {
    fn drop(&mut self) {
        // Future dropped before completion (cancel / abort): don't leak the tree.
        self.kill_now();
    }
}

/// Forcefully terminate `pid` and every descendant. Runs synchronously so the
/// tree is gone by the time the guard's drop returns; failures are ignored
/// (the process may already have exited).
#[cfg(windows)]
fn kill_process_tree(pid: u32) {
    use std::os::windows::process::CommandExt;
    // Keep taskkill from flashing a console window when the host is a GUI app.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let _ = std::process::Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status();
}

#[cfg(windows)]
async fn run_windows_fallback(
    command: &str,
    effective_cwd: &PathBuf,
    timeout_dur: Duration,
    timeout_ms: u64,
    spill_dir: &Path,
) -> ToolResult {
    let mut child = match Command::new("cmd")
        .arg("/C")
        .arg(command)
        .current_dir(effective_cwd)
        .envs(CHILD_ENV)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => return ToolResult::error(format!("Failed to spawn command: {}", e)),
    };

    // Kill-on-drop guard: if this future is dropped mid-command (turn cancelled)
    // the guard fires and kills cmd.exe and all of its children (#391).
    let mut guard = WindowsProcessTreeGuard::new(child.id());

    // Drain both pipes concurrently with bounded per-line reads and an
    // accumulator that spills the dropped middle (#465): reading each stream
    // fully into memory first could be starved by the other pipe and grew
    // without bound on a newline-free stream.
    let spill_path = spill_dir.join(format!("{}.txt", uuid::Uuid::new_v4()));
    let full = Arc::new(parking_lot::Mutex::new(OutputAccumulator::new(
        RAW_HEAD_BYTES,
        RAW_TAIL_BYTES,
        Some(spill_path.clone()),
    )));
    let result = {
        let mut stdout = child
            .stdout
            .take()
            .map(|s| BgLineReader::new(BufReader::new(s)).capture(full.clone(), b""));
        let mut stderr = child
            .stderr
            .take()
            .map(|s| BgLineReader::new(BufReader::new(s)).capture(full.clone(), b"STDERR: "));
        let drain = async {
            while stdout.is_some() || stderr.is_some() {
                tokio::select! {
                    line = async {
                        match stdout.as_mut() {
                            Some(reader) => reader.next_line().await,
                            None => None,
                        }
                    }, if stdout.is_some() => match line {
                        Some(_) => {},
                        None => {
                            stdout = None;
                            continue;
                        }
                    },
                    line = async {
                        match stderr.as_mut() {
                            Some(reader) => reader.next_line().await,
                            None => None,
                        }
                    }, if stderr.is_some() => match line {
                        Some(_) => {},
                        None => {
                            stderr = None;
                            continue;
                        }
                    },
                };
            }
        };
        tokio::time::timeout(timeout_dur, async {
            drain.await;
            child.wait().await
        })
        .await
    };

    match result {
        Ok(status) => {
            guard.disarm();
            let exit_code = status.map(|s| s.code().unwrap_or(-1)).unwrap_or(-1);
            let captured = full.lock().finish();
            let output = render_captured_pipe(captured, &spill_path, false);
            let output = if output.is_empty() {
                "(no output)".to_string()
            } else {
                output
            };
            shell_result(output, exit_code)
        }
        Err(_) => {
            // Kill the whole tree, not just cmd.exe (#391); `child.kill` remains
            // as a fallback should taskkill be unavailable, and reaps the child.
            guard.kill_now();
            let _ = child.kill().await;
            let captured = full.lock().finish();
            let partial = render_captured_pipe(captured, &spill_path, true);
            let mut message = format!("Command timed out after {}ms", timeout_ms);
            if !partial.is_empty() {
                message.push_str("\n\n");
                message.push_str(&partial);
            }
            ToolResult::error(message)
        }
    }
}

/// Render retained pipe bytes, attaching even a small capture after a timeout.
#[cfg(any(windows, test))]
fn render_captured_pipe(captured: Captured, spill_path: &Path, is_partial: bool) -> String {
    let label = if is_partial {
        "Partial output"
    } else {
        "Full output"
    };
    match captured {
        Captured::Complete(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            match bound_head_tail(&text) {
                Some(bounded) => {
                    with_output_trailer(bounded, spill_bytes(spill_path, &bytes), label)
                }
                None if is_partial && !bytes.is_empty() => {
                    with_output_trailer(text.into_owned(), spill_bytes(spill_path, &bytes), label)
                }
                None => text.into_owned(),
            }
        }
        Captured::Truncated {
            head,
            tail,
            omitted,
            spill,
        } => {
            // The stream overflowed the windows: the spill file holds
            // the head plus the dropped middle; finish it with the tail.
            let spilled = finish_spill(spill, &tail);
            // The rolling tail starts mid-line: begin at the next full
            // line so no half line opens the output.
            let tail = match tail.iter().position(|&b| b == b'\n') {
                Some(i) => &tail[i + 1..],
                None => &tail[..],
            };
            let head_text = String::from_utf8_lossy(&head);
            let tail_text = String::from_utf8_lossy(tail);
            let head = head_window(&head_text, OUTPUT_WINDOW_LINES, OUTPUT_WINDOW_BYTES);
            let tail = tail_window(&tail_text, OUTPUT_WINDOW_LINES, OUTPUT_WINDOW_BYTES);
            let omitted =
                omitted + (head_text.len() - head.len() + tail_text.len() - tail.len()) as u64;
            let output = join_head_tail(head, tail, &format!("about {omitted} bytes"));
            with_output_trailer(output, spilled, label)
        }
    }
}

// ---------------------------------------------------------------------------
// Shared result helper
// ---------------------------------------------------------------------------

/// Wrap already-bounded command output in a tool result keyed on the exit code.
fn shell_result(output: String, exit_code: i32) -> ToolResult {
    if exit_code != 0 {
        ToolResult::error(format!("Command exited with code {}\n{}", exit_code, output))
    } else {
        ToolResult::success(output)
    }
}

// ---------------------------------------------------------------------------
// Tool implementation
// ---------------------------------------------------------------------------

#[async_trait]
impl Tool for PtyBashTool {
    // Gates itself: calls `ctx.check_permission*` in `execute()` (#210).
    fn self_gates(&self) -> bool { true }

    fn name(&self) -> &str {
        claurst_core::constants::TOOL_NAME_BASH
    }

    fn description(&self) -> &str {
        "Executes a given bash command in a real terminal (PTY) and returns its output. \
         The working directory and exported variables persist between commands. Pagers are \
         disabled, so git and man never wait for input. Large output \
         is cut to its first and last lines and the full output is saved to a file named in a \
         trailing `Full output: <path>` line; read that file with offset/limit instead of \
         piping through `| head` or `| tail`. Do not chain unrelated commands with separators \
         like `echo \"====\"`; run them as separate calls. Use for running shell commands, \
         scripts, git operations, and system tasks."
    }

    fn permission_level(&self) -> PermissionLevel {
        PermissionLevel::Execute
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "The bash command to execute"
                },
                "description": {
                    "type": "string",
                    "description": "Shown to the user as the approval question: a short question about what this command does, e.g. \"Install the project's npm dependencies?\""
                },
                "timeout": {
                    "type": "number",
                    "description": "Optional timeout in milliseconds (max 600000, default 120000)"
                },
                "run_in_background": {
                    "type": "boolean",
                    "description": "Set to true to run command in the background"
                },
                "notify": {
                    "type": "boolean",
                    "description": "With run_in_background: set to true to be sent the command's output automatically when it finishes, instead of checking with the monitor tool. Use it for builds and tests you are waiting on; leave it off for servers and watchers."
                }
            },
            "required": ["command"]
        })
    }

    async fn execute(&self, input: Value, ctx: &ToolContext) -> ToolResult {
        let params: BashInput = match serde_json::from_value(input) {
            Ok(p) => p,
            Err(e) => return ToolResult::error(format!("Invalid input: {}", e)),
        };

        // `apply_patch <<'EOF' ... EOF` feeds a patch to a program that does
        // not exist here: apply it as ApplyPatch does, with that tool's
        // per-path Edit permission checks, from the shell's current directory.
        if let Some(result) = crate::apply_patch::run_heredoc_invocation(&params.command, ctx).await {
            return result;
        }

        // Permission check
        let reason = params
            .description
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("This will execute a shell command.")
            .to_string();

        if let Err(e) = ctx.check_permission_for_path(
            self.name(),
            &reason,
            std::path::PathBuf::from(&params.command),
            false,
        ) {
            return ToolResult::error(e.to_string());
        }

        // Security classifier — block Critical-risk commands unconditionally.
        // Each simple command of a compound line is classified on its own so
        // `ls; rm -rf /` is caught as well as `rm -rf /`.
        let critical_segment = match claurst_core::shell_scan::scan(&params.command) {
            claurst_core::shell_scan::Scan::Commands(commands) => commands
                .iter()
                .any(|c| classify_bash_command(&c.text()) == BashRiskLevel::Critical),
            claurst_core::shell_scan::Scan::Opaque(_) => false,
        };
        if critical_segment || classify_bash_command(&params.command) == BashRiskLevel::Critical {
            return ToolResult::error(format!(
                "Command blocked: classified as Critical risk by the bash security classifier.\n\
                 Refusing to execute: {}",
                params.command
            ));
        }

        let timeout_ms = params.timeout.min(600_000);
        let timeout_dur = Duration::from_millis(timeout_ms);
        let shell_state_arc = session_shell_state(&ctx.session_id);
        let spill_dir = claurst_core::paths::tool_output_dir();

        // ── Background path ──────────────────────────────────────────────────
        if params.run_in_background {
            let cwd = {
                let state = shell_state_arc.lock();
                state.cwd.clone().unwrap_or_else(|| ctx.working_dir.clone())
            };
            let sandbox = crate::sandbox::profile_for(ctx, &params.command);
            let notifier = if ctx.config.shell_completion_wakeups(params.notify) {
                ctx.completion_notifier.clone()
            } else {
                None
            };
            return run_in_background(params.command, cwd, timeout_ms, &spill_dir, sandbox, notifier).await;
        }

        debug!(command = %params.command, "Executing bash command via PTY");

        // The foreground run owns everything it uses, so Ctrl+B can hand it,
        // still running, to a spawned task (see `move_command_to_background`).
        let command = params.command.clone();
        let shell_state = shell_state_arc.clone();
        #[cfg(windows)]
        let run: std::pin::Pin<Box<dyn std::future::Future<Output = ToolResult> + Send>> = {
            // ── Windows path (no PTY — use cmd.exe fallback) ─────────────────
            let effective_cwd = {
                let state = shell_state.lock();
                state.cwd.clone().unwrap_or_else(|| ctx.working_dir.clone())
            };
            let spill_dir = spill_dir.clone();
            Box::pin(async move {
                run_windows_fallback(&command, &effective_cwd, timeout_dur, timeout_ms, &spill_dir)
                    .await
            })
        };
        // ── Unix PTY path ────────────────────────────────────────────────────
        #[cfg(unix)]
        let run: std::pin::Pin<Box<dyn std::future::Future<Output = ToolResult> + Send>> = {
            let profile = crate::sandbox::profile_for(ctx, &params.command);
            let run_ctx = ctx.clone();
            let base_cwd = ctx.working_dir.clone();
            let spill_dir = spill_dir.clone();
            Box::pin(async move {
                match profile {
                    Some(profile) => {
                        run_pty_sandboxed(
                            &run_ctx,
                            &profile,
                            &command,
                            &shell_state,
                            timeout_dur,
                            timeout_ms,
                            &spill_dir,
                        )
                        .await
                    }
                    None => {
                        run_pty_foreground(
                            &command,
                            &shell_state,
                            &base_cwd,
                            timeout_dur,
                            timeout_ms,
                            &spill_dir,
                        )
                        .await
                    }
                }
            })
        };
        // The run folds its final cwd/env into the session's shell state only
        // while it is still a foreground command: once Ctrl+B moved it, its
        // late end must not change where later commands run.
        let write_back = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let mut run: std::pin::Pin<Box<dyn std::future::Future<Output = ToolResult> + Send>> =
            Box::pin(STATE_WRITE_BACK.scope(write_back.clone(), run));

        // A command the main session itself waits on is a foreground job:
        // Ctrl+B moves it to the background. Commands run by a sub-agent are
        // not (Ctrl+B moves the outermost job, the agent).
        let foreground = claurst_core::agent_registry::current_agent_id()
            .is_none()
            .then(|| {
                let short = &params.command[..params.command.floor_char_boundary(60)];
                claurst_core::foreground_jobs::global_foreground_jobs()
                    .register(format!("bash: {short}"))
            });
        match foreground {
            Some(guard) => {
                tokio::select! {
                    result = &mut run => result,
                    _ = guard.backgrounded() => {
                        drop(guard);
                        // The user asked for it: report back when it ends
                        // unless wake-ups are switched off in the settings.
                        let notifier = if ctx.config.shell_completion_wakeups(Some(true)) {
                            ctx.completion_notifier.clone()
                        } else {
                            None
                        };
                        write_back.store(false, std::sync::atomic::Ordering::SeqCst);
                        move_command_to_background(params.command, run, notifier, timeout_ms)
                    }
                }
            }
            None => run.await,
        }
    }
}

/// Ctrl+B on a running foreground command: keep it running in a spawned
/// task and return to the model at once, as if it had been started with
/// `run_in_background`. The monitor tool sees it (and can cancel it, which
/// drops the run); its output is sent to the session when it ends (when
/// shell completion wake-ups are not switched off).
///
/// Its timeout stays the one it was started with, counted from its start:
/// the same `timeout` limit a `run_in_background` command gets (that path
/// takes the same parameter). It no longer writes its final cwd/env back
/// into the session's shell state (see `STATE_WRITE_BACK`).
fn move_command_to_background(
    command: String,
    run: std::pin::Pin<Box<dyn std::future::Future<Output = ToolResult> + Send>>,
    notifier: Option<CompletionNotifier>,
    timeout_ms: u64,
) -> ToolResult {
    let task_name = format!("bg: {}", &command[..command.floor_char_boundary(60)]);
    let mut task = BackgroundTask::new(&task_name);
    let cancel = tokio_util::sync::CancellationToken::new();
    task.cancel_token = Some(cancel.clone());
    let task_id = global_registry().register(task);
    let id = task_id.clone();
    let command_clone = command.clone();
    let notify = notifier.is_some();
    tokio::spawn(async move {
        let result = tokio::select! {
            result = run => Some(result),
            _ = cancel.cancelled() => None,
        };
        let Some(result) = result else {
            global_registry().update_status(&id, claurst_core::tasks::TaskStatus::Cancelled);
            return;
        };
        global_registry().append_output(&id, &result.content);
        if result.is_error {
            let reason = result.content.lines().next().unwrap_or("failed").to_string();
            global_registry().update_status(&id, claurst_core::tasks::TaskStatus::Failed(reason));
        } else {
            global_registry().complete(&id);
        }
        if let (Some(notifier), Some(task)) = (notifier, global_registry().get(&id)) {
            if task.status != claurst_core::tasks::TaskStatus::Cancelled {
                let state = task.status.to_string();
                notifier.notify(crate::completion_notice(
                    "background-shell",
                    &[("id", &task.id), ("state", &state), ("command", &command_clone)],
                    &task.render_output(),
                ));
            }
        }
    });
    let follow_up = if notify {
        "You will be notified with its output when it finishes; do not poll or sleep for it."
    } else {
        "Check on it with the monitor tool."
    };
    ToolResult::success(format!(
        concat!(
            "The user moved this command to the background; it keeps running.\nTask ID: {}\nCommand: {}\n",
            "It keeps its timeout ({} ms from when it started, the limit a background command gets) ",
            "and will not change this session's working directory or environment when it ends.\n{}",
        ),
        task_id, command, timeout_ms, follow_up
    ))
}

tokio::task_local! {
    /// Set to `false` when a foreground run is moved to the background
    /// (Ctrl+B): the run then leaves the session's shell state alone. A
    /// task-local travels with the run's future into the spawned task.
    static STATE_WRITE_BACK: Arc<std::sync::atomic::AtomicBool>;
}

/// Whether the current run may fold its shell state back (`true` outside a
/// `STATE_WRITE_BACK` scope, e.g. in tests calling the helpers directly).
fn state_write_back_allowed() -> bool {
    STATE_WRITE_BACK
        .try_with(|flag| flag.load(std::sync::atomic::Ordering::SeqCst))
        .unwrap_or(true)
}

/// One finished PTY run, before its shell state is folded back.
#[cfg(unix)]
struct PtyRun {
    output: String,
    exit_code: i32,
    state_lines: Vec<String>,
}

/// Run `command` once in a PTY with the session's persisted shell state and
/// render the bounded output. With a `sandbox` profile the shell runs under
/// Seatbelt (#470). The session's shell state is left untouched; timeouts and
/// spawn failures come back as the finished error result.
#[cfg(unix)]
async fn run_pty_once(
    command: &str,
    shell_state: &parking_lot::Mutex<ShellState>,
    base_cwd: &PathBuf,
    timeout_dur: Duration,
    timeout_ms: u64,
    spill_dir: &Path,
    sandbox: Option<&SeatbeltProfile>,
) -> Result<PtyRun, ToolResult> {
    // Build the wrapper script that restores cwd + captures shell state.
    // Restored env vars are cloned out and later injected into the child's
    // environment (never its argv) — see `apply_restored_env` (#211).
    let (script, restored_env, working_dir_str) = {
        let state = shell_state.lock();
        let script = build_wrapper_script(command, &state, base_cwd);
        let restored_env = state.env_vars.clone();
        let wd = base_cwd.to_string_lossy().into_owned();
        (script, restored_env, wd)
    };

    // run_in_pty owns the timeout so it can KILL the child when it fires
    // (a bare outer timeout would just drop the future and orphan it) (#220).
    let spill_path = spill_dir.join(format!("{}.txt", uuid::Uuid::new_v4()));
    let outcome = run_in_pty(
        &script,
        &working_dir_str,
        &restored_env,
        timeout_dur,
        spill_path.clone(),
        sandbox,
    )
    .await;

    match outcome {
        PtyOutcome::Completed(captured, exit_code) => {
            let (output, state_lines) = render_pty_output(captured, &spill_path);
            Ok(PtyRun {
                output,
                exit_code,
                state_lines,
            })
        }
        PtyOutcome::Failed(e) => Err(ToolResult::error(format!("PTY execution failed: {}", e))),
        PtyOutcome::TimedOut(partial) => {
            let mut message = format!("Command timed out after {}ms", timeout_ms);
            if let Some(partial) = partial {
                // Trim the trailing newline so the block sits under the
                // timeout line.
                message.push_str("\n\n");
                message.push_str(partial.trim_end());
            }
            Err(ToolResult::error(message))
        }
    }
}

/// Fold a run's state block back into the session's shell state and turn it
/// into the tool result.
#[cfg(unix)]
fn finish_pty_run(
    run: PtyRun,
    command: &str,
    shell_state: &parking_lot::Mutex<ShellState>,
) -> ToolResult {
    let PtyRun {
        mut output,
        exit_code,
        state_lines,
    } = run;

    // Update persistent shell state (not for a run moved to the background).
    let write_back = state_write_back_allowed();
    if let Some((new_cwd, env_delta)) = parse_shell_state_block(&state_lines).filter(|_| write_back) {
        let mut state = shell_state.lock();
        state.cwd = Some(new_cwd);
        for (k, v) in env_delta {
            state.env_vars.insert(k, v);
        }
    }

    // Fast-path export capture
    let exports = extract_exports_from_command(command);
    if write_back && !exports.is_empty() {
        let mut state = shell_state.lock();
        for (k, v) in exports {
            state.env_vars.insert(k, v);
        }
    }

    if output.is_empty() {
        output = "(no output)".to_string();
    }
    shell_result(output, exit_code)
}

/// Run `command` unsandboxed in a PTY with the session's persisted shell
/// state, fold the wrapper's state block back into that state, and render the
/// bounded result.
#[cfg(unix)]
async fn run_pty_foreground(
    command: &str,
    shell_state: &parking_lot::Mutex<ShellState>,
    base_cwd: &PathBuf,
    timeout_dur: Duration,
    timeout_ms: u64,
    spill_dir: &Path,
) -> ToolResult {
    match run_pty_once(
        command,
        shell_state,
        base_cwd,
        timeout_dur,
        timeout_ms,
        spill_dir,
        None,
    )
    .await
    {
        Ok(run) => finish_pty_run(run, command, shell_state),
        Err(result) => result,
    }
}

/// Run `command` under `profile`; when it fails like a sandbox denial, offer
/// to rerun it outside the sandbox (#470). An approved rerun starts from the
/// shell state the denied run started from, so a `cd` in the denied run is
/// not applied twice. Otherwise the denied run's result is returned with a
/// note about the sandbox.
#[cfg(unix)]
async fn run_pty_sandboxed(
    ctx: &ToolContext,
    profile: &SeatbeltProfile,
    command: &str,
    shell_state: &parking_lot::Mutex<ShellState>,
    timeout_dur: Duration,
    timeout_ms: u64,
    spill_dir: &Path,
) -> ToolResult {
    let run = match run_pty_once(
        command,
        shell_state,
        &ctx.working_dir,
        timeout_dur,
        timeout_ms,
        spill_dir,
        Some(profile),
    )
    .await
    {
        Ok(run) => run,
        Err(result) => return result,
    };
    if !crate::sandbox::is_likely_sandbox_denied(
        run.exit_code,
        &run.output,
        ctx.config.sandbox.network,
    ) {
        return finish_pty_run(run, command, shell_state);
    }
    let decision = crate::sandbox::request_unsandboxed_retry(ctx, command).await;
    if decision == crate::sandbox::RetryDecision::Approved {
        debug!(command, "Rerunning a sandbox-denied command outside the sandbox");
        return run_pty_foreground(
            command,
            shell_state,
            &ctx.working_dir,
            timeout_dur,
            timeout_ms,
            spill_dir,
        )
        .await;
    }
    let mut result = finish_pty_run(run, command, shell_state);
    result
        .content
        .push_str(&crate::sandbox::denial_note(&ctx.config.sandbox, decision));
    result
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    /// #211: restored env values (secrets) must NOT be baked into the wrapper
    /// script, because that script becomes an argv element of `bash -c`, which is
    /// visible to any local user via `ps auxww` / `/proc/<pid>/cmdline`.
    #[test]
    fn wrapper_script_never_embeds_restored_env_values() {
        let mut state = ShellState::new();
        state
            .env_vars
            .insert("SECRET".to_string(), "topsecret".to_string());
        state
            .env_vars
            .insert("AWS_SECRET_ACCESS_KEY".to_string(), "aws-argv-leak".to_string());

        let base = PathBuf::from("/tmp");
        let script = build_wrapper_script("echo hi", &state, &base);

        // The secret VALUES must never appear in the script string / argv.
        assert!(
            !script.contains("topsecret"),
            "secret value leaked into wrapper script (argv):\n{script}"
        );
        assert!(
            !script.contains("aws-argv-leak"),
            "AWS secret leaked into wrapper script (argv):\n{script}"
        );
        // And there must be no re-exported `export KEY=` lines for restored vars.
        assert!(
            !script.contains("export SECRET="),
            "restored var was re-exported into the script (argv):\n{script}"
        );
        assert!(
            !script.contains("export AWS_SECRET_ACCESS_KEY="),
            "restored var was re-exported into the script (argv):\n{script}"
        );
    }

    /// #211: the value IS delivered to the child — but through its environment
    /// (`CommandBuilder::env`), which is not part of argv. This exercises the
    /// env-plumbing function directly.
    #[test]
    fn restored_env_reaches_child_via_env_map_not_argv() {
        use portable_pty::CommandBuilder;

        let mut env_vars = HashMap::new();
        env_vars.insert("SECRET".to_string(), "topsecret".to_string());

        let mut cmd = CommandBuilder::new("bash");
        cmd.args(["-c", "true"]);
        apply_restored_env(&mut cmd, &env_vars);

        // Value is present in the child's environment...
        assert_eq!(cmd.get_env("SECRET"), Some(OsStr::new("topsecret")));
        // ...and NOT in argv (only `bash -c true`).
        for arg in cmd.get_argv() {
            assert!(
                !arg.to_string_lossy().contains("topsecret"),
                "secret value leaked into CommandBuilder argv: {arg:?}"
            );
        }
    }

    /// #442: output whose cut point lands inside a multibyte char used to panic
    /// on a byte-offset slice. 'é' is 2 bytes; the leading ASCII byte puts every
    /// char boundary on an odd offset, so the even-sized window cuts split one.
    #[test]
    fn render_multibyte_at_cut_does_not_panic() {
        let dir = tempfile::tempdir().unwrap();
        let spill = dir.path().join("out.txt");
        let text = format!("a{}", "é".repeat(60_000));
        let (output, state) =
            render_pty_output(Captured::Complete(text.clone().into_bytes()), &spill);
        assert!(state.is_empty());
        assert!(output.contains("bytes omitted"), "len {}", output.len());
        assert!(output.starts_with('a'));
        assert!(output.ends_with(&format!("é\n\nFull output: {}", spill.display())));
        assert_eq!(std::fs::read_to_string(&spill).unwrap(), text);
    }

    #[test]
    fn render_splits_state_block_from_complete_output() {
        let dir = tempfile::tempdir().unwrap();
        let spill = dir.path().join("out.txt");
        let raw = format!("hello\r\nworld\r\n{SHELL_STATE_SENTINEL}\r\n/tmp\r\nFOO=bar\r\n");
        let (output, state) = render_pty_output(Captured::Complete(raw.into_bytes()), &spill);
        assert_eq!(output, "hello\nworld");
        assert!(!spill.exists(), "output that fits must not spill");
        assert_eq!(state, vec!["/tmp".to_string(), "FOO=bar".to_string()]);
    }

    /// #442 review: escape sequences or a carriage return before the sentinel
    /// (spinner cleanup, colour reset on exit) must not hide the state block.
    #[test]
    fn render_finds_sentinel_after_escape_sequences() {
        let dir = tempfile::tempdir().unwrap();
        let spill = dir.path().join("o.txt");
        for raw in [
            format!("busy\r\x1b[K{SHELL_STATE_SENTINEL}\r\n/tmp\r\n"),
            format!("done\x1b[0m\r\n\x1b[?25h {SHELL_STATE_SENTINEL}\r\n/tmp\r\n"),
        ] {
            let (output, state) = render_pty_output(Captured::Complete(raw.into_bytes()), &spill);
            assert_eq!(state, vec!["/tmp".to_string()]);
            assert!(!output.contains(SHELL_STATE_SENTINEL), "{output:?}");
        }
    }

    /// The newline the wrapper prints before the sentinel keeps output without
    /// a trailing newline apart from it, and is not shown to the model.
    #[tokio::test]
    async fn output_without_trailing_newline_keeps_shell_state() {
        let state = parking_lot::Mutex::new(ShellState::new());
        let spill_dir = tempfile::tempdir().unwrap();
        let result = run_pty_foreground(
            "cd / && printf foo",
            &state,
            &std::env::temp_dir(),
            Duration::from_secs(30),
            30_000,
            spill_dir.path(),
        )
        .await;
        assert_eq!(result.content, "foo");
        assert_eq!(state.lock().cwd, Some(PathBuf::from("/")));

        let result = run_pty_foreground(
            "printf 'a\\n\\n'",
            &state,
            &std::env::temp_dir(),
            Duration::from_secs(30),
            30_000,
            spill_dir.path(),
        )
        .await;
        assert_eq!(result.content, "a\n");
    }

    /// A sentinel embedded in a line of user output is not the state block.
    #[test]
    fn render_ignores_sentinel_inside_a_line() {
        let dir = tempfile::tempdir().unwrap();
        let raw = format!("x{SHELL_STATE_SENTINEL}\n");
        let (output, state) =
            render_pty_output(Captured::Complete(raw.into_bytes()), &dir.path().join("o.txt"));
        assert_eq!(output, format!("x{SHELL_STATE_SENTINEL}"));
        assert!(state.is_empty());
    }

    #[test]
    fn render_truncated_keeps_head_tail_and_state() {
        let tail = format!("partial\nlast line\n{SHELL_STATE_SENTINEL}\n/tmp\n");
        let dir = tempfile::tempdir().unwrap();
        let captured = Captured::Truncated {
            head: b"first line\n".to_vec(),
            tail: tail.into_bytes(),
            omitted: 1000,
            spill: None,
        };
        let (output, state) = render_pty_output(captured, &dir.path().join("o.txt"));
        assert!(output.starts_with("first line"));
        assert!(output.ends_with("last line"));
        assert!(!output.contains("partial"));
        assert!(output.contains("bytes omitted"));
        assert_eq!(state, vec!["/tmp".to_string()]);
    }

    /// #442: TERM is filled in only when the child would otherwise have none,
    /// and the restored session env may override it; the pager / prompt vars
    /// are forced even over a restored `export PAGER=less`.
    #[test]
    fn child_env_forces_pagers_and_defaults_term() {
        use portable_pty::CommandBuilder;

        let mut cmd = CommandBuilder::new("bash");
        cmd.env_remove("TERM");
        apply_child_env(&mut cmd, &HashMap::new());
        assert_eq!(cmd.get_env("TERM"), Some(OsStr::new(DEFAULT_TERM)));
        assert_eq!(cmd.get_env("GIT_PAGER"), Some(OsStr::new("cat")));

        let mut cmd = CommandBuilder::new("bash");
        cmd.env("TERM", "xterm-256color");
        apply_child_env(&mut cmd, &HashMap::new());
        assert_eq!(cmd.get_env("TERM"), Some(OsStr::new("xterm-256color")));

        let restored: HashMap<String, String> = [
            ("TERM", "vt100"),
            ("PAGER", "less"),
            ("GIT_PAGER", "less"),
            ("GIT_TERMINAL_PROMPT", "1"),
            ("SECRET", "kept"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let mut cmd = CommandBuilder::new("bash");
        apply_child_env(&mut cmd, &restored);
        assert_eq!(cmd.get_env("TERM"), Some(OsStr::new("vt100")));
        assert_eq!(cmd.get_env("PAGER"), Some(OsStr::new("cat")));
        assert_eq!(cmd.get_env("GIT_PAGER"), Some(OsStr::new("cat")));
        assert_eq!(cmd.get_env("GIT_TERMINAL_PROMPT"), Some(OsStr::new("0")));
        assert_eq!(cmd.get_env("SECRET"), Some(OsStr::new("kept")));
    }

    /// #442 review: a model `export PAGER=less` does not re-enable paging on
    /// the next call.
    #[tokio::test]
    async fn exported_pager_does_not_survive_into_next_call() {
        let state = parking_lot::Mutex::new(ShellState::new());
        let spill_dir = tempfile::tempdir().unwrap();
        for command in ["export PAGER=less GIT_PAGER=less", "echo \"$PAGER $GIT_PAGER\""] {
            let result = run_pty_foreground(
                command,
                &state,
                &std::env::temp_dir(),
                Duration::from_secs(30),
                30_000,
                spill_dir.path(),
            )
            .await;
            assert!(!result.is_error, "{}", result.content);
            if command.starts_with("echo") {
                assert_eq!(result.content, "cat cat");
            }
        }
    }

    // -----------------------------------------------------------------------
    // Execution tests (#220 / #184) — exercise the live PTY path end-to-end.
    // -----------------------------------------------------------------------

    /// Permission handler that allows everything — for exercising `execute`.
    struct AllowAllHandler;

    impl claurst_core::permissions::PermissionHandler for AllowAllHandler {
        fn check_permission(
            &self,
            _request: &claurst_core::permissions::PermissionRequest,
        ) -> claurst_core::permissions::PermissionDecision {
            claurst_core::permissions::PermissionDecision::Allow
        }

        fn request_permission(
            &self,
            _request: &claurst_core::permissions::PermissionRequest,
        ) -> claurst_core::permissions::PermissionDecision {
            claurst_core::permissions::PermissionDecision::Allow
        }
    }

    fn allow_all_context() -> ToolContext {
        ToolContext {
            working_dir: std::env::temp_dir(),
            permission_mode: claurst_core::config::PermissionMode::Default,
            permission_handler: std::sync::Arc::new(AllowAllHandler),
            cost_tracker: claurst_core::cost::CostTracker::new(),
            session_id: "pty-bash-test".to_string(),
            file_history: std::sync::Arc::new(parking_lot::Mutex::new(
                claurst_core::file_history::FileHistory::new(),
            )),
            current_turn: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            non_interactive: true,
            mcp_manager: None,
            config: claurst_core::config::Config::default(),
            managed_agent_config: None,
            completion_notifier: None,
            pending_permissions: None,
            permission_manager: None,
            user_question_tx: None,
            cancel_token: tokio_util::sync::CancellationToken::new(),
            batch_rejection: Default::default(),
        }
    }

    /// #445: a Critical command behind a harmless first command is still
    /// blocked before anything runs.
    #[tokio::test]
    async fn critical_segment_of_compound_command_is_blocked() {
        let ctx = allow_all_context();
        let result = PtyBashTool
            .execute(json!({ "command": "ls; rm -rf /" }), &ctx)
            .await;
        assert!(result.is_error);
        assert!(result.content.contains("Critical"), "{}", result.content);
    }

    /// #220: a command that exceeds its timeout must have its child KILLED, not
    /// merely dropped. portable_pty does not kill the child on drop, so before
    /// the fix a timed-out command left an orphaned process running to its
    /// natural end. We time out a long `sleep` and then assert the process is
    /// gone.
    #[cfg(not(windows))]
    #[tokio::test]
    async fn timeout_kills_the_child() {
        let tool = PtyBashTool;
        let ctx = allow_all_context();

        // A distinctive duration doubles as a searchable marker for the process.
        let marker = "sleep 31337";
        let input = json!({
            "command": marker,
            "timeout": 500u64, // ms — far shorter than the sleep
        });

        let started = std::time::Instant::now();
        let result = tool.execute(input, &ctx).await;
        let elapsed = started.elapsed();

        assert!(
            result.is_error,
            "a timed-out command should be an error, got: {}",
            result.content
        );
        assert!(
            result.content.contains("timed out"),
            "expected a timeout message, got: {}",
            result.content
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "execute should return shortly after the 500ms timeout, took {:?}",
            elapsed
        );

        // Give the kill a moment to propagate, then assert the sleep is gone.
        tokio::time::sleep(Duration::from_millis(500)).await;
        if let Ok(out) = std::process::Command::new("pgrep")
            .arg("-f")
            .arg(marker)
            .output()
        {
            let pids = String::from_utf8_lossy(&out.stdout);
            let lingering: Vec<&str> = pids.split_whitespace().collect();
            assert!(
                lingering.is_empty(),
                "timed-out child `{marker}` was not killed; still running (pids: {lingering:?})",
            );
        }
    }

    #[tokio::test]
    async fn user_shell_deadline_kills_descendants_and_keeps_partial_output() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("user-shell-child.pid");
        let command = format!(
            "sleep 30 & child=$!; printf '%s' \"$child\" > '{}'; echo before-deadline; wait \"$child\"",
            pid_file.display()
        );
        // Allow shell startup under parallel test/build load; the sleeping child
        // must still be terminated well before its natural 30-second exit.
        let result = tokio::time::timeout(Duration::from_secs(5), run_user_shell(
            &command, dir.path(), Duration::from_millis(1500), dir.path(),
        )).await.expect("explicit user shell must respect its deadline");
        assert!(result.is_error);
        assert!(result.content.contains("timed out"), "{}", result.content);
        assert!(result.content.contains("before-deadline"), "{}", result.content);
        let pid: u32 = std::fs::read_to_string(pid_file).unwrap().parse().unwrap();
        assert_process_stopped(pid).await;
    }

    #[tokio::test]
    async fn user_shell_drains_past_display_cap_without_sigpipe() {
        let dir = tempfile::tempdir().unwrap();
        let result = run_user_shell(
            "awk 'BEGIN { for (i=0; i<600000; i++) print \"y\" }'; printf end-marker",
            dir.path(), Duration::from_secs(10), dir.path(),
        ).await;
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("omitted"), "display must be bounded");
        assert!(result.content.contains("end-marker"));
        let (_, path) = result.content.rsplit_once("Full output: ").unwrap();
        let bytes = std::fs::read(path).unwrap();
        assert!(bytes.ends_with(b"end-marker"));
        assert!(bytes.len() >= 1_200_000);
    }

    /// #465: a timed-out foreground command surfaces what it printed before
    /// the timeout instead of swallowing it, and must not fold a half-finished
    /// run's state block into the session's shell state.
    #[tokio::test]
    async fn timeout_surfaces_partial_output() {
        let state = parking_lot::Mutex::new(ShellState::new());
        let spill_dir = tempfile::tempdir().unwrap();
        let pid_file = spill_dir.path().join("child.pid");
        let command = format!(
            "sleep 30 & child=$!; printf '%s' \"$child\" > '{}'; echo before-timeout; wait \"$child\"",
            pid_file.display()
        );
        let result = run_pty_foreground(
            &command,
            &state,
            &std::env::temp_dir(),
            Duration::from_millis(800),
            800,
            spill_dir.path(),
        )
        .await;
        assert!(result.is_error, "{}", result.content);
        assert!(
            result.content.contains("timed out"),
            "expected the timeout message, got: {}",
            result.content
        );
        assert!(
            result.content.contains("before-timeout"),
            "partial output missing from: {}",
            result.content
        );
        assert_eq!(
            state.lock().cwd,
            None,
            "a timed-out run must not touch the shell state"
        );

        let pid: u32 = std::fs::read_to_string(pid_file).unwrap().parse().unwrap();
        assert_process_stopped(pid).await;
    }

    /// Check this fixture's actual child, never a global command-line marker
    /// shared by other concurrently running tests. Zombies are already dead.
    async fn assert_process_stopped(pid: u32) {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            let output = std::process::Command::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
                .unwrap();
            let state = String::from_utf8_lossy(&output.stdout);
            let state = state.trim();
            if state.is_empty() || state.starts_with('Z') {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "fixture child {pid} survived timeout (state {state})"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// #465: when the output that arrived before the timeout overflows the
    /// windows, it is spilled and the timeout names the file with a
    /// `Partial output:` line instead of orphaning it until the 7-day sweep.
    #[tokio::test]
    async fn timeout_names_the_partial_output_file() {
        let state = parking_lot::Mutex::new(ShellState::new());
        let spill_dir = tempfile::tempdir().unwrap();
        // 1.2 MB of newline-free bytes overflows the RAW_HEAD/RAW_TAIL windows;
        // the trailing sleep keeps the run alive until the timeout.
        let result = run_pty_foreground(
            "head -c 1200000 /dev/zero | tr '\\0' x; sleep 29991",
            &state,
            &std::env::temp_dir(),
            Duration::from_millis(1500),
            1500,
            spill_dir.path(),
        )
        .await;
        assert!(result.is_error, "{}", result.content);
        assert!(
            result.content.contains("timed out"),
            "expected the timeout message, got: {}",
            result.content
        );
        let (_, path) = result.content.rsplit_once("Partial output: ").unwrap();
        let path = PathBuf::from(path);
        assert_eq!(path.parent(), Some(spill_dir.path()));
        let spilled = std::fs::read(&path).unwrap();
        assert!(spilled.len() >= 1_000_000, "spilled: {} bytes", spilled.len());
        assert!(spilled.ends_with(b"x"), "spill must hold the raw tail");
    }

    /// #465: a timed-out background task reports its partial output: the drain
    /// finishes after the child is killed and the file is attached to the task,
    /// not orphaned until the 7-day sweep.
    #[tokio::test]
    async fn background_timeout_still_spills_partial_output() {
        let spill_dir = tempfile::tempdir().unwrap();
        let pid_file = spill_dir.path().join("child.pid");
        let command = format!(
            "awk 'BEGIN {{ for (i=0; i<600000; i++) print \"y\" }}'; sleep 30 & child=$!; printf '%s' \"$child\" > '{}'; wait \"$child\"",
            pid_file.display()
        );
        let started = run_in_background(
            command,
            std::env::temp_dir(),
            1500,
            spill_dir.path(),
            None,
            None,
        )
        .await;
        let task_id = started
            .content
            .lines()
            .find_map(|l| l.strip_prefix("Task ID: "))
            .unwrap()
            .to_string();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let task = loop {
            let task = global_registry().get(&task_id).unwrap();
            if !task.is_running() {
                break task;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed-out background task never reported back"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert!(
            matches!(
                task.status,
                claurst_core::tasks::TaskStatus::Failed(ref reason) if reason.contains("timed out")
            ),
            "{:?}",
            task.status
        );
        assert!(task.output_is_partial);
        assert!(task.render_output().contains("Partial output:"));
        let path = task.output_file.clone().unwrap();
        assert_eq!(path.parent(), Some(spill_dir.path()));
        let spilled = std::fs::read(&path).unwrap();
        assert!(
            spilled.len() >= 1_000_000,
            "spilled: {} bytes",
            spilled.len()
        );
        assert!(
            spilled.ends_with(b"y\n"),
            "lossy tail: {:?}",
            &spilled[spilled.len().saturating_sub(80)..]
        );
        let pid: u32 = std::fs::read_to_string(pid_file).unwrap().parse().unwrap();
        assert_process_stopped(pid).await;
    }

    /// #442: 10 MB of output used to hit the reader's 2 MB head-only cap, after
    /// which nothing drained the pty, the child blocked, and the call timed out.
    /// It must now complete with a head window, a tail window, a private spill
    /// file holding all of it, and the shell state (cwd) still captured from
    /// the end of the stream -- without writing that state (env) to disk.
    #[tokio::test]
    async fn ten_megabytes_of_output_completes_with_head_tail_and_spill() {
        let state = parking_lot::Mutex::new(ShellState::new());
        let base = std::env::temp_dir();
        let spill_dir = tempfile::tempdir().unwrap();
        let started = std::time::Instant::now();
        let result = run_pty_foreground(
            "cd / && yes line | head -n 2000000; echo END",
            &state,
            &base,
            Duration::from_secs(120),
            120_000,
            spill_dir.path(),
        )
        .await;
        assert!(
            !result.is_error,
            "command failed after {:?}: {}",
            started.elapsed(),
            &result.content[..result.content.len().min(200)]
        );
        assert!(result.content.starts_with("line\nline\n"));
        assert!(result.content.contains("line\nEND\n\nFull output: "));
        assert!(result.content.contains("bytes omitted"));
        assert!(
            result.content.len() <= 2 * OUTPUT_WINDOW_BYTES + 400,
            "result not bounded: {} bytes",
            result.content.len()
        );
        assert_eq!(state.lock().cwd, Some(PathBuf::from("/")));

        let (_, path) = result.content.rsplit_once("Full output: ").unwrap();
        let path = PathBuf::from(path);
        assert_eq!(path.parent(), Some(spill_dir.path()));
        let spilled = std::fs::read(&path).unwrap();
        // 2M "line" rows; the pty turns each "\n" into "\r\n".
        assert_eq!(spilled.len(), 2_000_000 * 6 + "END\r\n".len());
        assert!(spilled.ends_with(b"line\r\nEND\r\n"));
        assert!(
            !spilled.windows(SHELL_STATE_SENTINEL.len()).any(|w| w == SHELL_STATE_SENTINEL.as_bytes()),
            "shell-state block (env) leaked into the spill file"
        );
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    /// Start `command` in the background and wait for its task to finish.
    async fn run_background_to_completion(command: &str, spill_dir: &Path) -> BackgroundTask {
        let started =
            run_in_background(command.to_string(), std::env::temp_dir(), 60_000, spill_dir, None, None)
                .await;
        let task_id = started
            .content
            .lines()
            .find_map(|l| l.strip_prefix("Task ID: "))
            .unwrap()
            .to_string();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            let task = global_registry().get(&task_id).unwrap();
            if !task.is_running() {
                return task;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "background task never finished"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn monitor_cancel_kills_background_group_without_completion_notice() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("cancel-child.pid");
        let command = format!(
            "sleep 30 & child=$!; printf '%s' \"$child\" > '{}'; echo ready; wait \"$child\"",
            pid_file.display()
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let notifier = CompletionNotifier::new(move |message| {
            let _ = tx.send(message);
        });
        let started = run_in_background(
            command,
            std::env::temp_dir(),
            60_000,
            dir.path(),
            None,
            Some(notifier),
        )
        .await;
        let task_id = started
            .content
            .lines()
            .find_map(|line| line.strip_prefix("Task ID: "))
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while !pid_file.exists()
                || !global_registry()
                    .get(task_id)
                    .unwrap()
                    .output
                    .iter()
                    .any(|line| line == "ready")
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("background fixture must be ready");
        let pid: u32 = std::fs::read_to_string(pid_file).unwrap().parse().unwrap();
        let result = crate::MonitorTool
            .execute(
                json!({ "action": "cancel", "task_id": task_id }),
                &allow_all_context(),
            )
            .await;
        assert!(!result.is_error, "{}", result.content);
        assert!(
            tokio::time::timeout(Duration::from_secs(3), rx.recv())
                .await
                .expect("cancelled worker must exit promptly")
                .is_none(),
            "user cancellation must not send a completion notice"
        );
        assert_eq!(
            global_registry().get(task_id).unwrap().status,
            claurst_core::tasks::TaskStatus::Cancelled
        );
        assert_process_stopped(pid).await;
    }

    /// Ctrl+B on a foreground command the main session runs: the tool call
    /// returns at once ("moved to the background"), the command keeps
    /// running as a monitor task, and its output is sent back when it ends.
    #[cfg(not(windows))]
    #[tokio::test(flavor = "multi_thread")]
    async fn ctrl_b_moves_a_foreground_command_to_the_background() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut ctx = allow_all_context();
        ctx.completion_notifier = Some(CompletionNotifier::new(move |msg| {
            let _ = tx.send(msg);
        }));
        let command = "sleep 1.5; echo p2-moved-marker";
        let label = format!("bash: {command}");
        let task = tokio::spawn(async move {
            PtyBashTool.execute(json!({ "command": command }), &ctx).await
        });
        let jobs = claurst_core::foreground_jobs::global_foreground_jobs();
        let mut signalled = Vec::new();
        for _ in 0..200 {
            signalled = jobs.background_where(|l| l == label);
            if !signalled.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(signalled, std::slice::from_ref(&label), "registered as a foreground job");
        let started = std::time::Instant::now();
        let result = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("returns without waiting for the command")
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(1), "{:?}", started.elapsed());
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("moved this command to the background"), "{}", result.content);
        let task_id = result
            .content
            .lines()
            .find_map(|l| l.strip_prefix("Task ID: "))
            .expect("task id")
            .to_string();
        assert!(!jobs.labels().contains(&label), "no longer in the foreground");
        let notice = tokio::time::timeout(Duration::from_secs(30), rx.recv())
            .await
            .expect("notice within 30s")
            .expect("notifier called");
        assert!(notice.contains(&format!("id=\"{task_id}\"")), "{notice}");
        assert!(notice.contains(" state=\"completed\""), "{notice}");
        assert!(notice.contains("p2-moved-marker"), "{notice}");
        let task = global_registry().get(&task_id).unwrap();
        assert_eq!(task.status, claurst_core::tasks::TaskStatus::Completed);
    }

    /// A command moved to the background with Ctrl+B and then cancelled
    /// through the monitor store is killed (the PTY guard fires when the run
    /// is dropped) and sends no completion notice.
    #[cfg(not(windows))]
    #[tokio::test(flavor = "multi_thread")]
    async fn monitor_cancel_kills_a_command_moved_to_the_background() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut ctx = allow_all_context();
        ctx.completion_notifier = Some(CompletionNotifier::new(move |msg| {
            let _ = tx.send(msg);
        }));
        let marker = "sleep 31338";
        let label = format!("bash: {marker}");
        let task = tokio::spawn(async move {
            PtyBashTool.execute(json!({ "command": marker }), &ctx).await
        });
        let jobs = claurst_core::foreground_jobs::global_foreground_jobs();
        for _ in 0..200 {
            if !jobs.background_where(|l| l == label).is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let result = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("moved to the background")
            .unwrap();
        let task_id = result
            .content
            .lines()
            .find_map(|l| l.strip_prefix("Task ID: "))
            .expect("task id")
            .to_string();
        // Running in the background now.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let running = std::process::Command::new("pgrep").arg("-f").arg(marker).output();
        if let Ok(out) = &running {
            assert!(!out.stdout.is_empty(), "the moved command keeps running");
        }
        global_registry().cancel(&task_id);
        let mut gone = false;
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            match std::process::Command::new("pgrep").arg("-f").arg(marker).output() {
                Ok(out) if out.stdout.is_empty() => {
                    gone = true;
                    break;
                }
                Ok(_) => {}
                Err(_) => {
                    gone = true; // no pgrep here: nothing to check
                    break;
                }
            }
        }
        assert!(gone, "the cancelled command was killed");
        assert_eq!(
            global_registry().get(&task_id).unwrap().status,
            claurst_core::tasks::TaskStatus::Cancelled
        );
        // Either nothing arrives or the notifier was dropped unused.
        let notice = tokio::time::timeout(Duration::from_millis(300), rx.recv()).await;
        assert!(
            !matches!(notice, Ok(Some(_))),
            "no completion notice for a cancelled command: {notice:?}"
        );
    }

    /// M4: a command moved to the background does not write its final cwd
    /// back into the session (later commands keep running where they did),
    /// and its result says it keeps its timeout.
    #[cfg(not(windows))]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_moved_command_leaves_the_session_shell_state_alone() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("moved-sub");
        std::fs::create_dir(&sub).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut ctx = allow_all_context();
        ctx.session_id = "pty-bash-moved-state".to_string();
        ctx.working_dir = dir.path().to_path_buf();
        ctx.completion_notifier = Some(CompletionNotifier::new(move |msg| {
            let _ = tx.send(msg);
        }));
        let command = format!("cd {} && sleep 1 && echo p2-moved-state", sub.display());
        let label = format!("bash: {}", &command[..command.floor_char_boundary(60)]);
        let run_ctx = ctx.clone();
        let run_command = command.clone();
        let task = tokio::spawn(async move {
            PtyBashTool.execute(json!({ "command": run_command, "timeout": 30000 }), &run_ctx).await
        });
        let jobs = claurst_core::foreground_jobs::global_foreground_jobs();
        for _ in 0..200 {
            if !jobs.background_where(|l| l == label).is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let result = tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
        assert!(result.content.contains("moved this command to the background"), "{}", result.content);
        assert!(result.content.contains("It keeps its timeout (30000 ms"), "{}", result.content);
        assert!(result.content.contains("will not change this session's working directory"));
        let notice = tokio::time::timeout(Duration::from_secs(30), rx.recv()).await.unwrap().unwrap();
        assert!(notice.contains("p2-moved-state"), "{notice}");
        let state = crate::session_shell_state("pty-bash-moved-state");
        assert_ne!(
            state.lock().cwd.as_deref(),
            Some(sub.as_path()),
            "the moved command's `cd` did not leak into the session"
        );
        // A normal foreground `cd` still updates it (write-back unchanged).
        let result = PtyBashTool
            .execute(json!({ "command": format!("cd {}", sub.display()) }), &ctx)
            .await;
        assert!(!result.is_error, "{}", result.content);
        let cwd = state.lock().cwd.clone().expect("cwd recorded");
        assert_eq!(cwd.canonicalize().unwrap(), sub.canonicalize().unwrap());
    }

    /// Commands run inside a sub-agent are never foreground jobs (Ctrl+B
    /// moves the agent, the outermost job).
    #[cfg(not(windows))]
    #[tokio::test]
    async fn commands_inside_an_agent_are_not_foreground_jobs() {
        let ctx = allow_all_context();
        let command = "echo p2-inside-agent";
        let label = format!("bash: {command}");
        let jobs = claurst_core::foreground_jobs::global_foreground_jobs();
        let probe = async {
            for _ in 0..50 {
                assert!(!jobs.labels().contains(&label));
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let run = claurst_core::agent_registry::scope_agent(
            "some-agent".to_string(),
            PtyBashTool.execute(json!({ "command": command }), &ctx),
        );
        let (result, ()) = tokio::join!(run, probe);
        assert!(result.content.contains("p2-inside-agent"), "{}", result.content);
    }

    /// #444: a background command started with a notifier reports back with
    /// a `<background-shell>` notice carrying its state and output.
    #[tokio::test]
    async fn background_completion_sends_a_shell_notice() {
        let spill_dir = tempfile::tempdir().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let notifier = CompletionNotifier::new(move |msg| {
            let _ = tx.send(msg);
        });
        let started = run_in_background(
            "echo done-marker".to_string(),
            std::env::temp_dir(),
            60_000,
            spill_dir.path(),
            None,
            Some(notifier),
        )
        .await;
        assert!(started.content.contains("You will be notified"), "{}", started.content);
        let notice = tokio::time::timeout(Duration::from_secs(30), rx.recv())
            .await
            .expect("notice within 30s")
            .expect("notifier called");
        assert!(notice.starts_with("<background-shell id=\""), "{notice}");
        assert!(notice.contains(" state=\"completed\""), "{notice}");
        assert!(notice.contains(" command=\"echo done-marker\">"), "{notice}");
        assert!(notice.contains("\ndone-marker\n</background-shell>"), "{notice}");
    }

    /// #442 (Monitor path): a chatty background task keeps bounded windows in
    /// the registry and spills its full output to a private file.
    #[tokio::test]
    async fn background_output_is_bounded_and_spilled() {
        let spill_dir = tempfile::tempdir().unwrap();
        let task = run_background_to_completion("seq 1 300000", spill_dir.path()).await;
        assert_eq!(task.status, claurst_core::tasks::TaskStatus::Completed);
        assert_eq!(task.output_line_count(), 300_000);

        let rendered = task.render_output();
        assert!(rendered.starts_with("1\n2\n"));
        assert!(rendered.contains("lines omitted"));
        let path = task.output_file.clone().unwrap();
        assert!(rendered.ends_with(&format!("300000\n\nFull output: {}", path.display())));

        let expected: String = (1..=300_000).map(|i| format!("{i}\n")).collect();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    /// #442: stdout used to be read to EOF before stderr, so a child that
    /// filled the stderr pipe blocked forever. Both pipes now drain together.
    #[tokio::test]
    async fn background_drains_stderr_while_stdout_is_open() {
        let spill_dir = tempfile::tempdir().unwrap();
        let task = run_background_to_completion(
            "head -c 300000 /dev/zero | tr '\\0' x >&2; echo done",
            spill_dir.path(),
        )
        .await;
        assert_eq!(task.status, claurst_core::tasks::TaskStatus::Completed);
        assert!(task.output.iter().any(|l| l == "done"));
    }

    const ENV_PROBE: &str = "echo \"$PAGER $GIT_PAGER $GH_PAGER $GIT_TERMINAL_PROMPT $CLAURST $AGENT $NO_COLOR ${TERM:+term}\"";

    /// #442: the PTY child runs with pagers off, no git prompts, the agent
    /// markers, and a TERM.
    #[tokio::test]
    async fn pty_child_gets_pager_free_agent_env() {
        let state = parking_lot::Mutex::new(ShellState::new());
        let spill_dir = tempfile::tempdir().unwrap();
        let result = run_pty_foreground(
            ENV_PROBE,
            &state,
            &std::env::temp_dir(),
            Duration::from_secs(30),
            30_000,
            spill_dir.path(),
        )
        .await;
        assert!(!result.is_error, "{}", result.content);
        assert_eq!(result.content, "cat cat cat 0 1 1 1 term");
    }

    #[tokio::test]
    async fn background_timeout_spills_small_unterminated_output() {
        let spill_dir = tempfile::tempdir().unwrap();
        // The output has no newline; it must survive when the process group
        // is killed and the reader delivers its pending bounded prefix.
        let started = run_in_background(
            "printf short; { sleep 10 & }; wait".to_string(),
            std::env::temp_dir(),
            1500,
            spill_dir.path(),
            None,
            None,
        )
        .await;
        let task_id = started
            .content
            .lines()
            .find_map(|line| line.strip_prefix("Task ID: "))
            .unwrap();
        let task = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let task = global_registry().get(task_id).unwrap();
                if !task.is_running() {
                    break task;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("timeout must finish after the drain grace");
        assert!(
            matches!(&task.status, claurst_core::tasks::TaskStatus::Failed(reason) if reason.contains("timed out")),
            "unexpected terminal state: {:?}; output: {}", task.status, task.render_output()
        );
        assert!(task.output_is_partial, "timeout did not capture fixture output: {}", task.render_output());
        assert!(task.render_output().contains("Partial output:"));
        let path = task
            .output_file
            .expect("even a small timeout capture must spill");
        assert_eq!(std::fs::read(path).unwrap(), b"short");
    }

    /// Exercise the renderer used by the Windows timeout branch on every
    /// platform: both small captures and spilled tails must survive.
    #[test]
    fn pipe_timeout_renderer_preserves_small_and_large_captures() {
        let spill_dir = tempfile::tempdir().unwrap();
        for size in [5, RAW_HEAD_BYTES + RAW_TAIL_BYTES + 100] {
            let path = spill_dir.path().join(format!("{size}.txt"));
            let expected = vec![b'x'; size];
            let mut capture =
                OutputAccumulator::new(RAW_HEAD_BYTES, RAW_TAIL_BYTES, Some(path.clone()));
            capture.push(&expected);
            let rendered = render_captured_pipe(capture.finish(), &path, true);
            assert!(rendered.contains("Partial output:"));
            assert_eq!(std::fs::read(path).unwrap(), expected);
        }
    }

    /// The display prefix is bounded, but the spill must include the entire
    /// physical line, even when it has no final newline.
    #[tokio::test]
    async fn background_spills_complete_newline_free_output() {
        let spill_dir = tempfile::tempdir().unwrap();
        let task = run_background_to_completion(
            "head -c 1200000 /dev/zero | tr '\\0' x",
            spill_dir.path(),
        )
        .await;
        assert_eq!(task.status, claurst_core::tasks::TaskStatus::Completed);
        let path = task.output_file.as_ref().expect("large output must spill");
        assert!(task.render_output().contains("Full output:"));
        let bytes = std::fs::read(path).unwrap();
        assert_eq!(bytes.len(), 1_200_000);
        assert!(bytes.iter().all(|byte| *byte == b'x'));
        assert!(
            task.output
                .iter()
                .all(|line| line.len() <= MAX_BG_LINE_BYTES)
        );
    }

    #[tokio::test]
    async fn background_keeps_draining_after_one_pipe_closes() {
        let spill_dir = tempfile::tempdir().unwrap();
        for (command, expected) in [
            ("exec 1>&-; sleep 0.05; echo later >&2", "STDERR: later"),
            ("exec 2>&-; sleep 0.05; echo later", "later"),
        ] {
            let task = run_background_to_completion(command, spill_dir.path()).await;
            assert_eq!(task.status, claurst_core::tasks::TaskStatus::Completed);
            assert!(
                task.output.iter().any(|line| line == expected),
                "{:?}",
                task.output
            );
        }
    }

    #[tokio::test]
    async fn background_timeout_includes_wait_after_pipe_eof() {
        let spill_dir = tempfile::tempdir().unwrap();
        let started = run_in_background(
            "exec 1>&- 2>&-; sleep 5".to_string(),
            std::env::temp_dir(),
            100,
            spill_dir.path(),
            None,
            None,
        )
        .await;
        let task_id = started
            .content
            .lines()
            .find_map(|line| line.strip_prefix("Task ID: "))
            .unwrap();
        let task = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let task = global_registry().get(task_id).unwrap();
                if !task.is_running() {
                    break task;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("closed pipes must not bypass the process deadline");
        assert!(
            matches!(task.status,
                claurst_core::tasks::TaskStatus::Failed(ref reason) if reason.contains("timed out")
            ),
            "{:?}",
            task.status
        );
    }

    #[tokio::test]
    async fn bg_reader_preserves_blank_lines() {
        use tokio::io::AsyncWriteExt;
        let (mut writer, mut lines) = bg_reader();
        tokio::spawn(async move {
            writer.write_all(b"\nfirst\n\nlast\n").await.unwrap();
            writer.shutdown().await.unwrap();
        });
        for expected in ["", "first", "", "last"] {
            assert_eq!(lines.next_line().await.as_deref(), Some(expected));
        }
        assert_eq!(lines.next_line().await, None);
    }

    /// #465: non-UTF-8 output no longer ends the drain (`Lines` surfaced the
    /// read error as EOF), and an unterminated final line is still returned.
    #[tokio::test]
    async fn bg_reader_survives_non_utf8_output() {
        use tokio::io::AsyncWriteExt;
        let (mut writer, mut lines) = bg_reader();
        tokio::spawn(async move {
            writer.write_all(b"one\xff\ntwo\xfe").await.unwrap();
            writer.shutdown().await.unwrap();
        });
        assert_eq!(
            lines.next_line().await,
            Some("one\u{FFFD}".to_string()),
            "non-UTF-8 bytes must be lossily decoded, not end the drain"
        );
        assert_eq!(
            lines.next_line().await,
            Some("two\u{FFFD}".to_string()),
            "the unterminated final line must still be delivered"
        );
        assert_eq!(lines.next_line().await, None, "EOF after that");
    }

    /// #465: a line longer than `MAX_BG_LINE_BYTES` is cut there and the rest
    /// of it is drained and discarded, so the next line is intact.
    #[tokio::test]
    async fn bg_reader_cuts_overlong_lines() {
        use tokio::io::AsyncWriteExt;
        let (mut writer, mut lines) = bg_reader();
        let long = format!("{}tail\n", "x".repeat(MAX_BG_LINE_BYTES + 1_000));
        tokio::spawn(async move {
            writer.write_all(long.as_bytes()).await.unwrap();
            writer.write_all(b"after\n").await.unwrap();
            writer.shutdown().await.unwrap();
        });
        let first = lines.next_line().await.unwrap();
        assert_eq!(
            first.len(),
            MAX_BG_LINE_BYTES,
            "the line must be cut at the byte cap"
        );
        assert!(first.chars().all(|c| c == 'x'), "cut line must keep the head");
        assert_eq!(lines.next_line().await, Some("after".to_string()));
        assert_eq!(lines.next_line().await, None);
    }

    /// #465: lines are assembled across underlying buffer boundaries — the
    /// reader must not lose bytes at the edges of the chunks it polls.
    #[tokio::test]
    async fn bg_reader_assembles_lines_across_chunks() {
        use tokio::io::AsyncWriteExt;
        let (mut writer, mut lines) = bg_reader();
        tokio::spawn(async move {
            for _ in 0..50 {
                writer.write_all(b"0123456789").await.unwrap();
            }
            writer.write_all(b"end\nnext\n").await.unwrap();
            writer.shutdown().await.unwrap();
        });
        assert_eq!(
            lines.next_line().await,
            Some(format!("{}end", "0123456789".repeat(50)))
        );
        assert_eq!(lines.next_line().await, Some("next".to_string()));
        assert_eq!(lines.next_line().await, None);
    }

    /// #465: cancel-safety — partial-line state lives in the reader (not in
    /// the future), so dropping a polled `next_line` future mid-read and then
    /// reading again loses nothing.
    #[tokio::test]
    async fn bg_reader_is_cancel_safe() {
        use tokio::io::AsyncWriteExt;
        let (mut writer, mut lines) = bg_reader();
        tokio::spawn(async move {
            writer.write_all(b"first\nsec").await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            writer.write_all(b"ond\nthird\n").await.unwrap();
            writer.shutdown().await.unwrap();
        });
        assert_eq!(lines.next_line().await, Some("first".to_string()));
        // Drop an in-flight poll several times (nothing readable yet): the
        // partial "sec" must survive every cancellation.
        for _ in 0..5 {
            let _ = tokio::time::timeout(Duration::from_millis(5), lines.next_line()).await;
        }
        assert_eq!(lines.next_line().await, Some("second".to_string()));
        assert_eq!(lines.next_line().await, Some("third".to_string()));
        assert_eq!(lines.next_line().await, None);
    }

    // -----------------------------------------------------------------------
    // BgLineReader (#465): byte-based, lossy, bounded line reading.
    // -----------------------------------------------------------------------

    fn bg_reader() -> (
        tokio::io::DuplexStream,
        BgLineReader<BufReader<tokio::io::DuplexStream>>,
    ) {
        let (writer, reader) = tokio::io::duplex(64);
        (writer, BgLineReader::new(BufReader::new(reader)))
    }

    /// Regression test for #184: a tool command that spawns a child which
    /// detaches into its own session (`setsid`) inherits the pty slave. The
    /// read loop must stop once the *direct* child exits instead of blocking on
    /// pty EOF held open by the detached grandchild — otherwise the tool (and the
    /// agent turn) hangs for the grandchild's full lifetime.
    #[cfg(not(windows))]
    #[tokio::test]
    async fn foreground_does_not_hang_on_detached_grandchild() {
        let tool = PtyBashTool;
        let ctx = allow_all_context();

        // `setsid sleep 30` runs in a brand-new session but inherits the pty;
        // `&` lets the wrapper shell return immediately without waiting.
        let input = json!({
            "command": "setsid sleep 30 & echo spawned",
            "timeout": 120000u64,
        });

        let started = std::time::Instant::now();
        let result =
            tokio::time::timeout(Duration::from_secs(10), tool.execute(input, &ctx)).await;
        let elapsed = started.elapsed();

        let result = result.expect(
            "execute hung waiting on the detached grandchild's pty (regression of #184)",
        );
        assert!(
            !result.is_error,
            "command should have succeeded, got: {}",
            result.content
        );
        assert!(
            result.content.contains("spawned"),
            "expected the parent command's output, got: {}",
            result.content
        );
        assert!(
            elapsed < Duration::from_secs(10),
            "execute should return promptly after the direct child exits, took {:?}",
            elapsed
        );
    }

    /// A context for the Seatbelt tests: the default settings (sandbox
    /// `workspace-write`, network off) rooted at `workspace`, with its own
    /// session so no other test's shell state (cwd) leaks in.
    #[cfg(target_os = "macos")]
    fn sandboxed_context(workspace: &Path) -> ToolContext {
        let mut ctx = crate::test_support::allow_all_context(workspace.to_path_buf());
        ctx.session_id = format!("sandbox-test-{}", uuid::Uuid::new_v4());
        ctx
    }

    /// #470: under the default `workspace-write` sandbox a command writes
    /// inside the workspace but not outside it or into `.git`, and `git
    /// status` still works.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn seatbelt_confines_writes_to_the_workspace() {
        assert!(claurst_core::sandbox::seatbelt_available());
        let workspace = tempfile::tempdir().unwrap();
        let ctx = sandboxed_context(workspace.path());
        let tool = PtyBashTool;

        let inside = tool
            .execute(json!({ "command": "echo inside > inside.txt" }), &ctx)
            .await;
        assert!(!inside.is_error, "{}", inside.content);
        assert!(workspace.path().join("inside.txt").exists());

        // Outside the workspace, TMPDIR and /tmp, and writable without a sandbox.
        let outside = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("sandbox-probe-{}", uuid::Uuid::new_v4()));
        let denied = tool
            .execute(
                json!({ "command": format!("echo outside > '{}'", outside.display()) }),
                &ctx,
            )
            .await;
        let leaked = outside.exists();
        let _ = std::fs::remove_file(&outside);
        assert!(!leaked, "the sandbox let a write outside the workspace through");
        assert!(denied.is_error, "{}", denied.content);
        assert!(denied.content.contains("Operation not permitted"), "{}", denied.content);
        // Detected as a denial; headless, so nobody is asked and the note explains.
        assert!(denied.content.contains("[sandbox] This command ran in the macOS Seatbelt sandbox (workspace-write)"), "{}", denied.content);

        let init = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(workspace.path())
            .status()
            .unwrap();
        assert!(init.success());
        let status = tool
            .execute(json!({ "command": "git status --short" }), &ctx)
            .await;
        assert!(!status.is_error, "{}", status.content);
        assert!(status.content.contains("inside.txt"), "{}", status.content);

        let git_write = tool
            .execute(json!({ "command": "touch .git/probe" }), &ctx)
            .await;
        assert!(git_write.is_error, "{}", git_write.content);
        assert!(git_write.content.contains("[sandbox]"), "{}", git_write.content);
        assert!(!workspace.path().join(".git/probe").exists());

        // An ordinary failure is not reported as a sandbox denial.
        let failed = tool.execute(json!({ "command": "false" }), &ctx).await;
        assert!(failed.is_error);
        assert!(!failed.content.contains("[sandbox]"), "{}", failed.content);
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use base64::Engine as _;

    /// Distinctive ping count: doubles as a searchable command-line marker and
    /// keeps the command running far longer than the test.
    const MARKER: &str = "31391 127.0.0.1";

    /// PIDs of `cmd.exe` / `PING.EXE` processes whose command line carries
    /// `MARKER`. Queried through WMI via PowerShell; the script is passed with
    /// `-EncodedCommand` to sidestep Windows argument-quoting rules.
    fn marker_pids() -> Vec<u32> {
        let script = format!(
            "(Get-CimInstance Win32_Process -Filter \"(Name='PING.EXE' OR Name='cmd.exe') \
             AND CommandLine LIKE '%{MARKER}%'\").ProcessId"
        );
        let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let encoded = base64::engine::general_purpose::STANDARD.encode(utf16);
        let out = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-EncodedCommand", &encoded])
            .output()
            .expect("failed to run powershell");
        String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .filter_map(|p| p.parse().ok())
            .collect()
    }

    /// #391: dropping the `run_windows_fallback` future mid-command must kill
    /// cmd.exe AND its children, not leave them running to completion.
    #[tokio::test]
    async fn dropping_the_future_kills_the_process_tree() {
        let cwd = std::env::temp_dir();
        let command = format!("ping -n {MARKER}");
        let spill_dir = tempfile::tempdir().unwrap();
        // Boxed (not `tokio::pin!`) so `drop(fut)` really drops the future.
        let mut fut = Box::pin(run_windows_fallback(
            &command,
            &cwd,
            Duration::from_secs(120),
            120_000,
            spill_dir.path(),
        ));

        // Let the command start, then confirm both cmd.exe and ping.exe are up.
        tokio::select! {
            res = &mut fut => panic!("command finished unexpectedly: {}", res.content),
            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
        }
        let before = marker_pids();
        assert!(
            before.len() >= 2,
            "expected cmd.exe and ping.exe to be running, found pids {before:?}"
        );

        // Cancel: drop the in-flight future.
        drop(fut);

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let lingering = marker_pids();
            if lingering.is_empty() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "process tree survived the dropped future; still running: {lingering:?}"
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
}
