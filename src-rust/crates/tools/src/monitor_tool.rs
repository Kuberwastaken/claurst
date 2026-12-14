// monitor_tool.rs — Monitor background tasks
//
// Provides a "monitor" tool that lets the agent inspect background tasks
// started via BashTool with run_in_background=true.  Supports listing all
// tasks, checking the status or output of a specific task, and cancelling a
// running task.

use crate::{PermissionLevel, Tool, ToolContext, ToolResult};
use async_trait::async_trait;
use claurst_core::tasks::{global_registry, TaskStatus};
use serde::Deserialize;
use serde_json::{json, Value};

pub struct MonitorTool;

/// What [`stop_agent_or_task`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopOutcome {
    /// It was running and has been told to stop; the text says what.
    Stopped(String),
    /// It exists but is not running any more; the text says why.
    NotRunning(String),
    /// No agent or task has that id.
    NotFound,
}

/// Stop the sub-agent or background task `id`: the one stop path TaskStop
/// and `monitor cancel` share. A live agent (sync, background, team member,
/// resumed) is stopped through its registry cancel token, which also stops
/// the agents it started and nothing else; a background task (a shell
/// command, or the monitor entry of a background agent) is cancelled in the
/// task registry (its token, or a signal to a legacy pid-only task) and
/// marked cancelled, so no completion wake-up follows.
pub fn stop_agent_or_task(id: &str) -> StopOutcome {
    let agents = claurst_core::agent_registry::global_agent_registry();
    let agent = agents.get(id);
    let task = global_registry().get(id);
    let agent_live = agent.as_ref().is_some_and(|e| !e.status.is_terminal());
    let task_live = task.as_ref().is_some_and(|t| matches!(t.status, TaskStatus::Running));
    // A live agent without a stop token (none attached yet) cannot be
    // stopped through the registry.
    let agent_stopped = agent_live && agents.cancel(id);
    if task_live {
        if let Some(t) = &task {
            // Owned tasks use their token to kill the complete process
            // group before reaping it. PID fallback is only for legacy
            // tasks without a cancellation loop.
            if let Some(pid) = t.pid.filter(|_| t.cancel_token.is_none()) {
                // On Windows use taskkill; on Unix send SIGTERM.
                #[cfg(windows)]
                {
                    let _ = std::process::Command::new("taskkill")
                        .args(["/PID", &pid.to_string(), "/F"])
                        .output();
                }
                #[cfg(unix)]
                {
                    use std::process::Command;
                    let _ = Command::new("kill")
                        .args(["-TERM", &pid.to_string()])
                        .output();
                }
            }
        }
        // Signal the task's cancellation token (if any) and mark it
        // Cancelled. For an in-process background agent this is the same
        // token as its registry entry's (issue #219); the pid-kill above
        // covers external OS child processes.
        global_registry().cancel(id);
    }
    match (agent, task) {
        (Some(e), _) if agent_stopped => {
            StopOutcome::Stopped(format!("Stopping agent {} ({}).", e.name, e.id))
        }
        (Some(e), _) if agent_live && !task_live => StopOutcome::NotRunning(format!(
            "Agent {} ({}) cannot be stopped yet (it has no stop handle); try again.",
            e.name, e.id
        )),
        (_, Some(_)) if task_live => StopOutcome::Stopped(format!("Task {} cancelled.", id)),
        (Some(e), _) => StopOutcome::NotRunning(format!(
            "Agent {} ({}) has already ended (status: {}).",
            e.name, e.id, e.status
        )),
        (None, Some(t)) => {
            StopOutcome::NotRunning(format!("Task {} is not running (status: {})", id, t.status))
        }
        (None, None) => StopOutcome::NotFound,
    }
}

#[derive(Deserialize)]
struct MonitorInput {
    #[serde(default)]
    action: MonitorAction,
    #[serde(default)]
    task_id: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "snake_case")]
enum MonitorAction {
    #[default]
    List,
    Status,
    Output,
    Cancel,
}

#[async_trait]
impl Tool for MonitorTool {
    fn name(&self) -> &str {
        "monitor"
    }

    fn description(&self) -> &str {
        "Monitor background tasks started with run_in_background=true. \
        List all tasks, check status, retrieve output, or cancel a running task."
    }

