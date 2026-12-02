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
