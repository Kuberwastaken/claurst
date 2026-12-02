// AgentTool: spawn a sub-agent to handle a complex sub-task.
//
// Lives in cc-query (not cc-tools) to avoid a circular dependency:
//   cc-tools would need cc-query, but cc-query already needs cc-tools.
//
// The AgentTool creates a nested query loop with its own context, enabling
// the model to delegate complex work to specialized sub-agents. Each sub-agent:
//   - Runs its own agentic loop
//   - Has access to all tools (except AgentTool itself, preventing infinite recursion)
//   - Returns its final output as the tool result
//
// New capabilities (TS parity):
//   - `isolation: "worktree"` — run the agent in a dedicated git worktree so
//     file edits don't conflict with the parent checkout or sibling agents.
//   - `run_in_background: true` — fire-and-forget; returns agent_id immediately.
//     Use the `monitor` tool to check completion status/output.
//
// Every sub-agent (sync, background, team member) is registered in the core
// agent registry for the length of its run via `AgentRun`: its loop gets a
// real event sender (progress feeds the registry and the agent event bus)
// and its own cost tracker (per-agent usage, forwarded to the session total).
//
// Each one also runs through an `AgentSession` (attached to its registry
// entry): its own input queue (the user can message it), a transcript store
// (the live view), its history kept after it ends (messaging it resumes it),
// and single-turn interrupts. A sync agent the main session started can be
// moved to the background with Ctrl+B (see `claurst_core::foreground_jobs`).

