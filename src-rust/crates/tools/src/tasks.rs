// Task management tools: TaskCreate, TaskGet, TaskUpdate, TaskList, TaskStop, TaskOutput.
//
// Implements a simple in-process task store backed by a global Arc<Mutex<HashMap>>.
// Tasks have id, subject, description, status, owner, blocks/blocked-by dependencies,
// and optional output.
//
// Team task list: a task created by a team member belongs to that member's
// team (or to the team named in `team`); team members see their team's tasks
// and the shared (team-less) ones, other teams' tasks are not theirs. The
// owner is an agent id (an agent's id or name resolves to the id; the name is
// kept for display). Blockers are enforced: a task whose `blocked_by` tasks
// are not all completed cannot be claimed (set in_progress, or taken by the
// calling agent as owner). Outside a team (the main session) the store is the
// plain todo list it always was, with the blocker rule added.

use crate::{PermissionLevel, Tool, ToolContext, ToolResult};
use async_trait::async_trait;
use dashmap::DashMap;
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;
use tracing::debug;
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Task store (global singleton)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Pending,
    InProgress,
    Completed,
    Deleted,
    Running, // for background shell tasks
    Failed,
}

impl std::fmt::Display for TaskStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            TaskStatus::Pending => "pending",
            TaskStatus::InProgress => "in_progress",
            TaskStatus::Completed => "completed",
            TaskStatus::Deleted => "deleted",
            TaskStatus::Running => "running",
            TaskStatus::Failed => "failed",
        };
        write!(f, "{}", s)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    pub subject: String,
    pub description: String,
    pub status: TaskStatus,
    /// The owner: an agent id when it names a known agent, else the text
    /// given.
    pub owner: Option<String>,
    /// The owner's display name, when the owner is a known agent.
    #[serde(default)]
    pub owner_name: Option<String>,
    /// The team the task belongs to (`None`: shared / not a team task).
    #[serde(default)]
    pub team: Option<String>,
    /// IDs of tasks this task blocks (i.e., those tasks depend on this one completing).
    pub blocks: Vec<String>,
    /// IDs of tasks that must complete before this task can start.
    pub blocked_by: Vec<String>,
    pub metadata: Option<Value>,
    pub output: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

impl Task {
    fn new(subject: impl Into<String>, description: impl Into<String>) -> Self {
        let now = chrono::Utc::now();
        Self {
            id: Uuid::new_v4().to_string(),
            subject: subject.into(),
            description: description.into(),
            status: TaskStatus::Pending,
            owner: None,
            owner_name: None,
            team: None,
            blocks: vec![],
            blocked_by: vec![],
            metadata: None,
            output: None,
            created_at: now,
            updated_at: now,
        }
    }

    fn to_summary_value(&self) -> Value {
        // Effective blockers: the blocked_by tasks not completed yet.
        let open: Vec<String> = open_blockers(self).into_iter().map(|t| t.id).collect();
        json!({
            "id": self.id,
            "subject": self.subject,
            "status": self.status.to_string(),
            "owner": self.owner,
            "owner_name": self.owner_name,
            "team": self.team,
            "blocked_by": open,
        })
    }

    fn to_full_value(&self) -> Value {
        let open: Vec<String> = open_blockers(self).into_iter().map(|t| t.id).collect();
        json!({
            "id": self.id,
            "subject": self.subject,
            "description": self.description,
            "status": self.status.to_string(),
            "owner": self.owner,
            "owner_name": self.owner_name,
            "team": self.team,
            "blocks": self.blocks,
            "blocked_by": self.blocked_by,
            "open_blockers": open,
            "metadata": self.metadata,
            "output": self.output,
            "created_at": self.created_at.to_rfc3339(),
            "updated_at": self.updated_at.to_rfc3339(),
        })
    }
}

/// Global task store shared across all tool invocations.
/// Public so the TUI can access and display tasks.
pub static TASK_STORE: Lazy<Arc<DashMap<String, Task>>> =
    Lazy::new(|| Arc::new(DashMap::new()));

// ---------------------------------------------------------------------------
// Team scope, owners and blockers
// ---------------------------------------------------------------------------

/// The agent whose loop makes the current tool call: (id, name, team).
/// `None` for the main session.
fn calling_agent() -> Option<(String, String, Option<String>)> {
    let id = claurst_core::agent_registry::current_agent_id()?;
    let entry = claurst_core::agent_registry::global_agent_registry().get(&id);
    Some(match entry {
        Some(e) => (e.id, e.name, e.team_id),
        None => (id.clone(), id, None),
    })
}

/// Resolve an owner given as an agent id or name to `(id, Some(name))`;
/// text that names no known agent is kept as given (`(text, None)`).
pub fn resolve_owner(owner: &str) -> (String, Option<String>) {
    let owner = owner.trim();
    let registry = claurst_core::agent_registry::global_agent_registry();
    let known = registry.known();
    known
        .iter()
        .find(|e| e.id == owner)
        .or_else(|| known.iter().find(|e| e.name == owner))
        .or_else(|| known.iter().find(|e| e.name.eq_ignore_ascii_case(owner)))
        .map(|e| (e.id.clone(), Some(e.name.clone())))
        .unwrap_or_else(|| (owner.to_string(), None))
}

/// The tasks in `task.blocked_by` that are not completed yet (missing,
/// i.e. deleted, blockers do not block). Reads the store; never call it
/// while holding a write guard on the store.
pub fn open_blockers(task: &Task) -> Vec<Task> {
    task.blocked_by
        .iter()
        .filter_map(|id| TASK_STORE.get(id).map(|t| t.value().clone()))
        .filter(|t| t.status != TaskStatus::Completed)
        .collect()
}

