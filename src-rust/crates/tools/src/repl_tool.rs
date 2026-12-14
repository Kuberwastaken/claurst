// REPLTool: Executes code in a persistent interpreter session.
//
// Tool name: "REPL" (matches TypeScript REPL_TOOL_NAME constant)
//
// The same interpreter process stays alive across multiple tool calls within
// a session. Supports: python3, node, bash (default).
//
// Input: { language?: "python"|"javascript"|"bash", code: string }
// Output: stdout/stderr from the interpreter
//
// Implementation uses per-(session, language) child processes kept alive in a
// global registry.  Code is injected over stdin; a known sentinel string is
// printed after each block so we know when output is complete.

use crate::{PermissionLevel, Tool, ToolContext, ToolResult};
use async_trait::async_trait;
use claurst_core::bash_classifier::{classify_bash_command, BashRiskLevel};
use dashmap::DashMap;
use once_cell::sync::Lazy;
use serde::Deserialize;
use serde_json::{json, Value};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::Mutex;
use tokio::time::timeout;
use tracing::debug;

// ---------------------------------------------------------------------------
// Session registry
// ---------------------------------------------------------------------------

struct ReplSession {
    // The session owns the interpreter: it is spawned with `kill_on_drop`
    // and its process group is killed when the session is dropped (removed
    // from the registry after an error or a cut-off call).
    #[allow(dead_code)]
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    /// A call is (or was) between sending code and reading its sentinel.
    /// Still set when the next call starts means the previous call was
    /// dropped mid-read (cancelled): its output is still in the pipe, so the
    /// session is replaced instead of handing that stale output to the
    /// next call.
    busy: bool,
    #[allow(dead_code)]
    tree: crate::pty_bash::ChildTreeGuard,
}

/// Key: (session_id, language)
///
// TODO(#209): interpreter processes are intentionally kept alive across tool
// calls and are only removed here when they die or on the next call. There is
// currently no session-end teardown hook wired into the app that could kill
// leftover interpreters for a finished session, so we do not attempt it here.
// When such a hook exists, drain REPL_SESSIONS for the ending session_id and
// kill each child. The security gate above is the priority for #209.
static REPL_SESSIONS: Lazy<Arc<DashMap<(String, String), Arc<Mutex<ReplSession>>>>> =
    Lazy::new(|| Arc::new(DashMap::new()));

// ---------------------------------------------------------------------------
// Sentinel values
// The interpreter prints this after executing user code so we know output is done.
// ---------------------------------------------------------------------------

const SENTINEL: &str = "__REPL_DONE_7f3a9b__";

/// Return the command + args to spawn for a given language.
fn interpreter_for(language: &str) -> Option<(&'static str, Vec<&'static str>)> {
    match language {
        "python" | "python3" => Some(("python3", vec!["-u", "-i"])),
        "javascript" | "node" => Some(("node", vec![])),
        "bash" | "" => Some(("bash", vec!["--norc", "--noprofile"])),
        _ => None,
    }
}

/// Build the code block + sentinel emission for the given language.
fn wrap_code(language: &str, code: &str) -> String {
    match language {
        "python" | "python3" => {
            // Wrap in exec() so multi-line blocks work inside `-i` mode.
            // After execution, print the sentinel unconditionally.
            format!(
                "import sys as _sys\ntry:\n    exec({:?})\nexcept Exception as _e:\n    print(repr(_e), file=_sys.stderr)\nprint({:?})\n",
                code, SENTINEL
            )
        }
        "javascript" | "node" => {
            // Node REPL (.load) can't do this inline; use eval via --input-type
            // but since we spawned a bare `node` process we use process.stdout.write.
            format!(
                "try {{ {} }} catch(e) {{ process.stderr.write(String(e) + '\\n') }}\nprocess.stdout.write({:?} + '\\n')\n",
                code, SENTINEL
            )
        }
        _ => {
            // bash: run code, echo sentinel at end
            format!("{}\necho {:?}\n", code, SENTINEL)
        }
    }
}

async fn get_or_spawn_session(
    session_id: &str,
    language: &str,
) -> Result<Arc<Mutex<ReplSession>>, String> {
    let key = (session_id.to_string(), language.to_string());

    // Fast path: session already exists (and is not left over from a call
    // that was cut off mid-read).
    let existing = REPL_SESSIONS.get(&key).map(|entry| entry.clone());
    if let Some(session) = existing {
        if !session.lock().await.busy {
            return Ok(session);
        }
        debug!(session_id, language, "Replacing a REPL session left busy by a cancelled call");
        REPL_SESSIONS.remove(&key);
    }

    // Spawn a new interpreter
    let (cmd, args) = interpreter_for(language)
        .ok_or_else(|| format!("Unsupported language: {}", language))?;

    let mut command = tokio::process::Command::new(cmd);
    command
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    crate::pty_bash::isolate_process_group(&mut command);
    let mut child = command
        .spawn()
        .map_err(|e| format!("Failed to spawn '{}': {}", cmd, e))?;
    let tree = crate::pty_bash::ChildTreeGuard::new(child.id());

    let stdin = child.stdin.take().ok_or("No stdin")?;
    let stdout = child.stdout.take().ok_or("No stdout")?;

    let session = Arc::new(Mutex::new(ReplSession {
        child,
        stdin,
        stdout: BufReader::new(stdout),
        busy: false,
        tree,
    }));

    REPL_SESSIONS.insert(key, session.clone());
    Ok(session)
}