use async_trait::async_trait;
use claurst_api::client::ClientConfig;
use claurst_api::{AnthropicClient, ModelRegistry, ProviderRegistry};
use claurst_tools::{PermissionLevel, Tool, ToolContext, ToolResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use tracing::{debug, info, warn};

use crate::agent_events::{agent_cost_tracker, AgentEvent, AgentEventKind, AgentRun};
use crate::agent_session::{AgentSession, ResumeContext};
use crate::{publish_agent_event, QueryConfig, QueryOutcome};
use claurst_core::agent_registry::{
    current_agent_id, global_agent_registry, scope_agent, AgentActivity, AgentKind, AgentSpec,
    AgentStatus,
};
use tokio_util::sync::CancellationToken;

// ---------------------------------------------------------------------------
// Worktree isolation helpers
// ---------------------------------------------------------------------------

fn find_git_root(start: &Path) -> Option<PathBuf> {
    let mut dir = start.to_path_buf();
    loop {
        if dir.join(".git").exists() {
            return Some(dir);
        }
        if !dir.pop() {
            return None;
        }
    }
}

pub(crate) async fn create_worktree(git_root: &Path, agent_id: &str) -> Option<PathBuf> {
    let worktree_dir = std::env::temp_dir().join(format!("claude-agent-{}", agent_id));
    let output = tokio::process::Command::new("git")
        .args([
            "worktree",
            "add",
            "--detach",
            worktree_dir.to_str().unwrap_or_default(),
            "HEAD",
        ])
        .current_dir(git_root)
        .output()
        .await
        .ok()?;
    if output.status.success() {
        Some(worktree_dir)
    } else {
        warn!(
            "git worktree add failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        None
    }
}

pub(crate) async fn remove_worktree(git_root: &Path, worktree_dir: &Path) {
    let _ = tokio::process::Command::new("git")
        .args([
            "worktree",
            "remove",
            "--force",
            worktree_dir.to_str().unwrap_or_default(),
        ])
        .current_dir(git_root)
        .output()
        .await;
}

// ---------------------------------------------------------------------------
// AgentTool
// ---------------------------------------------------------------------------

pub struct AgentTool;

fn build_model_registry() -> ModelRegistry {
    let mut registry = ModelRegistry::new();
    if let Some(cache_dir) = dirs::cache_dir() {
        let cache_path = cache_dir.join("claurst").join("models_dev.json");
        registry.load_cache(&cache_path);
    }
    registry
}

fn resolve_subagent_model(params: &AgentInput, ctx: &ToolContext) -> String {
    let base_model = params
        .model
        .clone()
        .filter(|m| !m.is_empty())
        .or_else(|| {
            ctx.managed_agent_config.as_ref()
                .map(|c| c.executor_model.clone())
                .filter(|m| !m.is_empty())
        })
        .unwrap_or_else(|| ctx.config.effective_model().to_string());

    if base_model.contains('/') {
        base_model
    } else {
        let provider_id = ctx.config.selected_provider_id();
        if provider_id != "anthropic" {
            format!("{}/{}", provider_id, base_model)
        } else {
            base_model
        }
    }
}

/// The tools a sub-agent gets: the `tools` allowlist when given (exactly
/// those tools), else every tool but the Agent tool (no unbounded
/// recursion). In coordinator mode (`coordinator_worker`, from
/// `CLAURST_COORDINATOR_MODE`) a sub-agent is a worker, and the
/// coordinator-only tools (Agent, SendMessage, TaskStop, TeamCreate,
/// TeamDelete, SyntheticOutput) are removed even when the allowlist names
/// them. Used by the sync, background and team paths alike.
pub(crate) fn subagent_tools(
    allowed: Option<&[String]>,
    coordinator_worker: bool,
) -> Vec<Box<dyn Tool>> {
    let all = claurst_tools::all_tools();
    let tools: Vec<Box<dyn Tool>> = match allowed {
        Some(allowed) => all
            .into_iter()
            .filter(|t| allowed.iter().any(|name| name == t.name()))
            .collect(),
        None => all
            .into_iter()
            .filter(|t| t.name() != claurst_core::constants::TOOL_NAME_AGENT)
            .collect(),
    };
    if coordinator_worker {
        crate::coordinator::retain_tools_for_mode(tools, crate::coordinator::AgentMode::Worker)
    } else {
        tools
    }
}

/// The current executor-slot limit and its semaphore.
type ExecutorSlots = Option<(u32, Arc<tokio::sync::Semaphore>)>;

/// Executor slots of managed-agents mode: at most `max_concurrent_executors`
/// executors run at once. Process-wide, re-created when the limit changes
/// (runs holding a slot of the old limit keep it until they end).
static EXECUTOR_SLOTS: once_cell::sync::Lazy<parking_lot::Mutex<ExecutorSlots>> =
    once_cell::sync::Lazy::new(|| parking_lot::Mutex::new(None));

fn executor_slots(limit: u32) -> Arc<tokio::sync::Semaphore> {
    let mut slots = EXECUTOR_SLOTS.lock();
    match slots.as_ref() {
        Some((current, semaphore)) if *current == limit => semaphore.clone(),
        _ => {
            let semaphore = Arc::new(tokio::sync::Semaphore::new(limit.max(1) as usize));
            *slots = Some((limit, semaphore.clone()));
            semaphore
        }
    }
}

/// `true` when a run under `limit` would get an executor slot at once.
pub(crate) fn executor_slot_free(limit: Option<u32>) -> bool {
    match limit {
        None => true,
        Some(limit) => executor_slots(limit).available_permits() > 0,
    }
}

/// The executor-slot limit that applies to a new sub-agent: managed-agents
/// mode is on and the agent is started by the manager itself (the main
/// session). Nested agents (started by an executor) and team members do not
/// take a slot, so an executor waiting on its own sub-agent can never wait
/// for a slot held by itself or its siblings (no deadlock).
fn executor_slot_limit(ctx: &ToolContext) -> Option<u32> {
    ctx.managed_agent_config
        .as_ref()
        .filter(|c| c.enabled && c.max_concurrent_executors > 0)
        .filter(|_| current_agent_id().is_none())
        .map(|c| c.max_concurrent_executors)
}

/// Wait for an executor slot (when a limit applies). While all slots are
/// taken the agent's row shows it queued ("waiting", activity queued); it
/// starts when a slot frees up. `None` when the agent was stopped while it
/// waited; `Some(None)` when no limit applies. The agent's session counts
/// as running meanwhile (see `AgentSession::run_started`), so a message to a
/// queued agent waits in its queue for this run; it never starts the agent
/// early.
pub(crate) async fn wait_for_executor_slot(
    agent_id: &str,
    limit: Option<u32>,
    cancel: &CancellationToken,
) -> Option<Option<tokio::sync::OwnedSemaphorePermit>> {
    let Some(limit) = limit else {
        return Some(None);
    };
    let semaphore = executor_slots(limit);
    if let Ok(permit) = semaphore.clone().try_acquire_owned() {
        return Some(Some(permit));
    }
    let registry = global_agent_registry();
    registry.set_activity(agent_id, AgentActivity::QueuedForSlot { limit });
    if registry.set_status(agent_id, AgentStatus::Waiting) {
        publish_agent_event(AgentEvent {
            agent_id: agent_id.to_string(),
            kind: AgentEventKind::StatusChanged(AgentStatus::Waiting),
        });
    }
    let permit = tokio::select! {
        permit = semaphore.acquire_owned() => permit.ok(),
        _ = cancel.cancelled() => None,
    }?;
    registry.set_activity(agent_id, AgentActivity::Starting);
    if registry.set_status(agent_id, AgentStatus::Running) {
        publish_agent_event(AgentEvent {
            agent_id: agent_id.to_string(),
            kind: AgentEventKind::StatusChanged(AgentStatus::Running),
        });
    }
    Some(Some(permit))
}

/// The link from the parent turn's cancel token to a sync sub-agent's own
/// (root) token. While the agent is sync, the parent's cancel (Esc on the
/// main turn, a parent agent stopped) reaches it through a small bridge
/// task. When the user moves the agent to the background (Ctrl+B) the link
/// is cut, so the agent survives the turn that started it, like a Bash
/// command moved the same way. Dropped without being cut (the agent's call
/// ended, or its future was dropped), it stops the bridge, cancelling the
/// agent first when the parent was cancelled (so agents it started stop too).
pub(crate) struct ParentCancelLink {
    parent: CancellationToken,
    child: CancellationToken,
    bridge: Option<tokio::task::JoinHandle<()>>,
}

impl ParentCancelLink {
    pub(crate) fn new(parent: CancellationToken, child: CancellationToken) -> Self {
        let (p, c) = (parent.clone(), child.clone());
        let bridge = tokio::spawn(async move {
            tokio::select! {
                _ = p.cancelled() => c.cancel(),
                _ = c.cancelled() => {}
            }
        });
        Self { parent, child, bridge: Some(bridge) }
    }

    /// Cut the link (Ctrl+B): the parent's cancel no longer reaches the
    /// agent.
    pub(crate) fn detach(mut self) {
        if let Some(bridge) = self.bridge.take() {
            bridge.abort();
        }
    }
}

impl Drop for ParentCancelLink {
    fn drop(&mut self) {
        if let Some(bridge) = self.bridge.take() {
            bridge.abort();
            if self.parent.is_cancelled() {
                self.child.cancel();
            }
        }
    }
}

/// A sub-agent's turn cap: the model's explicit `max_turns` > the managed
/// config's `executor_max_turns` > the default, unlimited (a sub-agent ends
/// when its task is done or it is stopped, like the main session).
fn resolve_subagent_max_turns(
    explicit: Option<u32>,
    managed: Option<&claurst_core::config::ManagedAgentConfig>,
) -> u32 {
    explicit.unwrap_or_else(|| {
        managed
            .map(|c| c.executor_max_turns)
            .unwrap_or(claurst_core::constants::MAX_TURNS_DEFAULT)
    })
}

#[derive(Debug, Deserialize)]
struct AgentInput {
    /// Short description of the agent's task (used for logging).
    description: String,
    /// The complete task prompt to send as the first user message.
    prompt: String,
    /// Optional: which tools to make available (defaults to all minus AgentTool).
    #[serde(default)]
    tools: Option<Vec<String>>,
    /// Optional: system prompt override for the sub-agent.
    #[serde(default)]
    system_prompt: Option<String>,
    /// Optional: max turns for the sub-agent (default: unlimited).
    #[serde(default)]
    max_turns: Option<u32>,
    /// Optional: model override for this sub-agent.
    #[serde(default)]
    model: Option<String>,
    /// Set to "worktree" to run the agent in an isolated git worktree.
    /// Omit (or set to null) for shared working directory.
    #[serde(default)]
    isolation: Option<String>,
    /// If true, start the agent in the background and return agent_id immediately.
    /// Default: false (wait for completion).
    #[serde(default)]
    run_in_background: bool,
}

#[async_trait]
impl Tool for AgentTool {
    fn name(&self) -> &str {
        claurst_core::constants::TOOL_NAME_AGENT
    }

    fn description(&self) -> &str {
        "Launch a new agent to handle complex, multi-step tasks autonomously. \
         The agent runs its own agentic loop with access to tools and returns \
         its final result. Use this to delegate sub-tasks, run parallel \
         workstreams, or handle tasks that require many tool calls."
    }

    fn permission_level(&self) -> PermissionLevel {
        // The agent inherits parent permissions; no extra level required.
        PermissionLevel::None
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "description": {
                    "type": "string",
                    "description": "Short description of the agent's task (3-5 words)"
                },
                "prompt": {
                    "type": "string",
                    "description": "The complete task for the agent to perform"
                },
                "tools": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "List of tool names to make available. Defaults to all tools."
                },
                "system_prompt": {
                    "type": "string",
                    "description": "Optional system prompt override for the sub-agent"
                },
                "max_turns": {
                    "type": "number",
                    "description": "Maximum number of turns for the sub-agent (default: no limit)"
                },
                "model": {
                    "type": "string",
                    "description": "Optional model to use for this agent"
                },
                "isolation": {
                    "type": "string",
                    "enum": ["worktree"],
                    "description": "Set to \"worktree\" to run the agent in an isolated git worktree. \
                                    Prevents file-edit conflicts when multiple agents run in parallel."
                },
                "run_in_background": {
                    "type": "boolean",
                    "description": "If true, the agent starts immediately and this call returns an \
                                    agent_id without waiting for completion. Its result is sent to \
                                    you when it finishes (unless completion wake-ups are turned \
                                    off, in which case use the monitor tool with \
                                    action=status/output and task_id=agent_id). Default: false."
                }
            },
            "required": ["description", "prompt"]
        })
    }

    async fn execute(&self, input: Value, ctx: &ToolContext) -> ToolResult {
        let params: AgentInput = match serde_json::from_value(input) {
            Ok(p) => p,
            Err(e) => return ToolResult::error(format!("Invalid input: {}", e)),
        };

        info!(description = %params.description, "Spawning sub-agent");

        // Register the agent before any setup so a setup failure still shows
        // as a failed row in the agent panel. The parent is the agent (if
        // any) whose loop is making this call.
        let agent_id = uuid::Uuid::new_v4().to_string();
        // Resolve model: explicit override > managed config executor model > provider default.
        let model = resolve_subagent_model(&params, ctx);
        let model_registry = Arc::new(build_model_registry());
        let kind = if params.run_in_background {
            AgentKind::Background
        } else {
            AgentKind::Sync
        };
        let registry = global_agent_registry();
        let spec = AgentSpec::new(agent_id.clone(), params.description.clone(), kind)
            .parent(current_agent_id())
            .model(model.clone());
        let tracker = agent_cost_tracker(&ctx.cost_tracker, &model, Some(model_registry.as_ref()));
        let session = AgentSession::new(registry.clone(), spec.clone(), tracker.clone(), &params.prompt);
        let run = AgentRun::start_with_transcript(
            registry,
            spec,
            tracker,
            Some(session.transcript().clone()),
        );
        session.attach();
        // The agent's stop token, attached at once, so the agent can be
        // stopped (x, TaskStop, monitor cancel) even during setup.
        // - Background agents: a CHILD of the parent's token, as in stock
        //   (issue #218): a cancel of the turn that started them (Esc)
        //   stops them too.
        // - Sync agents: their own root token, linked to the parent's while
        //   they are sync (`ParentCancelLink`), so Esc still stops them, but
        //   an agent moved to the background with Ctrl+B survives the turn.
        let (cancel, parent_link) = if params.run_in_background {
            (ctx.cancel_token.child_token(), None)
        } else {
            let own = CancellationToken::new();
            let link = ParentCancelLink::new(ctx.cancel_token.clone(), own.clone());
            (own, Some(link))
        };
        run.set_cancel_token(cancel.clone());
        // Managed-agents mode: at most max_concurrent_executors run at once
        // (this run and any resume of it wait for a slot).
        session.set_executor_slot_limit(executor_slot_limit(ctx));
        // The run counts as started from here: a message sent while the agent
        // is set up or queued for a slot goes to its queue (never a second
        // run), and a stop reaches `cancel`.
        let start = session.begin_run(cancel.clone());
        // Tools inside the agent (nested agents, model-billed tools) bill to
        // this agent, which forwards to the session total; a parent row's
        // tokens therefore include its nested agents.
        let mut agent_ctx = ctx.clone();
        agent_ctx.cost_tracker = run.cost_tracker();

        let anthropic_key = ctx.config.resolve_anthropic_api_key().unwrap_or_default();
        let anthropic_base = ctx.config.resolve_anthropic_api_base();
        let client = match AnthropicClient::new(ClientConfig {
            api_key: anthropic_key.clone(),
            api_base: anthropic_base,
            ..Default::default()
        }) {
            Ok(c) => Arc::new(c),
            Err(e) => {
                let msg = format!("Failed to create client: {}", e);
                run.finish(AgentStatus::Failed(msg.clone()), &msg).await;
                return ToolResult::error(msg);
            }
        };

        let provider_registry = ProviderRegistry::from_config(
            &ctx.config,
            ClientConfig {
                api_key: anthropic_key,
                api_base: ctx.config.resolve_anthropic_api_base(),
                ..Default::default()
            },
        );

        // Build the tool list for the sub-agent (the same list for the sync
        // and the background path): the allowlist, else all but the Agent
        // tool; coordinator workers lose the coordinator-only tools.
        let agent_tools =
            subagent_tools(params.tools.as_deref(), crate::coordinator::is_coordinator_mode());

        let system_prompt = params.system_prompt.unwrap_or_else(|| {
            let mut prompt = "You are a specialized AI agent helping with a specific sub-task. \
             Complete the task thoroughly and return your findings."
                .to_string();

            // Append plugin-contributed agent definitions so the sub-agent
            // is aware of any specialised agents declared by plugins.
            if let Some(registry) = claurst_plugins::global_plugin_registry() {
                let mut agent_defs = String::new();
                for agent_dir in registry.all_agent_paths() {
                    if let Ok(entries) = std::fs::read_dir(&agent_dir) {
                        for entry in entries.flatten() {
                            let p = entry.path();
                            if p.extension().is_some_and(|e| e == "md") {
                                if let Ok(content) = std::fs::read_to_string(&p) {
                                    let name = p
                                        .file_stem()
                                        .and_then(|s| s.to_str())
                                        .unwrap_or("agent");
                                    agent_defs.push_str(&format!(
                                        "\n\n## Agent: {}\n{}",
                                        name,
                                        content.trim()
                                    ));
                                }
                            }
                        }
                    }
                }
                if !agent_defs.is_empty() {
                    prompt.push_str("\n\nThe following specialized agents are available:");
                    prompt.push_str(&agent_defs);
                }
            }

            prompt
        });

        let resolved_max_turns =
            resolve_subagent_max_turns(params.max_turns, ctx.managed_agent_config.as_ref());

        // Resolve isolation: explicit param > managed config executor_isolation.
        let resolved_isolation = params.isolation.clone().or_else(|| {
            if ctx.managed_agent_config.as_ref().map(|c| c.executor_isolation).unwrap_or(false) {
                Some("worktree".to_string())
            } else {
                None
            }
        });

        // -----------------------------------------------------------------------
        // Determine working directory - optionally isolate in a git worktree.
        // -----------------------------------------------------------------------
        let use_isolation = resolved_isolation.as_deref() == Some("worktree");

        let (working_dir_str, worktree_path, git_root): (String, Option<PathBuf>, Option<PathBuf>) =
            if use_isolation {
                let git_root = find_git_root(&ctx.working_dir);
                if let Some(ref root) = git_root {
                    if let Some(wt) = create_worktree(root, &agent_id).await {
                        let wd = wt.display().to_string();
                        (wd, Some(wt), git_root)
                    } else {
                        warn!(
                            agent_id = %agent_id,
                            "Worktree creation failed; running agent in shared working directory"
                        );
                        (ctx.working_dir.display().to_string(), None, None)
                    }
                } else {
                    warn!(
                        agent_id = %agent_id,
                        "No git root found; isolation=worktree ignored"
                    );
                    (ctx.working_dir.display().to_string(), None, None)
                }
            } else {
                (ctx.working_dir.display().to_string(), None, None)
            };

        let query_config = QueryConfig {
            model,
            max_tokens: claurst_core::constants::DEFAULT_MAX_TOKENS,
            max_turns: resolved_max_turns,
            // Sub-agents run under their own resolved cap, not the parent
            // session's /turns override.
            max_turns_override: None,
            system_prompt: Some(system_prompt),
            append_system_prompt: None,
            session_context: None,
            // Sub-agents build their own first-turn memory from the store
            // via the loop's per-turn refresh; no seed here.
            memory_content: String::new(),
            output_style: ctx.config.effective_output_style(),
            output_style_prompt: ctx.config.resolve_output_style_prompt(),
            working_directory: Some(working_dir_str),
            // Sub-agents get no skill listing; they can still call the Skill tool.
            available_skills: Vec::new(),
            instruction_files: Vec::new(),
            thinking_budget: None,
            temperature: None,
            tool_result_max_bytes: crate::DEFAULT_TOOL_RESULT_MAX_BYTES,
            effort_level: None,
            command_queue: None,
            max_budget_usd: None,
            fallback_model: None,
            provider_registry: Some(Arc::new(provider_registry)),
            agent_name: None,
            agent_definition: None,
            model_registry: Some(model_registry),
            managed_agents: None,
            // Progressive tool disclosure (issue #233): the sub-agent's system
            // prompt only needs guideline blocks for the tools it actually has.
            enabled_tools: Some(agent_tools.iter().map(|t| t.name().to_string()).collect()),
            // Filled from the sub-agent's tool context by the query loop.
            permission_mode: None,
            additional_dirs: Vec::new(),
            // Sub-agents run to their own completion and never drive goal
            // continuation — stop after one turn like every non-goal run.
            continuation: crate::continuation::ContinuationMode::Default,
            degradation_enabled: ctx.config.degradation_summary_enabled_or_default(),
            retry: claurst_api::RetryConfig::with_max_retries(ctx.config.max_retries),
            auto_compact: true,
            // A sub-agent's history is not the parent session's.
            session_journal: None,
            is_subagent: true,
            // Filled by `run_query_loop` from the sub-agent's tool context.
            sandbox_state: None,
        };
        // -----------------------------------------------------------------------
        // Background mode: spawn and return agent_id immediately.
        // -----------------------------------------------------------------------
        if params.run_in_background {
            let mut task = claurst_core::tasks::BackgroundTask::new(format!(
                "subagent: {}",
                params.description
            ));
            task.id = agent_id.clone();
            // Cancellation token shared between the registry and the spawned
            // sub-agent loop: signalling it via TaskRegistry::cancel (e.g. from a
            // monitor cancel) actually stops the loop instead of only relabeling
            // the task (issue #219). It is the agent's own token (a CHILD of the
            // parent's, see above), the one its live registry entry stops with.
            task.cancel_token = Some(cancel.clone());
            let _ = claurst_core::tasks::global_registry().register(task);

            // The same tool list as the sync path: the `tools` allowlist is
            // honoured here too (it used to be ignored for background agents).
            let context = Arc::new(ResumeContext {
                client: client.clone(),
                tools: Arc::new(agent_tools),
                ctx: agent_ctx.clone(),
                config: query_config.clone(),
                worktree: git_root.clone().zip(worktree_path.clone()),
                parent_token: None,
            });
            session.set_resume_context(ResumeContext {
                client: context.client.clone(),
                tools: context.tools.clone(),
                ctx: context.ctx.clone(),
                config: context.config.clone(),
                worktree: context.worktree.clone(),
                parent_token: None,
            });

            let description_bg = params.description.clone();
            let agent_id_bg = agent_id.clone();
            // Completion wake-up (#444): tell the session when this finishes.
            let notifier = if ctx.config.subagent_completion_wakeups() {
                ctx.completion_notifier.clone()
            } else {
                None
            };
            let notify = notifier.is_some();

            tokio::spawn(async move {
                // Runs the loop (and again for messages typed to the agent
                // meanwhile), records the end, removes the worktree.
                let outcome = scope_agent(
                    agent_id_bg.clone(),
                    session.run_started(start, context, run, cancel),
                )
                .await;
                report_background_completion(
                    &agent_id_bg,
                    &description_bg,
                    &outcome,
                    notifier,
                );
            });

            return ToolResult::success(
                serde_json::json!({
                    "agent_id": agent_id,
                    "status": "running",
                    "message": if notify {
                        format!(
                            "Agent '{}' started in background. Its result will be sent to you automatically when it finishes; do not poll for it. Continue with independent work or end your turn.",
                            params.description
                        )
                    } else {
                        format!(
                            "Agent '{}' started in background. Use monitor with action=status/output and task_id='{}'.",
                            params.description, agent_id
                        )
                    }
                })
                .to_string(),
            );
        }

        // -----------------------------------------------------------------------
        // Synchronous mode: run the sub-agent loop and wait for completion.
        // -----------------------------------------------------------------------
        // The sub-agent's token (created above) is a CHILD of the parent's,
        // so a parent cancel propagates into its run_query_loop (issue #218).
        let context = Arc::new(ResumeContext {
            client: client.clone(),
            tools: Arc::new(agent_tools),
            ctx: agent_ctx.clone(),
            config: query_config,
            worktree: git_root.zip(worktree_path),
            parent_token: None,
        });
        session.set_resume_context(ResumeContext {
            client: context.client.clone(),
            tools: context.tools.clone(),
            ctx: context.ctx.clone(),
            config: context.config.clone(),
            worktree: context.worktree.clone(),
            parent_token: None,
        });

        // The run records its end before the worktree cleanup await, so a
        // parent cancel that drops this future during cleanup cannot turn a
        // finished run into a stopped one. The body owns everything it uses,
        // so Ctrl+B can hand it, still running, to a spawned task.
        let mut body: Pin<Box<dyn std::future::Future<Output = QueryOutcome> + Send>> =
            Box::pin(scope_agent(
                agent_id.clone(),
                session.clone().run_started(start, context, run, cancel.clone()),
            ));
        // Only a sync agent the main session itself is waiting on is a
        // foreground job (Ctrl+B moves the outermost job, never one nested
        // inside another agent).
        let foreground = current_agent_id().is_none().then(|| {
            claurst_core::foreground_jobs::global_foreground_jobs()
                .register(format!("agent: {}", params.description))
        });
        let outcome = match foreground {
            Some(guard) => {
                tokio::select! {
                    outcome = &mut body => outcome,
                    _ = guard.backgrounded() => {
                        drop(guard);
                        // Background from now on: the main turn's Esc no
                        // longer reaches it.
                        if let Some(link) = parent_link {
                            link.detach();
                        }
                        return move_agent_to_background(
                            agent_id,
                            params.description,
                            cancel,
                            body,
                            ctx,
                        );
                    }
                }
            }
            None => body.await,
        };

        match outcome {
            QueryOutcome::EndTurn { message, usage } => {
                let text = message.get_all_text();
                debug!(
                    description = %params.description,
                    output_tokens = usage.output_tokens,
                    "Sub-agent completed"
                );
                ToolResult::success(text)
            }
            QueryOutcome::MaxTokens { partial_message, .. } => {
                let text = partial_message.get_all_text();
                ToolResult::success(format!(
                    "{}\n\n[Note: Agent hit max_tokens limit]",
                    text
                ))
            }
            QueryOutcome::Cancelled => {
                ToolResult::error("Sub-agent was cancelled".to_string())
            }
            QueryOutcome::Error(e) => {
                ToolResult::error(format!("Sub-agent error: {}", e))
            }
            QueryOutcome::BudgetExceeded { cost_usd, limit_usd } => {
                ToolResult::error(format!(
                    "Sub-agent stopped: budget ${:.4} exceeded (limit ${:.4})",
                    cost_usd, limit_usd
                ))
            }
        }
    }
}