/// The error for claiming a task that still has open blockers.
fn blocked_error(task: &Task, open: &[Task]) -> String {
    let list: Vec<String> = open
        .iter()
        .map(|t| format!("{} \"{}\" ({})", t.id, t.subject, t.status))
        .collect();
    format!(
        "Task {} \"{}\" is blocked by {} unfinished task(s): {}. It cannot be claimed or set \
         in_progress until they are completed.",
        task.id,
        task.subject,
        open.len(),
        list.join(", ")
    )
}

/// Can the calling agent see / change `task`? Team members work on their
/// own team's tasks and the shared ones; the main session on all.
fn in_scope(task: &Task, caller_team: Option<&str>) -> bool {
    match (caller_team, task.team.as_deref()) {
        (Some(mine), Some(theirs)) => mine == theirs,
        _ => true,
    }
}

/// Serializes task claims and dependency changes: validation and the write
/// happen under this one lock, so two agents claiming the same task cannot
/// both win, and two edges cannot close a cycle between them.
static CLAIM_LOCK: Lazy<parking_lot::Mutex<()>> = Lazy::new(|| parking_lot::Mutex::new(()));

/// Statuses that mean work on the task has started (a claim).
fn starts_work(status: &TaskStatus) -> bool {
    matches!(status, TaskStatus::InProgress | TaskStatus::Running)
}

/// `true` when making `task_id` blocked by `blocker` would close a cycle:
/// `blocker` is `task_id` or (transitively) waits on it.
fn would_cycle(task_id: &str, blocker: &str) -> bool {
    let mut stack = vec![blocker.to_string()];
    let mut seen = std::collections::HashSet::new();
    while let Some(id) = stack.pop() {
        if id == task_id {
            return true;
        }
        if !seen.insert(id.clone()) {
            continue;
        }
        if let Some(t) = TASK_STORE.get(&id) {
            stack.extend(t.blocked_by.iter().cloned());
        }
    }
    false
}

/// Set a task's status the way the Ctrl+T list does (pending ->
/// in_progress -> completed): the blocker rule applies, so a blocked task
/// cannot be moved to in_progress. Returns the error text when refused.
pub fn set_status_checked(task_id: &str, status: TaskStatus) -> Result<(), String> {
    let _claim = CLAIM_LOCK.lock();
    let task = TASK_STORE
        .get(task_id)
        .map(|t| t.value().clone())
        .ok_or_else(|| format!("Task '{task_id}' not found"))?;
    if starts_work(&status) && !starts_work(&task.status) {
        let open = open_blockers(&task);
        if !open.is_empty() {
            return Err(blocked_error(&task, &open));
        }
    }
    if let Some(mut t) = TASK_STORE.get_mut(task_id) {
        t.status = status;
        t.updated_at = chrono::Utc::now();
    }
    Ok(())
}

/// Add `blocker` to `task_id`'s blocked_by and `task_id` to `blocker`'s
/// blocks (both directions, so either side's tool call keeps them in step).
fn link_blocker(task_id: &str, blocker: &str) {
    if let Some(mut t) = TASK_STORE.get_mut(task_id) {
        if !t.blocked_by.iter().any(|b| b == blocker) {
            t.blocked_by.push(blocker.to_string());
        }
    }
    if let Some(mut b) = TASK_STORE.get_mut(blocker) {
        if !b.blocks.iter().any(|x| x == task_id) {
            b.blocks.push(task_id.to_string());
        }
    }
}

// ---------------------------------------------------------------------------
// TaskCreate
// ---------------------------------------------------------------------------

pub struct TaskCreateTool;

#[derive(Debug, Deserialize)]
struct TaskCreateInput {
    subject: String,
    description: String,
    #[serde(default)]
    metadata: Option<Value>,
    /// Team the task belongs to (default: the calling agent's team).
    #[serde(default)]
    team: Option<String>,
    /// Owner: an agent id or name.
    #[serde(default)]
    owner: Option<String>,
    /// Ids of tasks that must be completed before this one can be claimed.
    #[serde(default, alias = "blockedBy", alias = "addBlockedBy")]
    blocked_by: Option<Vec<String>>,
}

