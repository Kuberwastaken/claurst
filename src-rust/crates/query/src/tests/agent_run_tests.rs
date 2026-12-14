//! End-to-end tests of the agent registry wiring at the real call sites:
//! `AgentTool::execute` (sync and background) and the team runner, against
//! a loopback OpenAI-compatible server. They check that each agent is
//! registered with its parent, carries its own usage (from the stream's
//! `include_usage` chunk), and ends Done / Failed / Stopped as its loop did.

use super::*;
use claurst_core::agent_registry::{
    global_agent_registry, scope_agent, AgentEntry, AgentKind, AgentStatus,
};
use claurst_core::config::ProviderConfig;
use serde_json::json;
use std::collections::VecDeque;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// How the loopback server answers one request.
#[derive(Clone)]
enum Reply {
    /// An SSE stream: text, a finish chunk, then the usage chunk with
    /// `"choices": []`.
    Text {
        text: &'static str,
        finish: &'static str,
        input: u64,
        output: u64,
    },
    /// An HTTP error status with an OpenAI-style error body.
    Error(u16),
    /// Accept the request and never answer.
    Hang,
}

fn sse(reply: &Reply) -> Option<String> {
    let Reply::Text {
        text,
        finish,
        input,
        output,
    } = reply
    else {
        return None;
    };
    let chunks = [
        json!({"id":"c1","object":"chat.completion.chunk","model":"gpt-4o","choices":[{"index":0,"delta":{"role":"assistant","content":text}}]}),
        json!({"id":"c1","object":"chat.completion.chunk","model":"gpt-4o","choices":[{"index":0,"delta":{},"finish_reason":finish}]}),
        json!({"id":"c1","object":"chat.completion.chunk","model":"gpt-4o","choices":[],"usage":{"prompt_tokens":input,"completion_tokens":output,"total_tokens":input + output}}),
    ];
    let mut body: String = chunks.iter().map(|c| format!("data: {c}\n\n")).collect();
    body.push_str("data: [DONE]\n\n");
    Some(body)
}