/// Ctrl+B on a running sync agent: keep it running in a spawned task and
/// return to the parent's turn at once, as if the agent had been started
/// with `run_in_background`. Its row turns into a background agent, the
/// monitor tool can see it, and its result is sent to the session when it
/// finishes (when completion wake-ups are on).
fn move_agent_to_background(
    agent_id: String,
    description: String,
    cancel: tokio_util::sync::CancellationToken,
    body: Pin<Box<dyn std::future::Future<Output = QueryOutcome> + Send>>,
    ctx: &ToolContext,
) -> ToolResult {
    global_agent_registry().update(&agent_id, |e| e.kind = AgentKind::Background);
    let mut task = claurst_core::tasks::BackgroundTask::new(format!("subagent: {}", description));
    task.id = agent_id.clone();
    task.cancel_token = Some(cancel);
    let _ = claurst_core::tasks::global_registry().register(task);
    let notifier = if ctx.config.subagent_completion_wakeups() {
        ctx.completion_notifier.clone()
    } else {
        None
    };
    let notify = notifier.is_some();
    let id = agent_id.clone();
    let name = description.clone();
    tokio::spawn(async move {
        let outcome = body.await;
        report_background_completion(&id, &name, &outcome, notifier);
    });
    ToolResult::success(
        serde_json::json!({
            "agent_id": agent_id,
            "status": "running",
            "message": if notify {
                format!(
                    "The user moved agent '{}' to the background; it keeps running. Its result will be sent to you automatically when it finishes; do not poll for it. Continue with independent work or end your turn.",
                    description
                )
            } else {
                format!(
                    "The user moved agent '{}' to the background; it keeps running. Use monitor with action=status/output and task_id='{}'.",
                    description, agent_id
                )
            }
        })
        .to_string(),
    )
}