#[async_trait]
impl Tool for TaskCreateTool {
    fn name(&self) -> &str { claurst_core::constants::TOOL_NAME_TASK_CREATE }
    fn description(&self) -> &str {
        "Create a new task to track work items. Returns the task ID. In a team, the task goes \
         on the team's shared task list (owner = an agent id or name; blocked_by = task ids that \
         must be completed before it can be claimed)."
    }
    fn permission_level(&self) -> PermissionLevel { PermissionLevel::None }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "subject": { "type": "string", "description": "Brief title for the task" },
                "description": { "type": "string", "description": "Detailed description of what needs to be done" },
                "metadata": { "type": "object", "description": "Optional arbitrary metadata" },
                "team": { "type": "string", "description": "Team the task belongs to (default: your team, if you are a team member)" },
                "owner": { "type": "string", "description": "Owner: an agent id or name" },
                "blocked_by": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Task ids that must be completed before this task can be claimed"
                }
            },
            "required": ["subject", "description"]
        })
    }

    async fn execute(&self, input: Value, _ctx: &ToolContext) -> ToolResult {
        let params: TaskCreateInput = match serde_json::from_value(input) {
            Ok(p) => p,
            Err(e) => return ToolResult::error(format!("Invalid input: {}", e)),
        };

        let caller = calling_agent();
        let mut task = Task::new(&params.subject, &params.description);
        task.metadata = params.metadata;
        task.team = params
            .team
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .or_else(|| caller.as_ref().and_then(|(_, _, team)| team.clone()));
        if let Some(owner) = params.owner.as_deref().filter(|o| !o.trim().is_empty()) {
            let (id, name) = resolve_owner(owner);
            task.owner = Some(id);
            task.owner_name = name;
        }
        let blockers: Vec<String> = params.blocked_by.unwrap_or_default();
        let _claim = CLAIM_LOCK.lock();
        for blocker in &blockers {
            if !TASK_STORE.contains_key(blocker) {
                return ToolResult::error(format!("blocked_by: task '{}' not found", blocker));
            }
        }
        let task_id = task.id.clone();

        debug!(task_id = %task_id, subject = %params.subject, "Creating task");
        let team = task.team.clone();
        TASK_STORE.insert(task_id.clone(), task);
        for blocker in &blockers {
            link_blocker(&task_id, blocker);
        }

        ToolResult::success(serde_json::to_string_pretty(&json!({
            "task_id": task_id,
            "subject": params.subject,
            "team": team,
            "blocked_by": blockers,
        })).unwrap_or_default())
    }
}

// ---------------------------------------------------------------------------
// TaskGet
// ---------------------------------------------------------------------------

pub struct TaskGetTool;

#[derive(Debug, Deserialize)]
struct TaskGetInput {
    #[serde(alias = "taskId")]
    task_id: String,
}

#[async_trait]
impl Tool for TaskGetTool {
    fn name(&self) -> &str { claurst_core::constants::TOOL_NAME_TASK_GET }
    fn description(&self) -> &str { "Get full details of a task by ID." }
    fn permission_level(&self) -> PermissionLevel { PermissionLevel::None }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "task_id": { "type": "string", "description": "Task ID to retrieve" }
            },
            "required": ["task_id"]
        })
    }

    async fn execute(&self, input: Value, _ctx: &ToolContext) -> ToolResult {
        let params: TaskGetInput = match serde_json::from_value(input) {
            Ok(p) => p,
            Err(e) => return ToolResult::error(format!("Invalid input: {}", e)),
        };

        // Clone before rendering: the full view reads the blocker tasks.
        let task = TASK_STORE.get(&params.task_id).map(|t| t.value().clone());
        let caller_team = calling_agent().and_then(|(_, _, team)| team);
        match task {
            // Another team's task is not this caller's (team scope).
            Some(task) if !in_scope(&task, caller_team.as_deref()) => ToolResult::error(format!(
                "Task '{}' belongs to team '{}', not to your team",
                task.id,
                task.team.as_deref().unwrap_or_default()
            )),
            Some(task) => ToolResult::success(
                serde_json::to_string_pretty(&task.to_full_value()).unwrap_or_default()
            ),
            None => ToolResult::success(
                serde_json::to_string_pretty(&json!(null)).unwrap_or_default()
            ),
        }
    }
}

// ---------------------------------------------------------------------------
// TaskUpdate
// ---------------------------------------------------------------------------

pub struct TaskUpdateTool;

#[derive(Debug, Deserialize)]
struct TaskUpdateInput {
    #[serde(alias = "taskId")]
    task_id: String,
    #[serde(default)]
    subject: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    owner: Option<String>,
    #[serde(default, rename = "addBlocks")]
    add_blocks: Option<Vec<String>>,
    #[serde(default, rename = "addBlockedBy")]
    add_blocked_by: Option<Vec<String>>,
    #[serde(default)]
    metadata: Option<Value>,
    #[serde(default)]
    output: Option<String>,
}