    fn permission_level(&self) -> PermissionLevel {
        PermissionLevel::ReadOnly
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["list", "status", "output", "cancel"],
                    "description": "Action to perform. 'list' shows all tasks, 'status'/'output' inspect a specific task, 'cancel' terminates a running task.",
                    "default": "list"
                },
                "task_id": {
                    "type": "string",
                    "description": "Task ID to inspect or cancel. Required for status, output, cancel actions."
                }
            }
        })
    }

    async fn execute(&self, input: Value, _ctx: &ToolContext) -> ToolResult {
        let parsed: MonitorInput = match serde_json::from_value(input) {
            Ok(v) => v,
            Err(e) => return ToolResult::error(format!("Invalid input: {}", e)),
        };

        match parsed.action {
            MonitorAction::List => {
                let tasks = global_registry().list();
                if tasks.is_empty() {
                    return ToolResult::success("No background tasks.");
                }
                let mut lines = vec!["Background tasks:".to_string()];
                for t in &tasks {
                    let status = match &t.status {
                        TaskStatus::Running => "running".to_string(),
                        TaskStatus::Completed => "completed".to_string(),
                        TaskStatus::Failed(msg) => format!("failed: {}", msg),
                        TaskStatus::Cancelled => "cancelled".to_string(),
                    };
                    lines.push(format!("  {} [{}] {}", t.id, status, t.name));
                }
                ToolResult::success(lines.join("\n"))
            }

            MonitorAction::Status => {
                let id = match parsed.task_id {
                    Some(id) => id,
                    None => return ToolResult::error("task_id required for status action"),
                };
                match global_registry().get(&id) {
                    None => ToolResult::error(format!("Task {} not found", id)),
                    Some(t) => {
                        let status = match &t.status {
                            TaskStatus::Running => "running".to_string(),
                            TaskStatus::Completed => "completed (exit 0)".to_string(),
                            TaskStatus::Failed(msg) => format!("failed: {}", msg),
                            TaskStatus::Cancelled => "cancelled".to_string(),
                        };
                        ToolResult::success(format!(
                            "Task: {}\nStatus: {}\nCommand: {}\nOutput lines: {}",
                            t.id,
                            status,
                            t.name,
                            t.output_line_count()
                        ))
                    }
                }
            }

            MonitorAction::Output => {
                let id = match parsed.task_id {
                    Some(id) => id,
                    None => return ToolResult::error("task_id required for output action"),
                };
                match global_registry().get(&id) {
                    None => ToolResult::error(format!("Task {} not found", id)),
                    Some(t) => {
                        // Bounded head + tail windows, never the whole log (#442).
                        let output = t.render_output();
                        if output.is_empty() {
                            ToolResult::success("(no output yet)")
                        } else {
                            ToolResult::success(output)
                        }
                    }
                }
            }

            MonitorAction::Cancel => {
                let id = match parsed.task_id {
                    Some(id) => id,
                    None => return ToolResult::error("task_id required for cancel action"),
                };
                // The same stop path as TaskStop (agents through their
                // registry cancel token, background tasks in the task
                // registry).
                match stop_agent_or_task(&id) {
                    StopOutcome::Stopped(text) => ToolResult::success(text),
                    StopOutcome::NotRunning(text) => ToolResult::error(text),
                    StopOutcome::NotFound => ToolResult::error(format!("Task {} not found", id)),
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monitor_tool_name() {
        assert_eq!(MonitorTool.name(), "monitor");
    }

    #[test]
    fn monitor_schema_has_action_and_task_id() {
        let schema = MonitorTool.input_schema();
        let props = &schema["properties"];
        assert!(props["action"].is_object(), "schema should have 'action' property");
        assert!(props["task_id"].is_object(), "schema should have 'task_id' property");
    }

    #[test]
    fn monitor_schema_is_object() {
        let schema = MonitorTool.input_schema();
        assert!(schema.is_object());
        assert!(schema.get("properties").is_some());
    }

    #[tokio::test]
    async fn monitor_list_empty() {
        // The global registry is shared across tests, so we just verify the
        // tool runs without panicking and returns a success result.
        let tool = MonitorTool;
        let input = json!({"action": "list"});
        let ctx = make_test_ctx();
        let result = tool.execute(input, &ctx).await;
        // Either "No background tasks." or a list — both are successes.
        assert!(!result.is_error, "list action should not return an error: {}", result.content);
    }

    #[tokio::test]
    async fn monitor_status_missing_task_id() {
        let tool = MonitorTool;
        let input = json!({"action": "status"});
        let ctx = make_test_ctx();
        let result = tool.execute(input, &ctx).await;
        assert!(result.is_error);
        assert!(result.content.contains("task_id required"));
    }

    #[tokio::test]
    async fn monitor_output_unknown_task() {
        let tool = MonitorTool;
        let input = json!({"action": "output", "task_id": "nonexistent-uuid-1234"});
        let ctx = make_test_ctx();
        let result = tool.execute(input, &ctx).await;
        assert!(result.is_error);
        assert!(result.content.contains("not found"));
    }

    #[tokio::test]
    async fn monitor_cancel_unknown_task() {
        let tool = MonitorTool;
        let input = json!({"action": "cancel", "task_id": "nonexistent-uuid-5678"});
        let ctx = make_test_ctx();
        let result = tool.execute(input, &ctx).await;
        assert!(result.is_error);
        assert!(result.content.contains("not found"));
    }

    fn make_test_ctx() -> ToolContext {
        use claurst_core::config::Config;
        use claurst_core::permissions::AutoPermissionHandler;
        use std::path::PathBuf;
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;

        let handler = Arc::new(AutoPermissionHandler {
            mode: claurst_core::config::PermissionMode::Default,
        });
        ToolContext {
            working_dir: PathBuf::from("."),
            permission_mode: claurst_core::config::PermissionMode::Default,
            permission_handler: handler,
            cost_tracker: claurst_core::cost::CostTracker::new(),
            session_id: "test-monitor".to_string(),
            file_history: Arc::new(parking_lot::Mutex::new(
                claurst_core::file_history::FileHistory::new(),
            )),
            current_turn: Arc::new(AtomicUsize::new(0)),
            non_interactive: true,
            mcp_manager: None,
            config: Config::default(),
            managed_agent_config: None,
            completion_notifier: None,
            pending_permissions: None,
            permission_manager: None,
            user_question_tx: None,
            cancel_token: tokio_util::sync::CancellationToken::new(),
            batch_rejection: Default::default(),
        }
    }
}