/// A background agent ended: store its result for the monitor tool, set the
/// task status and (unless it was stopped on purpose) wake the session with
/// a completion notice.
pub(crate) fn report_background_completion(
    agent_id: &str,
    description: &str,
    outcome: &QueryOutcome,
    notifier: Option<claurst_tools::CompletionNotifier>,
) {
    // Respect a prior external cancellation mark from monitor cancel.
    let cancelled = matches!(
        claurst_core::tasks::global_registry()
            .get(agent_id)
            .map(|t| t.status),
        Some(claurst_core::tasks::TaskStatus::Cancelled)
    );

    // A loop cancelled with its parent turn (Esc / Ctrl+C) was
    // stopped on purpose, like a monitor cancel: no wake-up.
    let stopped = matches!(outcome, QueryOutcome::Cancelled);
    let result_text = format_outcome(outcome);
    claurst_core::tasks::global_registry().append_output(agent_id, &result_text);

    if !cancelled {
        let status = if stopped {
            claurst_core::tasks::TaskStatus::Cancelled
        } else if result_text.starts_with("[Agent error:")
            || result_text.starts_with("[Agent stopped:")
        {
            claurst_core::tasks::TaskStatus::Failed(result_text.clone())
        } else {
            claurst_core::tasks::TaskStatus::Completed
        };
        let state = status.to_string();
        claurst_core::tasks::global_registry().update_status(agent_id, status);
        if let Some(notifier) = notifier.filter(|_| !stopped) {
            notifier.notify(claurst_tools::completion_notice(
                "subagent",
                &[
                    ("id", agent_id),
                    ("state", &state),
                    ("description", description),
                ],
                &result_text,
            ));
        }
    }

    debug!(
        agent_id = %agent_id,
        description = %description,
        "Background agent completed"
    );
}