#[async_trait]
impl Tool for TaskUpdateTool {
    fn name(&self) -> &str { claurst_core::constants::TOOL_NAME_TASK_UPDATE }
    fn description(&self) -> &str {
        "Update a task's properties (status, subject, description, owner, blockers). Claim a task \
         by setting status in_progress (you become its owner) or by setting yourself as owner; a \
         task whose blocked_by tasks are not all completed cannot be claimed."
    }
    fn permission_level(&self) -> PermissionLevel { PermissionLevel::None }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "task_id": { "type": "string", "description": "Task ID to update" },
                "subject": { "type": "string" },
                "description": { "type": "string" },
                "status": {
                    "type": "string",
                    "enum": ["pending", "in_progress", "completed", "deleted", "failed"]
                },
                "owner": { "type": "string", "description": "Agent id or name" },
                "addBlocks": { "type": "array", "items": { "type": "string" } },
                "addBlockedBy": { "type": "array", "items": { "type": "string" } },
                "metadata": { "type": "object" },
                "output": { "type": "string" }
            },
            "required": ["task_id"]
        })
    }

    async fn execute(&self, input: Value, _ctx: &ToolContext) -> ToolResult {
        let params: TaskUpdateInput = match serde_json::from_value(input) {
            Ok(p) => p,
            Err(e) => return ToolResult::error(format!("Invalid input: {}", e)),
        };

        // Validation and the write happen under one lock (atomic claims).
        // Validate against a copy first: reading blocker tasks while holding
        // this task's write guard could deadlock on the store's shard.
        let _claim = CLAIM_LOCK.lock();
        let current = match TASK_STORE.get(&params.task_id) {
            Some(t) => t.value().clone(),
            None => return ToolResult::error(format!("Task '{}' not found", params.task_id)),
        };
        let caller = calling_agent();
        let caller_team = caller.as_ref().and_then(|(_, _, team)| team.clone());
        if !in_scope(&current, caller_team.as_deref()) {
            return ToolResult::error(format!(
                "Task '{}' belongs to team '{}', not to your team '{}'",
                current.id,
                current.team.as_deref().unwrap_or_default(),
                caller_team.as_deref().unwrap_or_default()
            ));
        }
        let new_status = match params.status.as_deref() {
            None => None,
            Some(status_str) => Some(match status_str {
                "pending" => TaskStatus::Pending,
                "in_progress" | "in-progress" => TaskStatus::InProgress,
                "completed" => TaskStatus::Completed,
                "deleted" => TaskStatus::Deleted,
                "running" => TaskStatus::Running,
                "failed" => TaskStatus::Failed,
                other => return ToolResult::error(format!("Unknown status: {}", other)),
            }),
        };
        let new_owner = params
            .owner
            .as_deref()
            .filter(|o| !o.trim().is_empty())
            .map(resolve_owner);
        // Claiming: moving the task to a working status (in_progress,
        // running), or the calling agent taking it as its owner. Not allowed
        // while blockers are open, nor (for an agent) while another owner
        // holds it: only the lead (main session) or the human reassigns.
        let starts = new_status.as_ref().is_some_and(starts_work) && !starts_work(&current.status);
        let takes = matches!((&new_owner, &caller), (Some((owner, _)), Some((me, _, _))) if owner == me)
            && current.owner.as_deref() != caller.as_ref().map(|(me, _, _)| me.as_str());
        let reassigns = caller.is_some()
            && new_owner
                .as_ref()
                .is_some_and(|(owner, _)| current.owner.as_deref().is_some_and(|o| o != owner));
        if let (Some((me, _, _)), Some(owner)) = (&caller, current.owner.as_deref()) {
            // Setting a working status on someone else's task counts as a
            // claim too (even when it is already in progress).
            let works = new_status.as_ref().is_some_and(starts_work);
            if (starts || takes || reassigns || works) && owner != me {
                return ToolResult::error(format!(
                    "Task {} \"{}\" is owned by {}; only its owner, the lead or the user can claim or reassign it.",
                    current.id,
                    current.subject,
                    current.owner_name.as_deref().unwrap_or(owner)
                ));
            }
        }
        if starts || takes {
            let open = open_blockers(&current);
            if !open.is_empty() {
                return ToolResult::error(blocked_error(&current, &open));
            }
        }
        // An agent that starts a task without naming an owner claims it.
        let new_owner = new_owner.or_else(|| {
            (starts && current.owner.is_none())
                .then(|| caller.as_ref().map(|(id, name, _)| (id.clone(), Some(name.clone()))))
                .flatten()
        });
        for list in [&params.add_blocks, &params.add_blocked_by].into_iter().flatten() {
            for other in list {
                if other == &current.id {
                    return ToolResult::error("A task cannot block itself.".to_string());
                }
                if !TASK_STORE.contains_key(other) {
                    return ToolResult::error(format!("Task '{}' not found", other));
                }
            }
        }
        // No dependency cycles (they would block both tasks forever).
        for blocker in params.add_blocked_by.iter().flatten() {
            if would_cycle(&current.id, blocker) {
                return ToolResult::error(format!(
                    "Task '{}' cannot be blocked by '{}': '{}' already waits on it (a cycle).",
                    current.id, blocker, blocker
                ));
            }
        }
        for blocked in params.add_blocks.iter().flatten() {
            if would_cycle(blocked, &current.id) {
                return ToolResult::error(format!(
                    "Task '{}' cannot block '{}': it already waits on '{}' (a cycle).",
                    current.id, blocked, blocked
                ));
            }
        }

        let mut task = match TASK_STORE.get_mut(&params.task_id) {
            Some(t) => t,
            None => return ToolResult::error(format!("Task '{}' not found", params.task_id)),
        };

        let mut updated_fields: Vec<&str> = vec![];

        if let Some(subject) = &params.subject {
            task.subject = subject.clone();
            updated_fields.push("subject");
        }
        if let Some(desc) = &params.description {
            task.description = desc.clone();
            updated_fields.push("description");
        }
        if let Some(status) = new_status {
            task.status = status;
            updated_fields.push("status");
        }
        if let Some((owner, owner_name)) = new_owner {
            task.owner = Some(owner);
            task.owner_name = owner_name;
            updated_fields.push("owner");
        }
        if params.add_blocks.is_some() {
            updated_fields.push("blocks");
        }
        if params.add_blocked_by.is_some() {
            updated_fields.push("blocked_by");
        }
        if let Some(meta) = &params.metadata {
            task.metadata = Some(meta.clone());
            updated_fields.push("metadata");
        }
        if let Some(out) = &params.output {
            task.output = Some(out.clone());
            updated_fields.push("output");
        }

        task.updated_at = chrono::Utc::now();

        // Handle deletion
        let task_id = task.id.clone();
        let task_status = task.status.clone();
        drop(task); // release the lock

        // Dependencies, kept in both directions (other tasks' guards are
        // taken one at a time, after this task's was released).
        for blocked in params.add_blocks.iter().flatten() {
            link_blocker(blocked, &task_id);
        }
        for blocker in params.add_blocked_by.iter().flatten() {
            link_blocker(&task_id, blocker);
        }

        if task_status == TaskStatus::Deleted {
            TASK_STORE.remove(&task_id);
        }

        ToolResult::success(serde_json::to_string_pretty(&json!({
            "success": true,
            "task_id": task_id,
            "updated_fields": updated_fields,
        })).unwrap_or_default())
    }
}