/// Execute code in a session, returning collected output up to the sentinel.
async fn run_in_session(
    session: &Arc<Mutex<ReplSession>>,
    language: &str,
    code: &str,
) -> Result<String, String> {
    let wrapped = wrap_code(language, code);

    let mut guard = session.lock().await;
    guard.busy = true;
    guard
        .stdin
        .write_all(wrapped.as_bytes())
        .await
        .map_err(|e| format!("Write to interpreter stdin failed: {}", e))?;
    guard
        .stdin
        .flush()
        .await
        .map_err(|e| format!("Flush interpreter stdin failed: {}", e))?;

    // Read lines until we see the sentinel, with a timeout
    let mut output_lines: Vec<String> = Vec::new();
    let read_timeout = Duration::from_secs(30);

    loop {
        let mut line = String::new();
        let line_fut = guard.stdout.read_line(&mut line);
        match timeout(read_timeout, line_fut).await {
            Err(_) => {
                return Err(format!(
                    "Interpreter timed out after {}s waiting for output.",
                    read_timeout.as_secs()
                ))
            }
            Ok(Err(e)) => return Err(format!("Read error: {}", e)),
            Ok(Ok(0)) => {
                // EOF — interpreter exited
                return Err("Interpreter exited unexpectedly.".to_string());
            }
            Ok(Ok(_)) => {
                let trimmed = line.trim_end_matches('\n').trim_end_matches('\r');
                if trimmed == SENTINEL {
                    guard.busy = false;
                    break;
                }
                // Strip the Python `>>>` / `...` prompts that -i mode emits
                let clean = trimmed
                    .trim_start_matches(">>> ")
                    .trim_start_matches("... ");
                output_lines.push(clean.to_string());
            }
        }
    }

    Ok(output_lines.join("\n"))
}

// ---------------------------------------------------------------------------
// Tool implementation
// ---------------------------------------------------------------------------

pub struct ReplTool;

#[derive(Debug, Deserialize)]
struct ReplInput {
    code: String,
    #[serde(default)]
    language: Option<String>,
}

#[async_trait]
impl Tool for ReplTool {
    // Gates itself: calls `ctx.check_permission` in `execute()` (#210).
    fn self_gates(&self) -> bool { true }

    fn name(&self) -> &str {
        "REPL"
    }

    fn description(&self) -> &str {
        "Execute code in a persistent interpreter session. The same interpreter process \
         stays alive across multiple tool calls so variables, imports, and state persist \
         between invocations. Supports bash (default), python, and javascript (node)."
    }