// ---------------------------------------------------------------------------
// Helper: convert a QueryOutcome into a result string for background agents
// ---------------------------------------------------------------------------

pub(crate) fn format_outcome(outcome: &QueryOutcome) -> String {
    match outcome {
        QueryOutcome::EndTurn { message, .. } => message.get_all_text(),
        QueryOutcome::MaxTokens { partial_message, .. } => format!(
            "{}\n\n[Note: Agent hit max_tokens limit]",
            partial_message.get_all_text()
        ),
        QueryOutcome::Cancelled => "[Agent was cancelled]".to_string(),
        QueryOutcome::Error(e) => format!("[Agent error: {}]", e),
        QueryOutcome::BudgetExceeded { cost_usd, limit_usd } => format!(
            "[Agent stopped: budget ${:.4} exceeded (limit ${:.4})]",
            cost_usd, limit_usd
        ),
    }
}

// ---------------------------------------------------------------------------
// Team swarm runner injection
// ---------------------------------------------------------------------------
//
// Called once at process startup (e.g. from main.rs) to inject a real agent
// runner into cc-tools so that TeamCreateTool can spawn sub-agents via
// run_query_loop without creating a circular crate dependency.

/// Register the cc-query-backed agent runner with cc-tools.
///
/// After this call, `TeamCreateTool` will actually invoke `run_query_loop` for
/// each agent instead of returning stub output.
///
/// # Panics
/// Panics if the runner was already registered.
pub fn init_team_swarm_runner() {
    let runner: claurst_tools::AgentRunFn = Arc::new(
        |description: String,
         prompt: String,
         tools: Option<Vec<String>>,
         system: Option<String>,
         max_turns: Option<u32>,
         ctx: Arc<claurst_tools::ToolContext>,
         identity: claurst_tools::TeamAgentIdentity| {
            // We must return a Pin<Box<dyn Future<...> + Send>>.
            Box::pin(run_team_member(
                description,
                prompt,
                tools,
                system,
                max_turns,
                ctx,
                identity,
            )) as Pin<Box<dyn std::future::Future<Output = String> + Send>>
        },
    );

    claurst_tools::register_agent_runner(runner);
}