// ---------------------------------------------------------------------------
// TaskList
// ---------------------------------------------------------------------------

pub struct TaskListTool;

#[async_trait]
impl Tool for TaskListTool {
    fn name(&self) -> &str { claurst_core::constants::TOOL_NAME_TASK_LIST }
    fn description(&self) -> &str {
        "List all active tasks (excluding deleted/completed). A team member sees its team's tasks \
         and the shared ones; blocked_by lists the unfinished blockers."
    }
    fn permission_level(&self) -> PermissionLevel { PermissionLevel::None }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "include_completed": {
                    "type": "boolean",
                    "description": "Include completed tasks (default false)"
                },
                "team": {
                    "type": "string",
                    "description": "Only this team's tasks (default: your team's and the shared ones)"
                }
            }
        })
    }

    async fn execute(&self, input: Value, _ctx: &ToolContext) -> ToolResult {
        let include_completed = input
            .get("include_completed")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let team_filter = input
            .get("team")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .filter(|t| !t.is_empty());
        let caller_team = calling_agent().and_then(|(_, _, team)| team);

        // Copy first: the summaries read other tasks (blockers), which must
        // not happen while iterating the store.
        let mut selected: Vec<Task> = TASK_STORE
            .iter()
            .map(|entry| entry.value().clone())
            .filter(|task| match task.status {
                TaskStatus::Deleted => false,
                TaskStatus::Completed => include_completed,
                _ => true,
            })
            .filter(|task| match &team_filter {
                Some(team) => task.team.as_deref() == Some(team.as_str()),
                None => in_scope(task, caller_team.as_deref()),
            })
            .collect();
        selected.sort_by(|a, b| a.created_at.cmp(&b.created_at).then_with(|| a.id.cmp(&b.id)));
        let tasks: Vec<Value> = selected.iter().map(Task::to_summary_value).collect();

        ToolResult::success(serde_json::to_string_pretty(&tasks).unwrap_or_default())
    }
}

// ---------------------------------------------------------------------------
// TaskStop
// ---------------------------------------------------------------------------

pub struct TaskStopTool;

#[derive(Debug, Deserialize)]
struct TaskStopInput {
    #[serde(alias = "shell_id")]
    task_id: String,
}

#[async_trait]
impl Tool for TaskStopTool {
    fn name(&self) -> &str { claurst_core::constants::TOOL_NAME_TASK_STOP }
    fn description(&self) -> &str {
        "Stop a running sub-agent (by its agent id; the agents it started stop with it) or a \
         running background task (e.g. a background shell command)."
    }
    fn permission_level(&self) -> PermissionLevel { PermissionLevel::Execute }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "task_id": { "type": "string", "description": "ID of the agent or task to stop" }
            },
            "required": ["task_id"]
        })
    }

    async fn execute(&self, input: Value, _ctx: &ToolContext) -> ToolResult {
        let params: TaskStopInput = match serde_json::from_value(input) {
            Ok(p) => p,
            Err(e) => return ToolResult::error(format!("Invalid input: {}", e)),
        };

        // Agents and background tasks: the same stop path as `monitor
        // cancel` (the agent's registry cancel token).
        let outcome = crate::monitor_tool::stop_agent_or_task(&params.task_id);
        if let crate::monitor_tool::StopOutcome::Stopped(message) = &outcome {
            return ToolResult::success(serde_json::to_string_pretty(&json!({
                "message": message,
                "task_id": params.task_id,
            })).unwrap_or_default());
        }
        if !TASK_STORE.contains_key(&params.task_id) {
            if let crate::monitor_tool::StopOutcome::NotRunning(reason) = outcome {
                return ToolResult::error(reason);
            }
        }

        // Entries of the task list (the store TaskCreate writes).
        match TASK_STORE.get_mut(&params.task_id) {
            Some(mut task) => {
                if task.status != TaskStatus::Running && task.status != TaskStatus::InProgress {
                    return ToolResult::error(format!(
                        "Task '{}' is not running (status: {})",
                        params.task_id, task.status
                    ));
                }
                task.status = TaskStatus::Completed;
                task.updated_at = chrono::Utc::now();
                ToolResult::success(serde_json::to_string_pretty(&json!({
                    "message": "Task stopped",
                    "task_id": params.task_id,
                })).unwrap_or_default())
            }
            None => ToolResult::error(format!("Task '{}' not found", params.task_id)),
        }
    }
}

// ---------------------------------------------------------------------------
// TaskOutput
// ---------------------------------------------------------------------------

pub struct TaskOutputTool;

#[derive(Debug, Deserialize)]
struct TaskOutputInput {
    task_id: String,
    #[serde(default = "default_block")]
    block: bool,
}

fn default_block() -> bool { true }