    fn permission_level(&self) -> PermissionLevel {
        PermissionLevel::Execute
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "code": {
                    "type": "string",
                    "description": "The code to execute in the interpreter session"
                },
                "language": {
                    "type": "string",
                    "enum": ["bash", "python", "javascript"],
                    "description": "Interpreter language. Defaults to bash."
                }
            },
            "required": ["code"]
        })
    }

    async fn execute(&self, input: Value, ctx: &ToolContext) -> ToolResult {
        let params: ReplInput = match serde_json::from_value(input) {
            Ok(p) => p,
            Err(e) => return ToolResult::error(format!("Invalid input: {}", e)),
        };

        let language = params
            .language
            .as_deref()
            .unwrap_or("bash")
            .to_lowercase();

        // ── Security gate (issue #209) ───────────────────────────────────────
        // REPL executes arbitrary, model-supplied code in a live interpreter, so
        // it must pass the same permission gate as the Bash tool BEFORE any
        // interpreter is spawned or any code is run.  `execute_tool` does not gate
        // on our behalf, so we gate here.  `is_read_only = false` ensures the
        // action is treated as arbitrary execution (never auto-approved in
        // Default/Plan/AcceptEdits modes).
        let preview: String = params.code.chars().take(80).collect::<String>().replace('\n', " ");
        let reason = format!("REPL ({}): {}", language, preview);
        if let Err(e) = ctx.check_permission(self.name(), &reason, false) {
            return ToolResult::error(e.to_string());
        }

        // For shell languages, additionally block Critical-risk commands
        // unconditionally — exactly like the PTY Bash tool does.
        if matches!(language.as_str(), "bash" | "sh" | "")
            && classify_bash_command(&params.code) == BashRiskLevel::Critical
        {
            return ToolResult::error(format!(
                "Command blocked: classified as Critical risk by the bash security classifier.\n\
                 Refusing to execute REPL code: {}",
                preview
            ));
        }

        debug!(
            session = %ctx.session_id,
            language = %language,
            "ReplTool execute"
        );

        let session = match get_or_spawn_session(&ctx.session_id, &language).await {
            Ok(s) => s,
            Err(e) => return ToolResult::error(format!("Failed to start REPL session: {}", e)),
        };

        match run_in_session(&session, &language, &params.code).await {
            Ok(output) => ToolResult::success(output),
            Err(e) => {
                // Remove the dead session so next call spawns a fresh one
                let key = (ctx.session_id.clone(), language.clone());
                REPL_SESSIONS.remove(&key);
                ToolResult::error(format!("REPL error: {}", e))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;

    /// Handler that always asks; combined with `non_interactive = true` this
    /// resolves to a permission denial (mirrors `AskPermissionHandler` in lib.rs).
    struct DenyHandler;
    impl claurst_core::permissions::PermissionHandler for DenyHandler {
        fn check_permission(
            &self,
            _request: &claurst_core::permissions::PermissionRequest,
        ) -> claurst_core::permissions::PermissionDecision {
            claurst_core::permissions::PermissionDecision::Ask {
                reason: "denied in test".to_string(),
            }
        }
        fn request_permission(
            &self,
            request: &claurst_core::permissions::PermissionRequest,
        ) -> claurst_core::permissions::PermissionDecision {
            self.check_permission(request)
        }
    }

    /// Handler that allows everything — used to exercise the Critical-block path.
    struct AllowHandler;
    impl claurst_core::permissions::PermissionHandler for AllowHandler {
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

    fn ctx_with(
        handler: Arc<dyn claurst_core::permissions::PermissionHandler>,
        session_id: &str,
    ) -> ToolContext {
        ToolContext {
            working_dir: std::env::temp_dir(),
            permission_mode: claurst_core::config::PermissionMode::Default,
            permission_handler: handler,
            cost_tracker: claurst_core::cost::CostTracker::new(),
            session_id: session_id.to_string(),
            file_history: Arc::new(parking_lot::Mutex::new(
                claurst_core::file_history::FileHistory::new(),
            )),
            current_turn: Arc::new(AtomicUsize::new(0)),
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

    #[test]
    fn repl_requires_execute_permission_level() {
        assert_eq!(ReplTool.permission_level(), PermissionLevel::Execute);
    }

    #[tokio::test]
    async fn repl_denied_permission_blocks_execution() {
        let ctx = ctx_with(Arc::new(DenyHandler), "repl-deny-test");
        let result = ReplTool
            .execute(
                json!({ "language": "python", "code": "print('should not run')" }),
                &ctx,
            )
            .await;

        assert!(result.is_error, "denied REPL must return an error result");
        // No interpreter should have been spawned for this session/language.
        assert!(
            REPL_SESSIONS
                .get(&("repl-deny-test".to_string(), "python".to_string()))
                .is_none(),
            "no REPL session must be spawned when permission is denied"
        );
    }

    /// A REPL call cut off mid-read (its future dropped: cancelled) must not
    /// hand its late output to the next call: the session is replaced.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_cut_off_call_does_not_leak_output_into_the_next() {
        let ctx = ctx_with(Arc::new(AllowHandler), "repl-cutoff-test");
        let cut = tokio::time::timeout(
            Duration::from_millis(300),
            ReplTool.execute(
                json!({ "language": "bash", "code": "sleep 1; echo late-output" }),
                &ctx,
            ),
        )
        .await;
        assert!(cut.is_err(), "the first call was cut off");
        tokio::time::sleep(Duration::from_millis(1200)).await; // its output lands
        let result = ReplTool
            .execute(json!({ "language": "bash", "code": "echo fresh-output" }), &ctx)
            .await;
        assert!(!result.is_error, "{}", result.content);
        assert_eq!(result.content.trim(), "fresh-output", "no stale output: {:?}", result.content);
        REPL_SESSIONS.remove(&("repl-cutoff-test".to_string(), "bash".to_string()));
    }

    #[tokio::test]
    async fn repl_blocks_critical_bash_even_when_allowed() {
        let ctx = ctx_with(Arc::new(AllowHandler), "repl-critical-test");
        let result = ReplTool
            .execute(json!({ "language": "bash", "code": "rm -rf /" }), &ctx)
            .await;

        assert!(result.is_error, "Critical bash must be blocked");
        assert!(
            result.content.contains("Critical"),
            "block message should mention the Critical classification, got: {}",
            result.content
        );
        assert!(
            REPL_SESSIONS
                .get(&("repl-critical-test".to_string(), "bash".to_string()))
                .is_none(),
            "no bash REPL session must be spawned for a Critical command"
        );
    }
}