/// Run one TeamCreate member to completion and return its final text (the
/// body of the runner registered by [`init_team_swarm_runner`]). The member
/// is registered in the live agent registry before any setup, so a setup
/// failure shows as a failed row; if TeamDelete drops this future mid-run,
/// dropping the run marks the member stopped.
pub(crate) async fn run_team_member(
    description: String,
    prompt: String,
    tools: Option<Vec<String>>,
    system: Option<String>,
    max_turns: Option<u32>,
    ctx: Arc<claurst_tools::ToolContext>,
    identity: claurst_tools::TeamAgentIdentity,
) -> String {
    let model = resolve_subagent_model(
        &AgentInput {
            description: description.clone(),
            prompt: prompt.clone(),
            tools: tools.clone(),
            system_prompt: system.clone(),
            max_turns,
            model: None,
            isolation: None,
            run_in_background: false,
        },
        &ctx,
    );
    let model_registry = Arc::new(build_model_registry());
    let registry = global_agent_registry();
    let spec = AgentSpec::new(identity.agent_id.clone(), identity.name.clone(), AgentKind::Team)
        .team(identity.team_id.clone())
        .parent(current_agent_id())
        .model(model.clone());
    let tracker = agent_cost_tracker(&ctx.cost_tracker, &model, Some(model_registry.as_ref()));
    let session = AgentSession::new(registry.clone(), spec.clone(), tracker.clone(), &prompt);
    let run = AgentRun::start_with_transcript(
        registry,
        spec,
        tracker,
        Some(session.transcript().clone()),
    );
    session.attach();
    // Child of the parent's token so a parent cancel propagates into this
    // team sub-agent as well (issue #218).
    let cancel = ctx.cancel_token.child_token();
    run.set_cancel_token(cancel.clone());
    // Started from here: messages (a team broadcast as members start) queue
    // for this run.
    let start = session.begin_run(cancel.clone());
    // Tools inside this member (nested agents, model-billed tools) bill to
    // the member, which forwards to the session total.
    let mut member_ctx = (*ctx).clone();
    member_ctx.cost_tracker = run.cost_tracker();

    let anthropic_key = ctx.config.resolve_anthropic_api_key().unwrap_or_default();
    let anthropic_base = ctx.config.resolve_anthropic_api_base();
    let client = match claurst_api::AnthropicClient::new(claurst_api::client::ClientConfig {
        api_key: anthropic_key.clone(),
        api_base: anthropic_base,
        ..Default::default()
    }) {
        Ok(c) => Arc::new(c),
        Err(e) => {
            let text = format!("[Agent '{}' failed to create client: {}]", description, e);
            run.finish(AgentStatus::Failed(text.clone()), &text).await;
            return text;
        }
    };

    let provider_registry = ProviderRegistry::from_config(
        &ctx.config,
        claurst_api::client::ClientConfig {
            api_key: anthropic_key,
            api_base: ctx.config.resolve_anthropic_api_base(),
            ..Default::default()
        },
    );

    // Build the tool list, filtering to the allowlist if provided (and to a
    // worker's tools in coordinator mode).
    let agent_tools = subagent_tools(tools.as_deref(), crate::coordinator::is_coordinator_mode());

    let system_prompt = system.unwrap_or_else(|| {
        "You are a specialized AI agent helping with a specific sub-task. \
         Complete the task thoroughly and return your findings."
            .to_string()
    });

    let query_config = crate::QueryConfig {
        model,
        max_tokens: claurst_core::constants::DEFAULT_MAX_TOKENS,
        max_turns: max_turns.unwrap_or(claurst_core::constants::MAX_TURNS_DEFAULT),
        system_prompt: Some(system_prompt),
        working_directory: Some(ctx.working_dir.display().to_string()),
        output_style: ctx.config.effective_output_style(),
        output_style_prompt: ctx.config.resolve_output_style_prompt(),
        provider_registry: Some(Arc::new(provider_registry)),
        model_registry: Some(model_registry),
        // Progressive tool disclosure (issue #233): only emit
        // per-tool guidance for tools this team sub-agent has.
        enabled_tools: Some(agent_tools.iter().map(|t| t.name().to_string()).collect()),
        degradation_enabled: ctx.config.degradation_summary_enabled_or_default(),
        retry: claurst_api::RetryConfig::with_max_retries(ctx.config.max_retries),
        is_subagent: true,
        ..Default::default()
    };

    let context = Arc::new(ResumeContext {
        client,
        tools: Arc::new(agent_tools),
        ctx: member_ctx,
        config: query_config,
        worktree: None,
        parent_token: Some(identity.team_cancel.clone()),
    });
    session.set_resume_context(ResumeContext {
        client: context.client.clone(),
        tools: context.tools.clone(),
        ctx: context.ctx.clone(),
        config: context.config.clone(),
        worktree: None,
        parent_token: Some(identity.team_cancel.clone()),
    });
    // If TeamDelete drops this future mid-run, dropping the run marks the
    // member stopped.
    let outcome = scope_agent(
        identity.agent_id.clone(),
        session.run_started(start, context, run, cancel),
    )
    .await;
    format_outcome(&outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn managed(executor_max_turns: u32) -> claurst_core::config::ManagedAgentConfig {
        claurst_core::config::ManagedAgentConfig {
            enabled: true,
            manager_model: "a/manager".to_string(),
            executor_model: "a/executor".to_string(),
            executor_max_turns,
            max_concurrent_executors: 4,
            budget_split: Default::default(),
            total_budget_usd: None,
            preset_name: None,
            executor_isolation: false,
        }
    }

    fn names(tools: &[Box<dyn Tool>]) -> Vec<String> {
        tools.iter().map(|t| t.name().to_string()).collect()
    }

    /// A7 / G10 + G6: the allowlist gives exactly those tools; without one,
    /// all but Agent; a coordinator worker never gets the coordinator-only
    /// tools, even when the allowlist names them.
    #[test]
    fn subagent_tool_lists_honour_the_allowlist_and_coordinator_mode() {
        let allow = vec!["Glob".to_string(), "Read".to_string(), "SendMessage".to_string()];
        assert_eq!(names(&subagent_tools(Some(&allow), false)).len(), 3);
        let mut listed = names(&subagent_tools(Some(&allow), false));
        listed.sort();
        assert_eq!(listed, ["Glob", "Read", "SendMessage"]);
        let all = names(&subagent_tools(None, false));
        assert!(!all.iter().any(|n| n == "Agent"), "no unbounded recursion");
        assert!(all.iter().any(|n| n == "SendMessage") && all.iter().any(|n| n == "TaskStop"));

        let worker = names(&subagent_tools(None, true));
        for banned in crate::coordinator::COORDINATOR_ONLY_TOOLS {
            assert!(!worker.iter().any(|n| n == banned), "worker got {banned}");
        }
        assert!(worker.iter().any(|n| n == "Bash") && worker.iter().any(|n| n == "Read"));
        let with_agent = vec!["Agent".to_string(), "TeamCreate".to_string(), "Glob".to_string()];
        assert_eq!(names(&subagent_tools(Some(&with_agent), true)), ["Glob"]);
        // (The Agent tool itself is not among the built-in tools; it is
        // never offered to a sub-agent.)
        assert_eq!(names(&subagent_tools(Some(&with_agent), false)), ["Glob", "TeamCreate"]);
    }

    /// MAX TURNS (12/02): a sub-agent without an explicit cap is unlimited;
    /// the model's explicit `max_turns` and the managed config's executor
    /// cap are kept as given.
    #[test]
    fn subagent_turn_caps_default_to_unlimited() {
        assert_eq!(resolve_subagent_max_turns(None, None), u32::MAX);
        assert_eq!(resolve_subagent_max_turns(Some(7), None), 7);
        assert_eq!(resolve_subagent_max_turns(Some(7), Some(&managed(3))), 7);
        assert_eq!(resolve_subagent_max_turns(None, Some(&managed(3))), 3);
        assert_eq!(resolve_subagent_max_turns(None, Some(&managed(u32::MAX))), u32::MAX);
    }
}