#[async_trait]
impl Tool for TaskOutputTool {
    fn name(&self) -> &str { claurst_core::constants::TOOL_NAME_TASK_OUTPUT }
    fn description(&self) -> &str { "Get the output of a task." }
    fn permission_level(&self) -> PermissionLevel { PermissionLevel::None }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "task_id": { "type": "string", "description": "Task ID to get output for" },
                "block": { "type": "boolean", "description": "Wait for task to complete (default true)" }
            },
            "required": ["task_id"]
        })
    }

    async fn execute(&self, input: Value, _ctx: &ToolContext) -> ToolResult {
        let params: TaskOutputInput = match serde_json::from_value(input) {
            Ok(p) => p,
            Err(e) => return ToolResult::error(format!("Invalid input: {}", e)),
        };

        // Clone before rendering: the full view reads the blocker tasks.
        let task = TASK_STORE.get(&params.task_id).map(|t| t.value().clone());
        let caller_team = calling_agent().and_then(|(_, _, team)| team);
        match task {
            Some(task) if !in_scope(&task, caller_team.as_deref()) => ToolResult::error(format!(
                "Task '{}' belongs to team '{}', not to your team",
                task.id,
                task.team.as_deref().unwrap_or_default()
            )),
            Some(task) => {
                let retrieval_status = match &task.status {
                    TaskStatus::Completed | TaskStatus::Failed => "success",
                    TaskStatus::Running | TaskStatus::InProgress => {
                        if params.block { "success" } else { "not_ready" }
                    }
                    _ => "success",
                };
                ToolResult::success(serde_json::to_string_pretty(&json!({
                    "retrieval_status": retrieval_status,
                    "task": task.to_full_value(),
                })).unwrap_or_default())
            }
            None => ToolResult::error(format!("Task '{}' not found", params.task_id)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use claurst_core::agent_registry::{global_agent_registry, scope_agent, AgentKind, AgentSpec};
    use claurst_core::cost::CostTracker;

    fn ctx() -> ToolContext {
        use claurst_core::config::Config;
        use claurst_core::permissions::AutoPermissionHandler;
        use std::sync::atomic::AtomicUsize;
        ToolContext {
            working_dir: std::path::PathBuf::from("."),
            permission_mode: claurst_core::config::PermissionMode::Default,
            permission_handler: Arc::new(AutoPermissionHandler {
                mode: claurst_core::config::PermissionMode::Default,
            }),
            cost_tracker: CostTracker::new(),
            session_id: "test-tasks".to_string(),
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

    /// Register a team member in the process registry (unique ids per test).
    fn member(id: &str, name: &str, team: &str) {
        global_agent_registry().register(
            AgentSpec::new(id, name, AgentKind::Team).team(team),
            CostTracker::new(),
        );
    }

    async fn run(tool: &dyn Tool, input: Value) -> ToolResult {
        tool.execute(input, &ctx()).await
    }

    async fn run_as(agent: &str, tool: &dyn Tool, input: Value) -> ToolResult {
        scope_agent(agent.to_string(), tool.execute(input, &ctx())).await
    }

    fn json_of(result: &ToolResult) -> Value {
        assert!(!result.is_error, "{}", result.content);
        serde_json::from_str(&result.content).expect("JSON result")
    }

    async fn create(agent: Option<&str>, input: Value) -> String {
        let result = match agent {
            Some(a) => run_as(a, &TaskCreateTool, input).await,
            None => run(&TaskCreateTool, input).await,
        };
        json_of(&result)["task_id"].as_str().unwrap().to_string()
    }

    fn task(id: &str) -> Task {
        TASK_STORE.get(id).unwrap().value().clone()
    }

    /// T7: a task whose blockers are not completed cannot be claimed (set
    /// in_progress or taken as owner); once they are, the member claims it
    /// and becomes its owner.
    #[tokio::test]
    async fn a_blocked_task_cannot_be_claimed_until_its_blockers_are_done() {
        member("t7-a@alpha", "alice", "alpha-t7");
        let schema = create(Some("t7-a@alpha"), json!({"subject": "write schema", "description": "d"})).await;
        let api = create(
            Some("t7-a@alpha"),
            json!({"subject": "build api", "description": "d", "blocked_by": [schema]}),
        )
        .await;
        assert_eq!(task(&api).team.as_deref(), Some("alpha-t7"), "a member's task is its team's");
        assert_eq!(task(&schema).blocks, vec![api.clone()], "the blocker knows what it blocks");

        // Claim by status: refused, naming the blocker; nothing changes.
        let refused = run_as("t7-a@alpha", &TaskUpdateTool, json!({"task_id": api, "status": "in_progress"})).await;
        assert!(refused.is_error);
        assert!(refused.content.contains("blocked by 1 unfinished task") && refused.content.contains(&schema), "{}", refused.content);
        assert_eq!(task(&api).status, TaskStatus::Pending);
        assert_eq!(task(&api).owner, None);
        // Claim by taking ownership: refused too.
        let refused = run_as("t7-a@alpha", &TaskUpdateTool, json!({"task_id": api, "owner": "alice"})).await;
        assert!(refused.is_error, "{}", refused.content);
        // The TUI path (Ctrl+T, Enter) applies the same rule.
        assert!(set_status_checked(&api, TaskStatus::InProgress).is_err());
        assert_eq!(task(&api).status, TaskStatus::Pending);

        // The blocker is completed: the claim goes through, owner = caller.
        let done = run_as("t7-a@alpha", &TaskUpdateTool, json!({"task_id": schema, "status": "completed"})).await;
        assert!(!done.is_error, "{}", done.content);
        let listed = json_of(&run_as("t7-a@alpha", &TaskListTool, json!({})).await);
        let row = listed.as_array().unwrap().iter().find(|t| t["id"] == api.as_str()).unwrap().clone();
        assert_eq!(row["blocked_by"], json!([]), "no open blockers left");
        let claimed = run_as("t7-a@alpha", &TaskUpdateTool, json!({"task_id": api, "status": "in_progress"})).await;
        assert!(!claimed.is_error, "{}", claimed.content);
        let t = task(&api);
        assert_eq!(t.status, TaskStatus::InProgress);
        assert_eq!(t.owner.as_deref(), Some("t7-a@alpha"), "owner is the agent id");
        assert_eq!(t.owner_name.as_deref(), Some("alice"));
    }

    /// Team scope: members see and change their own team's tasks and the
    /// shared ones, not another team's; the main session sees all.
    #[tokio::test]
    async fn tasks_are_scoped_to_the_team() {
        member("scope-a@red", "ann", "red-scope");
        member("scope-b@blue", "bob", "blue-scope");
        let red = create(Some("scope-a@red"), json!({"subject": "red task", "description": "d"})).await;
        let shared = create(None, json!({"subject": "shared task", "description": "d"})).await;
        assert_eq!(task(&shared).team, None);

        let ids = |v: Value| -> Vec<String> {
            v.as_array().unwrap().iter().map(|t| t["id"].as_str().unwrap().to_string()).collect()
        };
        let blue_view = ids(json_of(&run_as("scope-b@blue", &TaskListTool, json!({})).await));
        assert!(!blue_view.contains(&red), "another team's task is not listed");
        assert!(blue_view.contains(&shared), "shared tasks are listed");
        let red_view = ids(json_of(&run_as("scope-a@red", &TaskListTool, json!({})).await));
        assert!(red_view.contains(&red) && red_view.contains(&shared));
        let main_view = ids(json_of(&run(&TaskListTool, json!({})).await));
        assert!(main_view.contains(&red) && main_view.contains(&shared), "the main session sees all");
        let only_red = ids(json_of(&run(&TaskListTool, json!({"team": "red-scope"})).await));
        assert!(only_red.contains(&red) && !only_red.contains(&shared));

        let refused = run_as("scope-b@blue", &TaskUpdateTool, json!({"task_id": red, "status": "completed"})).await;
        assert!(refused.is_error && refused.content.contains("belongs to team 'red-scope'"), "{}", refused.content);
        assert_eq!(task(&red).status, TaskStatus::Pending);

        // The lead (main session) can file a task for a team explicitly.
        let filed = create(None, json!({"subject": "for red", "description": "d", "team": "red-scope", "owner": "ann"})).await;
        let t = task(&filed);
        assert_eq!(t.team.as_deref(), Some("red-scope"));
        assert_eq!((t.owner.as_deref(), t.owner_name.as_deref()), (Some("scope-a@red"), Some("ann")), "owner name resolves to the id");
    }

    /// Fix round 1 (review finding 7): claims are exclusive (another
    /// agent's task cannot be taken; the lead can reassign), every working
    /// status checks blockers, cycles are refused, TaskGet is team-scoped,
    /// and concurrent claims have exactly one winner.
    #[tokio::test]
    async fn claims_are_exclusive_atomic_and_cycle_free() {
        member("ex-a@ex", "ex alice", "ex-team");
        member("ex-b@ex", "ex bob", "ex-team");
        member("ex-z@other", "ex zed", "ex-other");
        let job = create(Some("ex-a@ex"), json!({"subject": "ex job", "description": "d"})).await;
        let claimed = run_as("ex-a@ex", &TaskUpdateTool, json!({"task_id": job, "status": "in_progress"})).await;
        assert!(!claimed.is_error, "{}", claimed.content);
        // Bob cannot take Alice's task, neither by owner nor by status.
        for input in [json!({"task_id": job, "owner": "ex bob"}), json!({"task_id": job, "status": "running"})] {
            let stolen = run_as("ex-b@ex", &TaskUpdateTool, input).await;
            assert!(stolen.is_error && stolen.content.contains("owned by ex alice"), "{}", stolen.content);
        }
        assert_eq!(task(&job).owner.as_deref(), Some("ex-a@ex"));
        // The lead (main session) can reassign.
        assert!(!run(&TaskUpdateTool, json!({"task_id": job, "owner": "ex bob"})).await.is_error);
        assert_eq!(task(&job).owner.as_deref(), Some("ex-b@ex"));

        // "running" is a claim too: blockers are checked.
        let first = create(None, json!({"subject": "ex first", "description": "d"})).await;
        let second = create(None, json!({"subject": "ex second", "description": "d", "blocked_by": [first]})).await;
        let bypass = run(&TaskUpdateTool, json!({"task_id": second, "status": "running"})).await;
        assert!(bypass.is_error && bypass.content.contains("blocked by"), "{}", bypass.content);
        // Cycles are refused, both ways of adding the edge.
        let cyc = run(&TaskUpdateTool, json!({"task_id": first, "addBlockedBy": [second]})).await;
        assert!(cyc.is_error && cyc.content.contains("cycle"), "{}", cyc.content);
        let cyc = run(&TaskUpdateTool, json!({"task_id": second, "addBlocks": [first]})).await;
        assert!(cyc.is_error && cyc.content.contains("cycle"), "{}", cyc.content);
        let third = create(None, json!({"subject": "ex third", "description": "d", "blocked_by": [second]})).await;
        let cyc = run(&TaskUpdateTool, json!({"task_id": first, "addBlockedBy": [third]})).await;
        assert!(cyc.is_error, "a longer cycle is refused too: {}", cyc.content);

        // TaskGet / TaskOutput are team-scoped.
        let other = run_as("ex-z@other", &TaskGetTool, json!({"task_id": job})).await;
        assert!(other.is_error && other.content.contains("belongs to team 'ex-team'"), "{}", other.content);
        let other = run_as("ex-z@other", &TaskOutputTool, json!({"task_id": job})).await;
        assert!(other.is_error, "{}", other.content);

        // Concurrent claims of one free task: exactly one winner.
        let free = create(None, json!({"subject": "ex race", "description": "d"})).await;
        let mut handles = Vec::new();
        for (i, agent) in ["ex-a@ex", "ex-b@ex"].iter().cycle().take(8).enumerate() {
            let free = free.clone();
            let agent = agent.to_string();
            handles.push(tokio::spawn(async move {
                let _ = i;
                run_as(&agent, &TaskUpdateTool, json!({"task_id": free, "status": "in_progress"})).await
            }));
        }
        let mut winners = std::collections::HashSet::new();
        for h in handles {
            let r = h.await.unwrap();
            if !r.is_error && r.content.contains("\"status\"") {
                winners.insert(task(&free).owner.clone());
            }
        }
        assert_eq!(winners.len(), 1, "one owner for the task: {winners:?}");
    }

    /// Final wave R5: truly concurrent claims. Eight OS threads (each with
    /// its own runtime, all released at once by a barrier) claim the same
    /// free task as eight different agents, 200 times over: every time,
    /// exactly one claim succeeds and the task's owner is that winner.
    #[test]
    fn concurrent_claims_from_threads_have_exactly_one_winner() {
        const THREADS: usize = 8;
        const ROUNDS: usize = 200;
        let agents: Vec<String> = (0..THREADS).map(|i| format!("race-{i}@r5")).collect();
        for (i, id) in agents.iter().enumerate() {
            member(id, &format!("racer {i}"), "r5-team");
        }
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        for round in 0..ROUNDS {
            let free = rt.block_on(create(None, json!({"subject": format!("r5 race {round}"), "description": "d"})));
            let barrier = Arc::new(std::sync::Barrier::new(THREADS));
            let handles: Vec<_> = agents
                .iter()
                .cloned()
                .map(|agent| {
                    let (free, barrier) = (free.clone(), barrier.clone());
                    std::thread::spawn(move || {
                        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
                        barrier.wait();
                        let r = rt.block_on(run_as(
                            &agent,
                            &TaskUpdateTool,
                            json!({"task_id": free, "status": "in_progress"}),
                        ));
                        (agent, !r.is_error)
                    })
                })
                .collect();
            let winners: Vec<String> = handles
                .into_iter()
                .map(|h| h.join().unwrap())
                .filter(|(_, won)| *won)
                .map(|(agent, _)| agent)
                .collect();
            assert_eq!(winners.len(), 1, "round {round}: winners {winners:?}");
            let t = task(&free);
            assert_eq!(t.owner.as_deref(), Some(winners[0].as_str()), "round {round}: the winner owns it");
            assert_eq!(t.status, TaskStatus::InProgress);
        }
    }

    #[tokio::test]
    async fn owners_resolve_dependencies_link_both_ways_and_bad_ids_are_refused() {
        member("own-1@green", "Gus", "green-own");
        let a = create(None, json!({"subject": "a", "description": "d"})).await;
        let b = create(None, json!({"subject": "b", "description": "d"})).await;
        // By id, by name (case-insensitive), and free text for non-agents.
        let set = |owner: &str| json!({"task_id": a, "owner": owner});
        assert!(!run(&TaskUpdateTool, set("own-1@green")).await.is_error);
        assert_eq!(task(&a).owner_name.as_deref(), Some("Gus"));
        assert!(!run(&TaskUpdateTool, set("gus")).await.is_error);
        assert_eq!(task(&a).owner.as_deref(), Some("own-1@green"));
        assert!(!run(&TaskUpdateTool, set("the night shift")).await.is_error);
        assert_eq!((task(&a).owner.as_deref(), task(&a).owner_name.as_deref()), (Some("the night shift"), None));

        // addBlocks on the blocker also fills the other side's blocked_by.
        assert!(!run(&TaskUpdateTool, json!({"task_id": a, "addBlocks": [b]})).await.is_error);
        assert_eq!(task(&b).blocked_by, vec![a.clone()]);
        assert_eq!(task(&a).blocks, vec![b.clone()]);
        assert!(set_status_checked(&b, TaskStatus::InProgress).is_err(), "b is blocked by a");
        assert!(set_status_checked(&a, TaskStatus::InProgress).is_ok());
        assert!(set_status_checked(&a, TaskStatus::Completed).is_ok());
        assert!(set_status_checked(&b, TaskStatus::InProgress).is_ok(), "a done: b can start");

        let selfblock = run(&TaskUpdateTool, json!({"task_id": a, "addBlockedBy": [a]})).await;
        assert!(selfblock.is_error);
        let missing = run(&TaskUpdateTool, json!({"task_id": a, "addBlockedBy": ["no-such-task"]})).await;
        assert!(missing.is_error && missing.content.contains("not found"));
        let missing = run(&TaskCreateTool, json!({"subject": "c", "description": "d", "blocked_by": ["no-such-task"]})).await;
        assert!(missing.is_error);
        // TaskGet shows the open blockers.
        let full = json_of(&run(&TaskGetTool, json!({"task_id": b})).await);
        assert_eq!(full["open_blockers"], json!([]));
    }
}