/// Serve `replies` in order (one per request), then the last one forever.
async fn serve(replies: Vec<Reply>) -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let queue = Arc::new(StdMutex::new(VecDeque::from(replies)));
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let reply = {
                let mut q = queue.lock().unwrap();
                if q.len() > 1 {
                    q.pop_front().unwrap()
                } else {
                    q.front().cloned().unwrap()
                }
            };
            tokio::spawn(async move {
                // Read the request headers and body.
                let mut raw = Vec::new();
                let mut buf = [0u8; 8192];
                let body_at = loop {
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        break end + 4;
                    }
                };
                let headers = String::from_utf8_lossy(&raw[..body_at]).to_string();
                let length: usize = headers
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse().ok())?
                    })
                    .unwrap_or(0);
                while raw.len() < body_at + length {
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    raw.extend_from_slice(&buf[..n]);
                }
                let response = match &reply {
                    Reply::Hang => {
                        tokio::time::sleep(Duration::from_secs(3600)).await;
                        return;
                    }
                    Reply::Error(status) => {
                        let body = r#"{"error":{"message":"bad request from test","type":"invalid_request_error"}}"#;
                        format!(
                            "HTTP/1.1 {status} Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    }
                    text => {
                        let body = sse(text).unwrap();
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    }
                };
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    address
}

/// A tool context whose session uses the loopback server through the
/// generic OpenAI-compatible adapter (`llama-cpp`, configurable base URL),
/// the same adapter a `custom-openai` setup uses.
fn context_for(address: std::net::SocketAddr) -> ToolContext {
    let mut ctx = deny_all_context();
    ctx.session_id = "agent-run-test".to_string();
    ctx.config.provider = Some("llama-cpp".to_string());
    ctx.config.model = Some("test-model".to_string());
    ctx.config.max_retries = Some(0);
    ctx.config.provider_configs.insert(
        "llama-cpp".to_string(),
        ProviderConfig {
            api_key: Some("test-key".to_string()),
            api_base: Some(format!("http://{address}/v1")),
            ..Default::default()
        },
    );
    ctx
}

/// The global-registry entry named `name` (descriptions are unique per test).
fn entry_named(name: &str) -> Option<AgentEntry> {
    global_agent_registry()
        .snapshot()
        .into_iter()
        .find(|e| e.name == name)
}

async fn wait_for(name: &str, done: impl Fn(&AgentEntry) -> bool) -> AgentEntry {
    for _ in 0..500 {
        if let Some(e) = entry_named(name).filter(|e| done(e)) {
            return e;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("agent {name} never reached the expected state: {:?}", entry_named(name));
}

fn agent_input(description: &str, background: bool) -> Value {
    json!({
        "description": description,
        "prompt": "do the thing",
        "max_turns": 2,
        "run_in_background": background,
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn sync_agent_registers_with_parent_usage_and_ends_done() {
    let address = serve(vec![Reply::Text {
        text: "sync result",
        finish: "stop",
        input: 120,
        output: 30,
    }])
    .await;
    let ctx = context_for(address);
    let result = scope_agent(
        "outer-agent-1".to_string(),
        crate::agent_tool::AgentTool.execute(agent_input("e2e sync ok", false), &ctx),
    )
    .await;
    assert!(!result.is_error, "{}", result.content);
    assert_eq!(result.content, "sync result");

    let e = entry_named("e2e sync ok").expect("registered");
    assert_eq!(e.kind, AgentKind::Sync);
    assert_eq!(e.parent_id.as_deref(), Some("outer-agent-1"), "parent from the calling agent");
    assert_eq!(e.status, AgentStatus::Done);
    assert_eq!(e.turns, 1);
    assert_eq!(e.model, "llama-cpp/test-model");
    assert_eq!(e.result_preview.as_deref(), Some("sync result"));
    let usage = e.usage();
    assert_eq!((usage.input_tokens, usage.output_tokens), (120, 30), "usage chunk counted");
    assert_eq!(ctx.cost_tracker.input_tokens(), 120, "and forwarded to the session");
    assert!(e.handles.cancel_token.is_some(), "stop handle attached");
}

/// I1 end to end (HTTP decoder -> provider loop -> agent event bus): a reply
/// cut at max_tokens, followed by the usage chunk, is still reported as
/// `max_tokens` in its TurnComplete, with the usage merged.
#[tokio::test(flavor = "multi_thread")]
async fn sync_agent_keeps_max_tokens_through_the_usage_chunk() {
    let address = serve(vec![Reply::Text {
        text: "cut off",
        finish: "length",
        input: 10,
        output: 5,
    }])
    .await;
    let ctx = context_for(address);
    let mut bus = crate::subscribe_agent_events();
    let result = crate::agent_tool::AgentTool
        .execute(agent_input("e2e sync length", false), &ctx)
        .await;
    assert!(!result.is_error, "{}", result.content);
    let e = entry_named("e2e sync length").unwrap();
    let mut stops = Vec::new();
    while let Ok(ev) = bus.try_recv() {
        if ev.agent_id == e.id {
            if let crate::AgentEventKind::Query(QueryEvent::TurnComplete {
                stop_reason, usage, ..
            }) = ev.kind
            {
                stops.push((stop_reason, usage.map(|u| (u.input_tokens, u.output_tokens))));
            }
        }
    }
    assert_eq!(stops, vec![("max_tokens".to_string(), Some((10, 5)))]);
    assert_eq!(e.status, AgentStatus::Done);
}

#[tokio::test(flavor = "multi_thread")]
async fn sync_agent_error_outcome_ends_failed() {
    let address = serve(vec![Reply::Error(400)]).await;
    let ctx = context_for(address);
    let result = crate::agent_tool::AgentTool
        .execute(agent_input("e2e sync error", false), &ctx)
        .await;
    assert!(result.is_error);
    let e = entry_named("e2e sync error").unwrap();
    assert!(
        matches!(&e.status, AgentStatus::Failed(reason) if !reason.is_empty()),
        "{:?}",
        e.status
    );
    assert!(e.ended_at.is_some());
}

/// The tool future is dropped mid-request (what `run_tool_batch` does on a
/// parent cancel): the entry ends Stopped instead of staying running.
#[tokio::test(flavor = "multi_thread")]
async fn sync_agent_dropped_mid_run_ends_stopped() {
    let address = serve(vec![Reply::Hang]).await;
    let ctx = context_for(address);
    let task = tokio::spawn(async move {
        crate::agent_tool::AgentTool
            .execute(agent_input("e2e sync dropped", false), &ctx)
            .await
    });
    wait_for("e2e sync dropped", |e| e.status == AgentStatus::Running).await;
    task.abort();
    let e = wait_for("e2e sync dropped", |e| e.status.is_terminal()).await;
    assert_eq!(e.status, AgentStatus::Stopped);
}

/// A parent cancel (Esc) reaches the agent's own child token: the loop
/// returns Cancelled and the entry ends Stopped.
#[tokio::test(flavor = "multi_thread")]
async fn sync_agent_parent_cancel_ends_stopped() {
    let address = serve(vec![Reply::Hang]).await;
    let ctx = context_for(address);
    let parent = ctx.cancel_token.clone();
    let task = tokio::spawn(async move {
        crate::agent_tool::AgentTool
            .execute(agent_input("e2e sync cancelled", false), &ctx)
            .await
    });
    wait_for("e2e sync cancelled", |e| e.status == AgentStatus::Running).await;
    parent.cancel();
    let result = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("cancel ends the agent")
        .unwrap();
    assert!(result.is_error);
    assert_eq!(entry_named("e2e sync cancelled").unwrap().status, AgentStatus::Stopped);
}

#[tokio::test(flavor = "multi_thread")]
async fn background_agent_registers_before_returning_and_ends_done() {
    let address = serve(vec![Reply::Text {
        text: "background result",
        finish: "stop",
        input: 50,
        output: 7,
    }])
    .await;
    let ctx = context_for(address);
    let result = crate::agent_tool::AgentTool
        .execute(agent_input("e2e background ok", true), &ctx)
        .await;
    assert!(!result.is_error, "{}", result.content);
    let agent_id = serde_json::from_str::<Value>(&result.content).unwrap()["agent_id"]
        .as_str()
        .unwrap()
        .to_string();
    // The row exists as soon as the tool call returns.
    let e = entry_named("e2e background ok").expect("registered before the call returned");
    assert_eq!(e.id, agent_id);
    assert_eq!(e.kind, AgentKind::Background);

    let e = wait_for("e2e background ok", |e| e.status.is_terminal()).await;
    assert_eq!(e.status, AgentStatus::Done);
    assert_eq!((e.usage().input_tokens, e.usage().output_tokens), (50, 7));
    // The monitor tool's store still gets its result.
    for _ in 0..200 {
        if claurst_core::tasks::global_registry()
            .get(&agent_id)
            .is_some_and(|t| !t.is_running())
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let task = claurst_core::tasks::global_registry().get(&agent_id).unwrap();
    assert_eq!(task.status, claurst_core::tasks::TaskStatus::Completed);
    assert!(task.render_output().contains("background result"));
}

#[tokio::test(flavor = "multi_thread")]
async fn team_member_registers_under_its_config_id_and_ends_done() {
    let address = serve(vec![Reply::Text {
        text: "member result",
        finish: "stop",
        input: 9,
        output: 3,
    }])
    .await;
    let ctx = Arc::new(context_for(address));
    let identity = claurst_tools::TeamAgentIdentity {
        agent_id: "agent-0@e2e-team".to_string(),
        name: "e2e team member".to_string(),
        team_id: "e2e-team".to_string(),
        team_cancel: tokio_util::sync::CancellationToken::new(),
    };
    let text = scope_agent(
        "lead-agent".to_string(),
        crate::agent_tool::run_team_member(
            "e2e-team/e2e team member".to_string(),
            "do the thing".to_string(),
            None,
            None,
            Some(2),
            ctx.clone(),
            identity,
        ),
    )
    .await;
    assert_eq!(text, "member result");
    let e = global_agent_registry().get("agent-0@e2e-team").expect("config id");
    assert_eq!(e.kind, AgentKind::Team);
    assert_eq!(e.team_id.as_deref(), Some("e2e-team"));
    assert_eq!(e.parent_id.as_deref(), Some("lead-agent"));
    assert_eq!(e.status, AgentStatus::Done);
    assert_eq!((e.usage().input_tokens, e.usage().output_tokens), (9, 3));
    assert_eq!(ctx.cost_tracker.input_tokens(), 9);
}

/// M8: an agent started from inside an agent bills to that agent: inside
/// an agent, tools see the agent's own tracker as `ctx.cost_tracker`, so a
/// nested agent's tracker chains to it and the parent row's tokens include
/// the nested agent's. The session total counts every token once.
#[tokio::test(flavor = "multi_thread")]
async fn nested_agent_usage_rolls_up_into_its_parent_agent() {
    let address = serve(vec![Reply::Text {
        text: "inner result",
        finish: "stop",
        input: 40,
        output: 4,
    }])
    .await;
    let session_ctx = context_for(address);
    // What an outer agent's tools receive: its own tracker, a child of the
    // session's (see `agent_ctx` in AgentTool::execute).
    let outer_tracker = claurst_core::cost::CostTracker::child_of(session_ctx.cost_tracker.clone());
    let mut inner_ctx = session_ctx.clone();
    inner_ctx.cost_tracker = outer_tracker.clone();
    let result = scope_agent(
        "outer-for-nesting".to_string(),
        crate::agent_tool::AgentTool.execute(agent_input("e2e nested inner", false), &inner_ctx),
    )
    .await;
    assert!(!result.is_error, "{}", result.content);
    let inner = entry_named("e2e nested inner").unwrap();
    assert_eq!(inner.parent_id.as_deref(), Some("outer-for-nesting"));
    assert_eq!(inner.usage().input_tokens, 40);
    assert_eq!(outer_tracker.input_tokens(), 40, "parent agent includes the nested agent");
    assert_eq!(session_ctx.cost_tracker.input_tokens(), 40, "session counts it once");
}

// ---------------------------------------------------------------------------
// Phase 2: messaging, resume, stop and interrupt of one agent
// ---------------------------------------------------------------------------

/// A reply for the recording server.
#[derive(Clone)]
enum Step {
    /// Plain text answer (finish "stop").
    Text(&'static str),
    /// One tool call (finish "tool_calls").
    Tool { name: &'static str, args: &'static str },
    /// Wait for the gate, then answer with the inner step.
    Gated(Arc<tokio::sync::Notify>, Box<Step>),
    /// Accept and never answer.
    Hang,
}

fn step_sse(step: &Step) -> String {
    let chunks = match step {
        Step::Text(text) => vec![
            json!({"id":"c","object":"chat.completion.chunk","model":"m","choices":[{"index":0,"delta":{"role":"assistant","content":text}}]}),
            json!({"id":"c","object":"chat.completion.chunk","model":"m","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
        ],
        Step::Tool { name, args } => vec![
            json!({"id":"c","object":"chat.completion.chunk","model":"m","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":name,"arguments":args}}]}}]}),
            json!({"id":"c","object":"chat.completion.chunk","model":"m","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
        ],
        Step::Gated(..) | Step::Hang => unreachable!("not a body"),
    };
    let mut body: String = chunks.iter().map(|c| format!("data: {c}\n\n")).collect();
    body.push_str(&format!(
        "data: {}\n\n",
        json!({"id":"c","object":"chat.completion.chunk","model":"m","choices":[],"usage":{"prompt_tokens":5,"completion_tokens":1,"total_tokens":6}})
    ));
    body.push_str("data: [DONE]\n\n");
    body
}

/// Like [`serve`], with these steps, and every request body recorded (in
/// arrival order).
async fn serve_recorded(steps: Vec<Step>) -> (std::net::SocketAddr, Arc<StdMutex<Vec<Value>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let queue = Arc::new(StdMutex::new(VecDeque::from(steps)));
    let bodies = Arc::new(StdMutex::new(Vec::new()));
    let recorded = bodies.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let step = {
                let mut q = queue.lock().unwrap();
                if q.len() > 1 {
                    q.pop_front().unwrap()
                } else {
                    q.front().cloned().unwrap()
                }
            };
            let bodies = bodies.clone();
            tokio::spawn(async move {
                let mut raw = Vec::new();
                let mut buf = [0u8; 8192];
                let body_at = loop {
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        break end + 4;
                    }
                };
                let headers = String::from_utf8_lossy(&raw[..body_at]).to_string();
                let length: usize = headers
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse().ok())?
                    })
                    .unwrap_or(0);
                while raw.len() < body_at + length {
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    raw.extend_from_slice(&buf[..n]);
                }
                if let Ok(body) = serde_json::from_slice::<Value>(&raw[body_at..body_at + length]) {
                    bodies.lock().unwrap().push(body);
                }
                let mut step = step;
                while let Step::Gated(gate, inner) = step {
                    gate.notified().await;
                    step = *inner;
                }
                if let Step::Hang = step {
                    tokio::time::sleep(Duration::from_secs(3600)).await;
                    return;
                }
                let body = step_sse(&step);
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    (address, recorded)
}

/// The texts of a recorded request's messages, in order, as "role: text"
/// (tool results as "tool: ...").
fn request_texts(body: &Value) -> Vec<String> {
    body["messages"]
        .as_array()
        .map(|messages| {
            messages
                .iter()
                .map(|m| {
                    let role = m["role"].as_str().unwrap_or("?");
                    let text = match &m["content"] {
                        Value::String(s) => s.clone(),
                        Value::Array(parts) => parts
                            .iter()
                            .filter_map(|p| p["text"].as_str())
                            .collect::<Vec<_>>()
                            .join("\n"),
                        _ => String::new(),
                    };
                    format!("{role}: {text}")
                })
                .collect()
        })
        .unwrap_or_default()
}

fn position_of(texts: &[String], needle: &str) -> usize {
    texts
        .iter()
        .position(|t| t.contains(needle))
        .unwrap_or_else(|| panic!("{needle:?} not in {texts:#?}"))
}

async fn wait_requests(bodies: &Arc<StdMutex<Vec<Value>>>, n: usize) {
    for _ in 0..1000 {
        if bodies.lock().unwrap().len() >= n {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("server never got {n} requests");
}

fn session_of(id: &str) -> Arc<crate::AgentSession> {
    global_agent_registry()
        .session::<crate::AgentSession>(id)
        .expect("every agent has a session on its entry")
}

async fn start_background(ctx: &ToolContext, description: &str) -> String {
    let result = crate::agent_tool::AgentTool
        .execute(agent_input(description, true), ctx)
        .await;
    assert!(!result.is_error, "{}", result.content);
    serde_json::from_str::<Value>(&result.content).unwrap()["agent_id"]
        .as_str()
        .unwrap()
        .to_string()
}

/// T3 / A4: messages typed to a running agent wait for its tool call to
/// finish, then reach the model in the order they were typed, right after
/// the tool result; the agent's queue and transcript are on its entry.
#[tokio::test(flavor = "multi_thread")]
async fn messages_to_a_running_agent_arrive_after_its_tool_call_in_order() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let (address, bodies) = serve_recorded(vec![
        Step::Gated(
            gate.clone(),
            Box::new(Step::Tool { name: "Glob", args: r#"{"pattern":"*.nothing"}"# }),
        ),
        Step::Text("done, docstring added"),
    ])
    .await;
    let ctx = context_for(address);
    let task = tokio::spawn(async move {
        scope_agent(
            "p2-parent-queue".to_string(),
            crate::agent_tool::AgentTool.execute(agent_input("p2 queue order", false), &ctx),
        )
        .await
    });
    wait_requests(&bodies, 1).await;
    let id = entry_named("p2 queue order").unwrap().id;
    let session = session_of(&id);
    // Phase 1 extension point: the queue is on the entry, typed.
    let queue = global_agent_registry()
        .input_queue::<crate::CommandQueue>(&id)
        .expect("input queue attached");
    assert_eq!(session.deliver("also add a docstring", crate::DeliveryMode::Queued), crate::Delivery::Queued);
    assert_eq!(session.deliver("and keep it short", crate::DeliveryMode::Queued), crate::Delivery::Queued);
    assert_eq!(queue.pending_user_messages().len(), 2, "same queue as the session's");
    assert_eq!(session.pending_messages(), ["also add a docstring", "and keep it short"]);
    // The model is still answering the first request: nothing delivered.
    gate.notify_one();
    let result = tokio::time::timeout(Duration::from_secs(20), task).await.unwrap().unwrap();
    assert!(!result.is_error, "{}", result.content);
    assert_eq!(result.content, "done, docstring added");

    let bodies = bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2);
    let first = request_texts(&bodies[0]);
    assert!(!first.iter().any(|t| t.contains("docstring")), "not before the tool call: {first:#?}");
    let second = request_texts(&bodies[1]);
    let tool = second.iter().position(|t| t.starts_with("tool:")).expect("tool result sent");
    let a = position_of(&second, "also add a docstring");
    let b = position_of(&second, "and keep it short");
    assert!(tool < a && a <= b, "after the tool result, in typed order: {second:#?}");
    if a == b {
        // Merged into one user message: still in typed order inside it.
        let merged = &second[a];
        assert!(merged.find("also add").unwrap() < merged.find("keep it short").unwrap());
    }
    assert!(session.pending_messages().is_empty());

    // The transcript shows the delivered messages as a new user turn after
    // the tool call, and the final reply.
    let transcript = global_agent_registry()
        .transcript::<crate::AgentTranscript>(&id)
        .expect("transcript attached");
    let state = transcript.lock();
    let users: Vec<String> = state
        .messages
        .iter()
        .filter(|m| m.role == claurst_core::types::Role::User)
        .map(|m| m.get_all_text())
        .collect();
    assert_eq!(users, ["do the thing", "also add a docstring", "and keep it short"]);
    assert_eq!(state.tool_calls.len(), 1);
    assert_eq!(state.tool_calls[0].name, "Glob");
    assert_eq!(state.tool_calls[0].turn, 0, "the tool call belongs to the task turn");
    assert_eq!(
        state.messages.last().map(|m| m.get_all_text()).as_deref(),
        Some("done, docstring added")
    );
    assert!(!state.running);
}

/// T5: messaging a finished agent resumes it under the same id with its
/// full history; it shows as running again, stays longer, and answers in
/// context.
#[tokio::test(flavor = "multi_thread")]
async fn finished_agent_resumes_with_its_history_under_the_same_id() {
    let (address, bodies) =
        serve_recorded(vec![Step::Text("first answer: 42"), Step::Text("second answer: 43")]).await;
    let ctx = context_for(address);
    let result = crate::agent_tool::AgentTool
        .execute(agent_input("p2 resume", false), &ctx)
        .await;
    assert_eq!(result.content, "first answer: 42");
    let before = entry_named("p2 resume").unwrap();
    assert_eq!(before.status, AgentStatus::Done);
    let session = session_of(&before.id);
    assert!(!session.is_running());
    assert_eq!(session.history().unwrap().len(), 2, "history kept after the end");

    assert_eq!(
        session.deliver("what about plus one?", crate::DeliveryMode::Queued),
        crate::Delivery::Resumed
    );
    let resumed = wait_for("p2 resume", |e| {
        e.status == AgentStatus::Done && e.result_preview.as_deref() == Some("second answer: 43")
    })
    .await;
    assert_eq!(resumed.id, before.id, "same registry entry");
    assert_eq!(
        global_agent_registry().snapshot().iter().filter(|e| e.name == "p2 resume").count(),
        1
    );
    assert_eq!(resumed.kind, AgentKind::Background, "runs detached now");
    assert_eq!(
        resumed.retention_extension,
        claurst_core::agent_registry::MESSAGED_RETENTION,
        "stays longer if messaged"
    );
    assert_eq!(resumed.turns, 2, "counters continue");
    assert_eq!(resumed.usage().input_tokens, 10, "usage continues on the same tracker");

    let bodies = bodies.lock().unwrap().clone();
    let second = request_texts(&bodies[1]);
    let p = position_of(&second, "do the thing");
    let a = position_of(&second, "first answer: 42");
    let q = position_of(&second, "what about plus one?");
    assert!(p < a && a < q, "full history then the new message: {second:#?}");
    let history = session.history().unwrap();
    assert_eq!(history.len(), 4);
    assert_eq!(history[3].get_all_text(), "second answer: 43");

    let transcript = global_agent_registry()
        .transcript::<crate::AgentTranscript>(&before.id)
        .unwrap();
    let state = transcript.lock();
    let texts: Vec<String> = state.messages.iter().map(|m| m.get_all_text()).collect();
    assert_eq!(
        texts,
        ["do the thing", "first answer: 42", "what about plus one?", "second answer: 43"]
    );
    let notes: Vec<&str> = state.notes.iter().map(|n| n.text.as_str()).collect();
    assert_eq!(notes, ["done", "resumed", "done"]);
}

/// T4 / A5: stopping one agent (its registry cancel token) ends only that
/// agent; its siblings and the main session keep running.
#[tokio::test(flavor = "multi_thread")]
async fn stopping_one_agent_leaves_siblings_and_the_main_session_running() {
    let (address, _bodies) = serve_recorded(vec![Step::Hang]).await;
    let ctx = context_for(address);
    let main_turn = ctx.cancel_token.clone();
    let mut ids = Vec::new();
    for name in ["p2 stop a", "p2 stop b", "p2 stop c"] {
        ids.push(start_background(&ctx, name).await);
    }
    for name in ["p2 stop a", "p2 stop b", "p2 stop c"] {
        wait_for(name, |e| e.status == AgentStatus::Running).await;
    }
    let registry = global_agent_registry();
    assert!(registry.cancel(&ids[2]));
    let stopped = wait_for("p2 stop c", |e| e.status.is_terminal()).await;
    assert_eq!(stopped.status, AgentStatus::Stopped);
    // Give the siblings time to (wrongly) stop too.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(entry_named("p2 stop a").unwrap().status, AgentStatus::Running);
    assert_eq!(entry_named("p2 stop b").unwrap().status, AgentStatus::Running);
    assert!(!main_turn.is_cancelled(), "the main session's turn is untouched");
    // The monitor store agrees it was cancelled, with no wake-up.
    for _ in 0..200 {
        if claurst_core::tasks::global_registry()
            .get(&ids[2])
            .is_some_and(|t| !t.is_running())
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        claurst_core::tasks::global_registry().get(&ids[2]).unwrap().status,
        claurst_core::tasks::TaskStatus::Cancelled
    );
    for id in &ids[..2] {
        registry.cancel(id);
    }
    wait_for("p2 stop a", |e| e.status.is_terminal()).await;
    wait_for("p2 stop b", |e| e.status.is_terminal()).await;
}

/// T9: interrupting an agent's turn (Esc in its view) cancels only that
/// turn: the agent ends stopped with its history kept, a sibling and the
/// main session keep running, and a later message resumes it in context.
#[tokio::test(flavor = "multi_thread")]
async fn interrupt_cancels_only_that_agents_turn() {
    let (address_a, bodies_a) = serve_recorded(vec![Step::Hang, Step::Text("resumed fine")]).await;
    let (address_b, _bodies_b) = serve_recorded(vec![Step::Hang]).await;
    let ctx_a = context_for(address_a);
    let ctx_b = context_for(address_b);
    let main_turn = ctx_a.cancel_token.clone();
    let a = start_background(&ctx_a, "p2 interrupt a").await;
    let b = start_background(&ctx_b, "p2 interrupt b").await;
    wait_requests(&bodies_a, 1).await;
    wait_for("p2 interrupt b", |e| e.status == AgentStatus::Running).await;
    let session_a = session_of(&a);
    assert!(session_a.turn_in_progress());
    assert!(session_a.interrupt());
    let e = wait_for("p2 interrupt a", |e| e.status.is_terminal()).await;
    assert_eq!(e.status, AgentStatus::Stopped);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(entry_named("p2 interrupt b").unwrap().status, AgentStatus::Running, "sibling untouched");
    assert!(!main_turn.is_cancelled(), "main session untouched");
    assert!(!session_a.interrupt(), "no turn left to interrupt");

    assert_eq!(session_a.deliver("carry on please", crate::DeliveryMode::Queued), crate::Delivery::Resumed);
    let e = wait_for("p2 interrupt a", |e| e.status == AgentStatus::Done).await;
    assert_eq!(e.result_preview.as_deref(), Some("resumed fine"));
    let second = request_texts(&bodies_a.lock().unwrap()[1]);
    let p = position_of(&second, "do the thing");
    let marker = position_of(&second, claurst_core::system_prompt::TURN_ABORTED_MESSAGE);
    let m = position_of(&second, "carry on please");
    assert!(p < marker && marker <= m, "history, the interrupt marker, the message: {second:#?}");
    global_agent_registry().cancel(&b);
    wait_for("p2 interrupt b", |e| e.status.is_terminal()).await;
}

/// Ctrl+Enter ("send now"): the agent's turn is interrupted and the message
/// is delivered at once; the agent keeps running (it does not end stopped).
#[tokio::test(flavor = "multi_thread")]
async fn send_now_interrupts_the_turn_and_delivers_at_once() {
    let (address, bodies) = serve_recorded(vec![Step::Hang, Step::Text("switched course")]).await;
    let ctx = context_for(address);
    let id = start_background(&ctx, "p2 send now").await;
    wait_requests(&bodies, 1).await;
    let session = session_of(&id);
    assert_eq!(session.deliver("stop that, do this", crate::DeliveryMode::Now), crate::Delivery::SentNow);
    let e = wait_for("p2 send now", |e| e.status.is_terminal()).await;
    assert_eq!(e.status, AgentStatus::Done, "kept running through the interrupt");
    assert_eq!(e.result_preview.as_deref(), Some("switched course"));
    let second = request_texts(&bodies.lock().unwrap()[1]);
    assert!(position_of(&second, "do the thing") < position_of(&second, "stop that, do this"));
}

/// Ctrl+B: a sync agent the main session waits on is moved to the
/// background: the tool call returns at once, the agent keeps running as a
/// background agent and its result reaches the monitor store.
#[tokio::test(flavor = "multi_thread")]
async fn ctrl_b_moves_a_foreground_sync_agent_to_the_background() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let (address, bodies) =
        serve_recorded(vec![Step::Gated(gate.clone(), Box::new(Step::Text("late result")))]).await;
    let ctx = context_for(address);
    // Not scoped to an agent: a main-session tool call, so a foreground job.
    let task = tokio::spawn(async move {
        crate::agent_tool::AgentTool
            .execute(agent_input("p2 ctrl-b", false), &ctx)
            .await
    });
    wait_requests(&bodies, 1).await;
    let jobs = claurst_core::foreground_jobs::global_foreground_jobs();
    let mut signalled = Vec::new();
    for _ in 0..200 {
        signalled = jobs.background_where(|label| label == "agent: p2 ctrl-b");
        if !signalled.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(signalled, ["agent: p2 ctrl-b"]);
    let result = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("the tool call returns without waiting for the agent")
        .unwrap();
    assert!(!result.is_error, "{}", result.content);
    let reply: Value = serde_json::from_str(&result.content).unwrap();
    assert_eq!(reply["status"], "running");
    assert!(reply["message"].as_str().unwrap().contains("moved agent 'p2 ctrl-b' to the background"));
    let id = reply["agent_id"].as_str().unwrap().to_string();
    let e = entry_named("p2 ctrl-b").unwrap();
    assert_eq!(e.id, id);
    assert_eq!(e.kind, AgentKind::Background);
    assert_eq!(e.status, AgentStatus::Running, "still running");
    assert!(!jobs.labels().iter().any(|l| l == "agent: p2 ctrl-b"), "no longer a foreground job");

    gate.notify_one();
    let e = wait_for("p2 ctrl-b", |e| e.status.is_terminal()).await;
    assert_eq!(e.status, AgentStatus::Done);
    for _ in 0..200 {
        if claurst_core::tasks::global_registry()
            .get(&id)
            .is_some_and(|t| !t.is_running())
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let task = claurst_core::tasks::global_registry().get(&id).unwrap();
    assert_eq!(task.status, claurst_core::tasks::TaskStatus::Completed);
    assert!(task.render_output().contains("late result"));
}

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

/// T4 with a tool running: stopping an agent while its Bash command runs
/// ends the agent at once (the command is killed), not when the command
/// would have finished.
#[tokio::test(flavor = "multi_thread")]
async fn stopping_an_agent_mid_tool_call_ends_it_at_once() {
    let (address, _bodies) = serve_recorded(vec![
        Step::Tool { name: "Bash", args: r#"{"command":"sleep 31339"}"# },
        Step::Text("never reached"),
    ])
    .await;
    let mut ctx = context_for(address);
    ctx.permission_handler = Arc::new(AllowAllHandler);
    ctx.working_dir = std::env::temp_dir();
    let id = start_background(&ctx, "p2 stop mid tool").await;
    wait_for("p2 stop mid tool", |e| {
        matches!(&e.activity, claurst_core::agent_registry::AgentActivity::Tool(n) if n == "Bash")
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let started = std::time::Instant::now();
    assert!(global_agent_registry().cancel(&id));
    let e = wait_for("p2 stop mid tool", |e| e.status.is_terminal()).await;
    assert_eq!(e.status, AgentStatus::Stopped);
    assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());
}

/// Upstream bug fixed with phase 2: the provider path (every non-Anthropic
/// provider, custom-openai included) ran tool calls without watching
/// the cancel token, so Esc / a stop only took effect once the command
/// finished. Now the call in flight is abandoned (and its PTY child killed)
/// at once, every tool_use still gets a tool_result, and the loop returns
/// Cancelled without sending the results back to the model.
#[tokio::test(flavor = "multi_thread")]
async fn provider_path_cancel_abandons_the_running_tool_at_once() {
    let (address, bodies) = serve_recorded(vec![
        Step::Tool { name: "Bash", args: r#"{"command":"sleep 31340"}"# },
        Step::Text("must not be requested"),
    ])
    .await;
    let mut ctx = context_for(address);
    ctx.permission_handler = Arc::new(AllowAllHandler);
    ctx.working_dir = std::env::temp_dir();
    let provider_registry = claurst_api::ProviderRegistry::from_config(
        &ctx.config,
        claurst_api::client::ClientConfig {
            api_key: "test-key".to_string(),
            ..Default::default()
        },
    );
    let config = QueryConfig {
        model: "llama-cpp/test-model".to_string(),
        max_turns: 3,
        provider_registry: Some(Arc::new(provider_registry)),
        ..Default::default()
    };
    let client = claurst_api::AnthropicClient::new(claurst_api::client::ClientConfig {
        api_key: "test-key".to_string(),
        ..Default::default()
    })
    .unwrap();
    let tools = claurst_tools::all_tools();
    let cancel = tokio_util::sync::CancellationToken::new();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let loop_cancel = cancel.clone();
    let task = tokio::spawn(async move {
        let mut messages = vec![claurst_core::types::Message::user("run it")];
        let outcome = run_query_loop(
            &client,
            &mut messages,
            &tools,
            &ctx,
            &config,
            claurst_core::cost::CostTracker::new(),
            Some(tx),
            loop_cancel,
            None,
        )
        .await;
        (outcome, messages)
    });
    // Wait for the Bash call to start.
    loop {
        match tokio::time::timeout(Duration::from_secs(10), rx.recv()).await.unwrap() {
            Some(QueryEvent::ToolStart { tool_name, .. }) if tool_name == "Bash" => break,
            Some(_) => continue,
            None => panic!("loop ended before the tool started"),
        }
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let started = std::time::Instant::now();
    cancel.cancel();
    let (outcome, messages) = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("the loop returns right after the cancel")
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());
    assert!(matches!(outcome, QueryOutcome::Cancelled));
    let last = messages.last().unwrap();
    assert_eq!(last.role, claurst_core::types::Role::User);
    assert!(
        last.content_blocks().iter().any(|b| matches!(
            b,
            claurst_core::types::ContentBlock::ToolResult { is_error: Some(true), .. }
        )),
        "the tool_use is answered"
    );
    assert!(last.get_all_text().contains("cancelled") || format!("{last:?}").contains("cancelled"));
    assert_eq!(bodies.lock().unwrap().len(), 1, "no request after the cancel");
    // The command was killed with its future.
    tokio::time::sleep(Duration::from_millis(300)).await;
    if let Ok(out) = std::process::Command::new("pgrep").arg("-f").arg("sleep 31340").output() {
        assert!(out.stdout.is_empty(), "sleep still running");
    }
}

// ---------------------------------------------------------------------------
// Phase 2 fix round 1
// ---------------------------------------------------------------------------

/// M2: messaging a finished agent reopens its entry with the new stop token
/// at once (before the resumed run starts), so a stop issued right away
/// reaches the new run: it ends Stopped without asking the model.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_right_after_a_resume_reaches_the_new_run() {
    let (address, bodies) =
        serve_recorded(vec![Step::Text("first"), Step::Text("must not be asked")]).await;
    let ctx = context_for(address);
    let result = crate::agent_tool::AgentTool
        .execute(agent_input("fr1 resume race", false), &ctx)
        .await;
    assert_eq!(result.content, "first");
    let id = entry_named("fr1 resume race").unwrap().id;
    let session = session_of(&id);
    let registry = global_agent_registry();
    assert_eq!(session.deliver("again", crate::DeliveryMode::Queued), crate::Delivery::Resumed);
    // Synchronously after deliver: running, with a token a stop can cancel.
    let e = registry.get(&id).unwrap();
    assert_eq!(e.status, AgentStatus::Running);
    assert!(registry.cancel(&id), "the stop finds the new run's token");
    let e = wait_for("fr1 resume race", |e| e.status.is_terminal()).await;
    assert_eq!(e.status, AgentStatus::Stopped);
    for _ in 0..100 {
        if !session.is_running() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!session.is_running());
    assert_eq!(bodies.lock().unwrap().len(), 1, "the stopped resume never asked the model");
}

/// M1: a message sent while an agent is being stopped is not dropped with
/// the input queued before the stop: the agent resumes with it once the
/// stopped run has ended.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_sent_while_stopping_resumes_the_agent() {
    let (address, bodies) =
        serve_recorded(vec![Step::Hang, Step::Text("resumed after the stop")]).await;
    let ctx = context_for(address);
    let id = start_background(&ctx, "fr1 after stop").await;
    wait_requests(&bodies, 1).await;
    let session = session_of(&id);
    assert_eq!(session.deliver("queued before the stop", crate::DeliveryMode::Queued), crate::Delivery::Queued);
    assert!(global_agent_registry().cancel(&id));
    let delivery = session.deliver("sent after the stop", crate::DeliveryMode::Queued);
    // Normally the run is still ending; if it already ended, it resumes.
    assert!(
        matches!(delivery, crate::Delivery::AfterStop | crate::Delivery::Resumed),
        "{delivery:?}"
    );
    let e = wait_for("fr1 after stop", |e| {
        e.status == AgentStatus::Done && e.result_preview.as_deref() == Some("resumed after the stop")
    })
    .await;
    assert_eq!(e.id, id);
    let second = request_texts(&bodies.lock().unwrap()[1]);
    assert!(position_of(&second, "sent after the stop") > 0);
    assert!(
        !second.iter().any(|t| t.contains("queued before the stop")),
        "input queued before the stop is dropped: {second:#?}"
    );
    let notes: Vec<String> = session.transcript().lock().notes.iter().map(|n| n.text.clone()).collect();
    assert!(notes.iter().any(|n| n.contains("1 queued message(s) not delivered")), "{notes:?}");
}

/// M7: a running agent with input queued shows Waiting until its loop
/// delivers the input, then Running again.
#[tokio::test(flavor = "multi_thread")]
async fn queued_input_shows_waiting_until_delivered() {
    let gate1 = Arc::new(tokio::sync::Notify::new());
    let gate2 = Arc::new(tokio::sync::Notify::new());
    let (address, bodies) = serve_recorded(vec![
        Step::Gated(gate1.clone(), Box::new(Step::Tool { name: "Glob", args: r#"{"pattern":"*.none"}"# })),
        Step::Gated(gate2.clone(), Box::new(Step::Text("done"))),
    ])
    .await;
    let ctx = context_for(address);
    let id = start_background(&ctx, "fr1 waiting").await;
    wait_requests(&bodies, 1).await;
    let session = session_of(&id);
    assert_eq!(global_agent_registry().get(&id).unwrap().status, AgentStatus::Running);
    assert_eq!(session.deliver("a note", crate::DeliveryMode::Queued), crate::Delivery::Queued);
    assert_eq!(global_agent_registry().get(&id).unwrap().status, AgentStatus::Waiting);
    gate1.notify_one();
    wait_requests(&bodies, 2).await;
    let e = wait_for("fr1 waiting", |e| e.status == AgentStatus::Running).await;
    assert_eq!(e.status, AgentStatus::Running, "delivered: running again");
    gate2.notify_one();
    let e = wait_for("fr1 waiting", |e| e.status.is_terminal()).await;
    assert_eq!(e.status, AgentStatus::Done);
}

/// M8: a resumed team member runs on a child of its TeamDelete token, so
/// deleting the team stops it; once the team is deleted it is not resumed.
#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_team_member_still_stops_with_its_team() {
    let (address, _bodies) = serve_recorded(vec![Step::Text("member done"), Step::Hang]).await;
    let ctx = Arc::new(context_for(address));
    let team_cancel = tokio_util::sync::CancellationToken::new();
    let identity = claurst_tools::TeamAgentIdentity {
        agent_id: "agent-0@fr1-team".to_string(),
        name: "fr1 member".to_string(),
        team_id: "fr1-team".to_string(),
        team_cancel: team_cancel.clone(),
    };
    let text = crate::agent_tool::run_team_member(
        "fr1-team/fr1 member".to_string(),
        "do the thing".to_string(),
        None,
        None,
        Some(2),
        ctx,
        identity,
    )
    .await;
    assert_eq!(text, "member done");
    let session = session_of("agent-0@fr1-team");
    assert_eq!(session.deliver("more please", crate::DeliveryMode::Queued), crate::Delivery::Resumed);
    wait_for("fr1 member", |e| e.status == AgentStatus::Running).await;
    team_cancel.cancel(); // TeamDelete
    let e = wait_for("fr1 member", |e| e.status.is_terminal()).await;
    assert_eq!(e.status, AgentStatus::Stopped, "deleting the team stops the resumed member");
    for _ in 0..100 {
        if !session.is_running() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(matches!(
        session.deliver("again", crate::DeliveryMode::Queued),
        crate::Delivery::Refused(reason) if reason.contains("team was deleted")
    ));
}

/// M9: the monitor store follows a resumed background agent: running again
/// with the new token, so `monitor cancel` stops the resumed run.
#[tokio::test(flavor = "multi_thread")]
async fn monitor_cancel_stops_a_resumed_agent() {
    let (address, _bodies) = serve_recorded(vec![Step::Text("first"), Step::Hang]).await;
    let ctx = context_for(address);
    let id = start_background(&ctx, "fr1 monitor").await;
    wait_for("fr1 monitor", |e| e.status == AgentStatus::Done).await;
    let tasks = claurst_core::tasks::global_registry();
    for _ in 0..200 {
        if tasks.get(&id).is_some_and(|t| !t.is_running()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(tasks.get(&id).unwrap().status, claurst_core::tasks::TaskStatus::Completed);
    assert_eq!(session_of(&id).deliver("go on", crate::DeliveryMode::Queued), crate::Delivery::Resumed);
    assert_eq!(tasks.get(&id).unwrap().status, claurst_core::tasks::TaskStatus::Running, "monitor sees it running");
    wait_for("fr1 monitor", |e| e.status == AgentStatus::Running).await;
    tasks.cancel(&id); // the monitor tool's cancel
    let e = wait_for("fr1 monitor", |e| e.status.is_terminal()).await;
    assert_eq!(e.status, AgentStatus::Stopped);
    assert_eq!(tasks.get(&id).unwrap().status, claurst_core::tasks::TaskStatus::Cancelled);
}

/// Review "cannot verify" 1: a run dropped while its tool call ran leaves a
/// tool_use with no result in the history. Resuming repairs it before the
/// next request: on the provider path the request answers the call before
/// the new message; for the Anthropic API the same history normalizes to an
/// assistant tool_use followed by a user tool_result.
#[tokio::test(flavor = "multi_thread")]
async fn a_cut_off_tool_call_is_answered_before_a_resume() {
    let (address, bodies) = serve_recorded(vec![
        Step::Tool { name: "Bash", args: r#"{"command":"sleep 31342"}"# },
        Step::Text("picked up again"),
    ])
    .await;
    let mut ctx = context_for(address);
    ctx.permission_handler = Arc::new(AllowAllHandler);
    ctx.working_dir = std::env::temp_dir();
    let task = tokio::spawn(async move {
        crate::agent_tool::AgentTool
            .execute(agent_input("fr1 dangling", false), &ctx)
            .await
    });
    wait_for("fr1 dangling", |e| {
        matches!(&e.activity, claurst_core::agent_registry::AgentActivity::Tool(n) if n == "Bash")
    })
    .await;
    task.abort(); // the parent drops the call mid-tool
    let e = wait_for("fr1 dangling", |e| e.status.is_terminal()).await;
    let session = session_of(&e.id);
    let mut history = None;
    for _ in 0..200 {
        history = session.history();
        if history.is_some() && !session.is_running() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let history = history.expect("history free after the drop");
    let last = history.last().unwrap();
    assert_eq!(last.role, claurst_core::types::Role::Assistant);
    assert!(!last.get_tool_use_blocks().is_empty(), "a dangling tool_use: {history:#?}");

    // Anthropic shape: the request-boundary pass answers it.
    let mut with_message = history.clone();
    with_message.push(claurst_core::types::Message::user("continue"));
    let repaired = claurst_api::normalize_anthropic_messages(&crate::sanitize_history(with_message));
    let n = repaired.len();
    assert_eq!(repaired[n - 2].role, claurst_core::types::Role::Assistant);
    let answer = repaired[n - 1].content_blocks();
    assert!(
        matches!(answer.first(), Some(claurst_core::types::ContentBlock::ToolResult { .. })),
        "tool_result first in the next user message: {answer:#?}"
    );
    assert!(repaired[n - 1].get_all_text().contains("continue") || format!("{answer:?}").contains("continue"));

    // Provider shape, end to end: the resume request answers call_1 first.
    assert_eq!(session.deliver("continue", crate::DeliveryMode::Queued), crate::Delivery::Resumed);
    wait_for("fr1 dangling", |e| e.status == AgentStatus::Done).await;
    let body = bodies.lock().unwrap()[1].clone();
    let messages = body["messages"].as_array().unwrap();
    let call = messages
        .iter()
        .position(|m| m["role"] == "assistant" && m["tool_calls"].is_array())
        .expect("the tool call is in the history");
    assert_eq!(messages[call + 1]["role"], "tool", "{messages:#?}");
    assert_eq!(messages[call + 1]["tool_call_id"], "call_1");
    let texts = request_texts(&body);
    let message_at = texts
        .iter()
        .rposition(|t| t.starts_with("user:") && t.contains("continue"))
        .unwrap_or_else(|| panic!("{texts:#?}"));
    assert!(message_at > call + 1, "the message comes after the answered call: {texts:#?}");
}

// ---------------------------------------------------------------------------
// Phase 3: model-side SendMessage and TaskStop through the registry
// ---------------------------------------------------------------------------

/// T6: the model-side SendMessage reaches a running agent by NAME through
/// its own queue (delivered after its current tool call, exactly like a
/// message the user types) and resumes it with its history once it has
/// finished; an unknown name is an error listing the valid names. TaskStop
/// by id stops an agent through its registry cancel token.
#[tokio::test(flavor = "multi_thread")]
async fn model_side_send_message_by_name_and_task_stop_by_id() {
    use claurst_tools::Tool as _;
    let gate = Arc::new(tokio::sync::Notify::new());
    let (address, bodies) = serve_recorded(vec![
        Step::Gated(
            gate.clone(),
            Box::new(Step::Tool { name: "Glob", args: r#"{"pattern":"*.nothing"}"# }),
        ),
        Step::Text("noted the v2 schema"),
        Step::Text("the schema is v2"),
    ])
    .await;
    let ctx = context_for(address);
    let id = start_background(&ctx, "p3 send target").await;
    wait_requests(&bodies, 1).await;

    // Running: by name, queued behind its tool call.
    let sent = claurst_tools::SendMessageTool
        .execute(json!({"to": "p3 send target", "message": "use the v2 schema"}), &ctx)
        .await;
    assert!(!sent.is_error, "{}", sent.content);
    assert!(sent.content.contains("after its current tool calls"), "{}", sent.content);
    let session = session_of(&id);
    assert_eq!(session.pending_messages().len(), 1);
    assert!(session.pending_messages()[0].ends_with("use the v2 schema"));
    gate.notify_one();
    let done = wait_for("p3 send target", |e| e.status.is_terminal()).await;
    assert_eq!(done.status, AgentStatus::Done);
    let second = request_texts(&bodies.lock().unwrap()[1]);
    let tool = second.iter().position(|t| t.starts_with("tool:")).expect("tool result");
    let message = position_of(&second, "use the v2 schema");
    assert!(tool < message, "after the tool result: {second:#?}");
    assert!(second[message].contains("[Message from the main session]"), "{second:#?}");

    // Finished: the message resumes it under the same id, with history.
    let sent = claurst_tools::SendMessageTool
        .execute(json!({"to": "P3 SEND TARGET", "message": "which schema?"}), &ctx)
        .await;
    assert!(!sent.is_error, "{}", sent.content);
    assert!(sent.content.contains("resumed"), "{}", sent.content);
    wait_requests(&bodies, 3).await;
    let resumed = wait_for("p3 send target", |e| e.status.is_terminal()).await;
    assert_eq!((resumed.id.as_str(), resumed.status.clone()), (id.as_str(), AgentStatus::Done));
    let third = request_texts(&bodies.lock().unwrap()[2]);
    assert!(position_of(&third, "noted the v2 schema") < position_of(&third, "which schema?"), "{third:#?}");

    // Unknown names: an error listing the valid names; nothing delivered.
    let unknown = claurst_tools::SendMessageTool
        .execute(json!({"to": "p3 nobody", "message": "hello"}), &ctx)
        .await;
    assert!(unknown.is_error);
    assert!(unknown.content.contains("p3 send target"), "{}", unknown.content);

    // TaskStop by id: stops the agent through its registry token; the
    // monitor store marks it cancelled (no wake-up).
    let (address, _bodies) = serve_recorded(vec![Step::Hang]).await;
    let ctx = context_for(address);
    let stop_id = start_background(&ctx, "p3 stop target").await;
    wait_for("p3 stop target", |e| e.status == AgentStatus::Running).await;
    let stopped = claurst_tools::TaskStopTool
        .execute(json!({"task_id": stop_id}), &ctx)
        .await;
    assert!(!stopped.is_error, "{}", stopped.content);
    assert!(stopped.content.contains("Stopping agent p3 stop target"), "{}", stopped.content);
    let ended = wait_for("p3 stop target", |e| e.status.is_terminal()).await;
    assert_eq!(ended.status, AgentStatus::Stopped);
    assert_eq!(
        claurst_core::tasks::global_registry().get(&stop_id).unwrap().status,
        claurst_core::tasks::TaskStatus::Cancelled
    );
    let again = claurst_tools::TaskStopTool
        .execute(json!({"task_id": stop_id}), &ctx)
        .await;
    assert!(again.is_error && again.content.contains("already ended"), "{}", again.content);
    // A sync agent (no monitor entry) stops the same way, through monitor
    // cancel too: one stop path.
    let (address, _bodies) = serve_recorded(vec![Step::Hang]).await;
    let ctx = context_for(address);
    let sync_ctx = ctx.clone();
    let sync = tokio::spawn(async move {
        crate::agent_tool::AgentTool
            .execute(agent_input("p3 sync stop target", false), &sync_ctx)
            .await
    });
    let sync_entry = wait_for("p3 sync stop target", |e| e.status == AgentStatus::Running).await;
    let cancelled = claurst_tools::MonitorTool
        .execute(json!({"action": "cancel", "task_id": sync_entry.id}), &ctx)
        .await;
    assert!(!cancelled.is_error, "{}", cancelled.content);
    let result = tokio::time::timeout(Duration::from_secs(10), sync).await.unwrap().unwrap();
    assert!(result.is_error && result.content.contains("cancelled"), "{}", result.content);
    assert_eq!(entry_named("p3 sync stop target").unwrap().status, AgentStatus::Stopped);
}

/// The tool names a recorded (OpenAI-shaped) request offered the model.
fn request_tool_names(body: &Value) -> Vec<String> {
    body["tools"]
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .filter_map(|t| t["function"]["name"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// A7 / G10: a background agent gets exactly the tools of its `tools`
/// allowlist, like a sync agent (the background path used to ignore it).
#[tokio::test(flavor = "multi_thread")]
async fn background_agents_honour_the_tools_allowlist() {
    let (address, bodies) = serve_recorded(vec![Step::Text("listed")]).await;
    let ctx = context_for(address);
    let mut input = agent_input("p3 bg allowlist", true);
    input["tools"] = json!(["Glob", "Read"]);
    let result = crate::agent_tool::AgentTool.execute(input, &ctx).await;
    assert!(!result.is_error, "{}", result.content);
    wait_for("p3 bg allowlist", |e| e.status.is_terminal()).await;
    let mut sync_input = agent_input("p3 sync allowlist", false);
    sync_input["tools"] = json!(["Glob", "Read"]);
    let result = crate::agent_tool::AgentTool.execute(sync_input, &ctx).await;
    assert!(!result.is_error, "{}", result.content);
    let bodies = bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2);
    for body in &bodies {
        let mut names = request_tool_names(body);
        names.sort();
        assert_eq!(names, ["Glob", "Read"], "background and sync agents alike");
    }
}

/// A7 / G9: in managed-agents mode at most `max_concurrent_executors`
/// executors run at once; extra spawns wait (shown as waiting, queued for a
/// slot) and start when a slot frees up; a queued agent can be stopped
/// before it ever sends a request; nothing deadlocks.
#[tokio::test(flavor = "multi_thread")]
async fn managed_mode_runs_at_most_max_concurrent_executors() {
    let (address, bodies) = serve_recorded(vec![Step::Hang]).await;
    let mut ctx = context_for(address);
    ctx.managed_agent_config = Some(claurst_core::config::ManagedAgentConfig {
        enabled: true,
        manager_model: String::new(),
        executor_model: String::new(),
        executor_max_turns: 2,
        max_concurrent_executors: 1,
        budget_split: Default::default(),
        total_budget_usd: None,
        preset_name: None,
        executor_isolation: false,
    });
    let first = start_background(&ctx, "p3 slot one").await;
    let second = start_background(&ctx, "p3 slot two").await;
    let third = start_background(&ctx, "p3 slot three").await;
    wait_requests(&bodies, 1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(bodies.lock().unwrap().len(), 1, "one executor at a time");
    for name in ["p3 slot two", "p3 slot three"] {
        let queued = entry_named(name).unwrap();
        assert_eq!(queued.status, AgentStatus::Waiting, "{name}");
        assert_eq!(
            queued.activity,
            claurst_core::agent_registry::AgentActivity::QueuedForSlot { limit: 1 },
            "{name}"
        );
    }
    let registry = global_agent_registry();
    // A queued agent stops without ever sending a request.
    assert!(registry.cancel(&third));
    let stopped = wait_for("p3 slot three", |e| e.status.is_terminal()).await;
    assert_eq!(stopped.status, AgentStatus::Stopped);
    assert_eq!(bodies.lock().unwrap().len(), 1);
    // The running one stops: the next queued one gets the slot and starts.
    assert!(registry.cancel(&first));
    wait_for("p3 slot one", |e| e.status.is_terminal()).await;
    wait_requests(&bodies, 2).await;
    let running = wait_for("p3 slot two", |e| e.status == AgentStatus::Running).await;
    assert_ne!(running.activity, claurst_core::agent_registry::AgentActivity::QueuedForSlot { limit: 1 });
    assert!(registry.cancel(&second));
    wait_for("p3 slot two", |e| e.status.is_terminal()).await;
    assert_eq!(bodies.lock().unwrap().len(), 2, "the stopped queued agent never ran");
}

/// Fix round 1 (review finding 1): a message to an agent that waits for an
/// executor slot goes to its queue; it does not start the agent early (no
/// second loop, no bypass of max_concurrent_executors). The message is in
/// the first request of that agent's run once it gets a slot, and a stop
/// reaches the real run.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_to_a_queued_executor_waits_for_its_slot() {
    use claurst_tools::Tool as _;
    let gate = Arc::new(tokio::sync::Notify::new());
    let (address, bodies) = serve_recorded(vec![
        Step::Gated(gate.clone(), Box::new(Step::Text("first executor done"))),
        Step::Hang,
    ])
    .await;
    let mut ctx = context_for(address);
    ctx.managed_agent_config = Some(claurst_core::config::ManagedAgentConfig {
        enabled: true,
        manager_model: String::new(),
        executor_model: String::new(),
        executor_max_turns: 2,
        max_concurrent_executors: 1,
        budget_split: Default::default(),
        total_budget_usd: None,
        preset_name: None,
        executor_isolation: false,
    });
    let _first = start_background(&ctx, "fr1 slot one").await;
    let second = start_background(&ctx, "fr1 slot two").await;
    let third = start_background(&ctx, "fr1 slot three").await;
    wait_requests(&bodies, 1).await;
    wait_for("fr1 slot two", |e| {
        e.activity == claurst_core::agent_registry::AgentActivity::QueuedForSlot { limit: 1 }
    })
    .await;

    // The model messages the queued agent (and the human would use the same
    // delivery): queued for the run that waits for its slot.
    let sent = claurst_tools::SendMessageTool
        .execute(json!({"to": "fr1 slot two", "message": "use the v3 schema"}), &ctx)
        .await;
    assert!(!sent.is_error, "{}", sent.content);
    assert!(sent.content.contains("waiting for an executor slot"), "the reply says it is queued for a slot: {}", sent.content);
    let session = session_of(&second);
    assert!(session.is_running(), "the queued run owns the session");
    assert_eq!(session.pending_messages().len(), 1);
    // A broadcast reaches it the same way (not a resume).
    assert_eq!(session.deliver("and keep it short", crate::DeliveryMode::Queued), crate::Delivery::Queued);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(bodies.lock().unwrap().len(), 1, "still one executor in flight: no early start");
    let queued = entry_named("fr1 slot two").unwrap();
    assert_eq!(queued.status, AgentStatus::Waiting);

    // The first executor finishes: the second gets the slot and its first
    // request carries both messages after its task.
    gate.notify_one();
    wait_requests(&bodies, 2).await;
    let first_of_second = request_texts(&bodies.lock().unwrap()[1]);
    let task = position_of(&first_of_second, "do the thing");
    let message = position_of(&first_of_second, "use the v3 schema");
    assert!(task < message, "{first_of_second:#?}");
    position_of(&first_of_second, "and keep it short");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(bodies.lock().unwrap().len(), 2, "exactly one run of the second agent, and the third still waits");

    // x reaches the real run (one loop, its token is the registry's).
    let registry = global_agent_registry();
    assert!(registry.cancel(&second));
    let stopped = wait_for("fr1 slot two", |e| e.status.is_terminal()).await;
    assert_eq!(stopped.status, AgentStatus::Stopped);
    assert!(!session.is_running());
    // The third now gets the slot; stop it too.
    wait_requests(&bodies, 3).await;
    assert!(registry.cancel(&third));
    wait_for("fr1 slot three", |e| e.status.is_terminal()).await;
    assert_eq!(bodies.lock().unwrap().len(), 3);
}

/// Fix round 1: a run counts as started from `begin_run`, before the agent
/// is set up or scheduled: a message then is queued (never a resume / a
/// second run); dropping the start without running ends it, and a later
/// message can resume.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_during_setup_is_queued_for_the_starting_run() {
    let registry = global_agent_registry();
    let spec = claurst_core::agent_registry::AgentSpec::new("fr1-setup", "fr1 setup", AgentKind::Background);
    let session = crate::AgentSession::new(registry.clone(), spec.clone(), claurst_core::cost::CostTracker::new(), "task");
    registry.register(spec, claurst_core::cost::CostTracker::new());
    session.attach();
    let generation = registry.generation("fr1-setup");
    let token = tokio_util::sync::CancellationToken::new();
    let start = session.begin_run(token);
    assert!(session.is_running());
    assert_eq!(session.deliver("early message", crate::DeliveryMode::Queued), crate::Delivery::Queued);
    assert_eq!(registry.generation("fr1-setup"), generation, "no resume took the entry over");
    assert_eq!(session.pending_messages(), ["early message"]);
    drop(start);
    assert!(!session.is_running(), "a start dropped before running ends the run");
}

/// Final wave I2: an agent moved to the background with Ctrl+B survives Esc
/// on the main turn (the parent's cancel); before the move, the parent's
/// cancel still stops a sync agent; a `run_in_background` agent keeps the
/// stock #218 behaviour and stops with the turn that started it.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_moved_with_ctrl_b_survives_esc_on_the_main_turn() {
    let (address, bodies) = serve_recorded(vec![Step::Hang]).await;
    let ctx = context_for(address);
    let main_turn = ctx.cancel_token.clone();
    let bg_ctx = ctx.clone();
    let task = tokio::spawn(async move {
        crate::agent_tool::AgentTool
            .execute(agent_input("fw ctrl-b esc", false), &ctx)
            .await
    });
    wait_requests(&bodies, 1).await;
    // A background agent started from the same turn.
    let bg_id = start_background(&bg_ctx, "fw bg same turn").await;
    wait_requests(&bodies, 2).await;
    let jobs = claurst_core::foreground_jobs::global_foreground_jobs();
    for _ in 0..200 {
        if !jobs.background_where(|label| label == "agent: fw ctrl-b esc").is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let result = tokio::time::timeout(Duration::from_secs(10), task).await.unwrap().unwrap();
    assert!(!result.is_error, "{}", result.content);
    // Esc on the main turn.
    main_turn.cancel();
    let stock = wait_for("fw bg same turn", |e| e.status.is_terminal()).await;
    assert_eq!(stock.status, AgentStatus::Stopped, "run_in_background: stock #218, stops with its turn");
    tokio::time::sleep(Duration::from_millis(400)).await;
    let moved = entry_named("fw ctrl-b esc").unwrap();
    assert_eq!(moved.status, AgentStatus::Running, "the agent moved with Ctrl+B keeps running");
    assert!(global_agent_registry().cancel(&moved.id), "x still stops it");
    wait_for("fw ctrl-b esc", |e| e.status.is_terminal()).await;
    let _ = bg_id;

    // Not moved: the parent's cancel stops a sync agent (through the link).
    let (address, bodies) = serve_recorded(vec![Step::Hang]).await;
    let ctx = context_for(address);
    let main_turn = ctx.cancel_token.clone();
    let sync = tokio::spawn(async move {
        scope_agent(
            "fw-parent".to_string(),
            crate::agent_tool::AgentTool.execute(agent_input("fw sync linked", false), &ctx),
        )
        .await
    });
    wait_requests(&bodies, 1).await;
    main_turn.cancel();
    let result = tokio::time::timeout(Duration::from_secs(10), sync).await.unwrap().unwrap();
    assert!(result.is_error && result.content.contains("cancelled"), "{}", result.content);
    assert_eq!(entry_named("fw sync linked").unwrap().status, AgentStatus::Stopped);
}

/// Final wave I1: a model message that resumes a finished agent gets the
/// answer back: to the main model as a completion notice (a sync-origin
/// agent gets a monitor entry so it can be read too), to a sending agent as
/// a message in its queue. The reply says how the answer arrives.
#[tokio::test(flavor = "multi_thread")]
async fn the_answer_of_a_model_resumed_agent_returns_to_the_sender() {
    use claurst_core::agent_registry::{AgentMessenger, MessageOrigin, SendOutcome};
    use claurst_tools::Tool as _;
    let (address, _bodies) = serve_recorded(vec![
        Step::Text("first answer"),
        Step::Text("second answer: 42"),
        Step::Text("third answer: 43"),
    ])
    .await;
    let mut ctx = context_for(address);
    let (notice_tx, mut notice_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    ctx.completion_notifier = Some(claurst_tools::CompletionNotifier::new(move |msg| {
        let _ = notice_tx.send(msg);
    }));
    // A sync agent (no monitor entry) runs to its end.
    let result = crate::agent_tool::AgentTool.execute(agent_input("fw reply target", false), &ctx).await;
    assert_eq!(result.content, "first answer");
    let id = entry_named("fw reply target").unwrap().id;
    assert!(claurst_core::tasks::global_registry().get(&id).is_none(), "sync: no monitor entry yet");

    // The main session messages it.
    let sent = claurst_tools::SendMessageTool
        .execute(json!({"to": "fw reply target", "message": "what is the answer?"}), &ctx)
        .await;
    assert!(!sent.is_error, "{}", sent.content);
    assert!(sent.content.contains("resumed") && sent.content.contains("sent to you automatically"), "{}", sent.content);
    let notice = tokio::time::timeout(Duration::from_secs(20), notice_rx.recv()).await.unwrap().unwrap();
    assert!(notice.contains("second answer: 42"), "{notice}");
    assert!(notice.contains("reply_to=\"your SendMessage\""), "{notice}");
    // Readable through the monitor too.
    for _ in 0..200 {
        if claurst_core::tasks::global_registry().get(&id).is_some_and(|t| !t.is_running()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let task = claurst_core::tasks::global_registry().get(&id).expect("a monitor entry for the resumed sync agent");
    assert!(task.render_output().contains("second answer: 42"));

    // An agent sends it the message: the answer goes into that agent's queue.
    struct Inbox(parking_lot::Mutex<Vec<String>>);
    impl AgentMessenger for Inbox {
        fn send_message(&self, text: &str, _origin: MessageOrigin) -> Result<SendOutcome, String> {
            self.0.lock().push(text.to_string());
            Ok(SendOutcome::Queued)
        }
    }
    let registry = global_agent_registry();
    registry.register(
        claurst_core::agent_registry::AgentSpec::new("fw-asker", "fw asker", AgentKind::Background),
        claurst_core::cost::CostTracker::new(),
    );
    let inbox = Arc::new(Inbox(parking_lot::Mutex::new(Vec::new())));
    registry.set_messenger("fw-asker", inbox.clone());
    wait_for("fw reply target", |e| e.status.is_terminal()).await;
    let sent = scope_agent(
        "fw-asker".to_string(),
        claurst_tools::SendMessageTool.execute(json!({"to": "fw reply target", "message": "and now?"}), &ctx),
    )
    .await;
    assert!(!sent.is_error, "{}", sent.content);
    assert!(sent.content.contains("delivered to you as a message"), "{}", sent.content);
    for _ in 0..500 {
        if !inbox.0.lock().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let got = inbox.0.lock().clone();
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(got[0].starts_with("[Reply from fw reply target") && got[0].contains("third answer: 43"), "{got:?}");
}

/// Residual pass FW-4: a model message that arrives while a RESUMED run is
/// being stopped gets the answer of the run it starts, not the stopped
/// run's "cancelled" result; the stopped run's own sender gets that one.
#[tokio::test(flavor = "current_thread")]
async fn a_message_during_the_stop_of_a_resumed_run_gets_the_next_runs_answer() {
    use claurst_core::agent_registry::{AgentReply, ReplySink};
    use claurst_tools::Tool as _;
    let (address, bodies) = serve_recorded(vec![
        Step::Text("first answer"),
        Step::Hang,
        Step::Text("answer after the stop"),
    ])
    .await;
    let ctx = context_for(address);
    let result = crate::agent_tool::AgentTool.execute(agent_input("fw4 target", false), &ctx).await;
    assert_eq!(result.content, "first answer");
    let id = entry_named("fw4 target").unwrap().id;
    let session = session_of(&id);
    let got: Arc<StdMutex<Vec<(&'static str, String)>>> = Arc::new(StdMutex::new(Vec::new()));
    let sink = |tag: &'static str| -> ReplySink {
        let got = got.clone();
        Arc::new(move |reply: &AgentReply| got.lock().unwrap().push((tag, reply.text.clone())))
    };
    // Resumed run R1 (its request hangs).
    let first = session.deliver_with_reply("first message", crate::DeliveryMode::Queued, Some(sink("m1")));
    assert_eq!(first, crate::Delivery::Resumed);
    for _ in 0..500 {
        if bodies.lock().unwrap().len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(bodies.lock().unwrap().len(), 2, "R1 is waiting for the model");
    // Stop R1; a message arrives while it is being stopped (no await in
    // between: the run cannot end first on this single-threaded runtime).
    assert!(global_agent_registry().cancel(&id));
    let second = session.deliver_with_reply("second message", crate::DeliveryMode::Queued, Some(sink("m2")));
    assert_eq!(second, crate::Delivery::AfterStop);
    for _ in 0..1000 {
        if got.lock().unwrap().len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let got = got.lock().unwrap().clone();
    assert_eq!(got.len(), 2, "{got:?}");
    let m1 = got.iter().find(|(tag, _)| *tag == "m1").expect("m1 answered");
    let m2 = got.iter().find(|(tag, _)| *tag == "m2").expect("m2 answered");
    assert!(!m1.1.contains("answer after the stop"), "R1's sender gets R1's end: {m1:?}");
    assert!(m2.1.contains("answer after the stop"), "the message during the stop gets R2's answer: {m2:?}");
}
