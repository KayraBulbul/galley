use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, BufWriter};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::mpsc;

use crate::config::AiConfig;
use crate::harness::{
    HarnessCommand, HarnessEvent, HarnessStatus, PermissionOption, PostContext,
};
use crate::preview::signal_process_group;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActorState {
    Disconnected,
    Initializing,
    Authenticating,
    CreatingSession,
    Idle,
    InTurn,
    AuthRequired,
    Failed,
}

#[derive(Debug, Clone)]
enum PendingRequest {
    Initialize,
    Authenticate,
    NewSession {
        pending_prompt: Option<(String, PostContext)>,
    },
    Prompt {
        session_id: String,
    },
}

struct AcpProcess {
    child: Child,
    pid: Option<u32>,
    stdin: BufWriter<ChildStdin>,
}

impl AcpProcess {
    async fn send_json(&mut self, value: &Value) -> Result<()> {
        let mut line = serde_json::to_string(value)?;
        line.push('\n');
        self.stdin.write_all(line.as_bytes()).await?;
        self.stdin.flush().await?;
        Ok(())
    }

    fn shutdown(&mut self) {
        if let Ok(Some(_)) = self.child.try_wait() {
            self.pid = None;
            return;
        }
        if let Some(pid) = self.pid.take() {
            signal_process_group(pid, false);
            std::thread::sleep(std::time::Duration::from_millis(80));
            if !matches!(self.child.try_wait(), Ok(Some(_))) {
                signal_process_group(pid, true);
                let _ = self.child.start_kill();
            }
        } else {
            let _ = self.child.start_kill();
        }
    }
}

impl Drop for AcpProcess {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub struct AcpHandle {
    pub tx: mpsc::UnboundedSender<HarnessCommand>,
}

impl AcpHandle {
    pub fn spawn(
        cwd: PathBuf,
        ai_config: AiConfig,
        event_tx: mpsc::UnboundedSender<HarnessEvent>,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        tokio::spawn(run_acp_actor(cwd, ai_config, cmd_rx, event_tx));
        Self { tx: cmd_tx }
    }

    pub fn send(&self, cmd: HarnessCommand) {
        let _ = self.tx.send(cmd);
    }
}

struct Actor {
    cwd: PathBuf,
    ai_config: AiConfig,
    event_tx: mpsc::UnboundedSender<HarnessEvent>,
    stdout_tx: mpsc::UnboundedSender<StdoutMsg>,
    stderr_tx: mpsc::UnboundedSender<String>,

    state: ActorState,
    process: Option<AcpProcess>,
    conn_gen: u64,
    next_id: u64,
    pending: HashMap<u64, PendingRequest>,
    agent_name: String,
    offered_auth_methods: Vec<String>,
    session_id: Option<String>,
    /// `None` means the newly created session is unbound and ready to bind to the first post prompted.
    active_slug: Option<String>,
    session_primed: bool,
    tried_auth: bool,
    queued_prompt: Option<(String, PostContext)>,
    stderr_tail: Vec<String>,
}

enum StdoutMsg {
    Line(u64, String),
    Eof(u64),
    Err(u64, String),
}

impl Actor {
    fn new(
        cwd: PathBuf,
        ai_config: AiConfig,
        event_tx: mpsc::UnboundedSender<HarnessEvent>,
        stdout_tx: mpsc::UnboundedSender<StdoutMsg>,
        stderr_tx: mpsc::UnboundedSender<String>,
    ) -> Self {
        let agent_name = ai_config.harness.clone();
        Self {
            cwd,
            ai_config,
            event_tx,
            stdout_tx,
            stderr_tx,
            state: ActorState::Disconnected,
            process: None,
            conn_gen: 0,
            next_id: 1,
            pending: HashMap::new(),
            agent_name,
            offered_auth_methods: Vec::new(),
            session_id: None,
            active_slug: None,
            session_primed: false,
            tried_auth: false,
            queued_prompt: None,
            stderr_tail: Vec::new(),
        }
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn clear_queued_prompts(&mut self) {
        self.queued_prompt = None;
        for req in self.pending.values_mut() {
            if let PendingRequest::NewSession { pending_prompt } = req {
                *pending_prompt = None;
            }
        }
    }

    async fn connect(&mut self, initial_prompt: Option<(String, PostContext)>) {
        if let Some(mut p) = self.process.take() {
            p.shutdown();
        }
        self.conn_gen = self.conn_gen.wrapping_add(1);
        let conn_gen = self.conn_gen;
        self.pending.clear();
        self.session_id = None;
        self.active_slug = None;
        self.session_primed = false;
        self.tried_auth = false;
        self.offered_auth_methods.clear();
        self.queued_prompt = initial_prompt;
        self.stderr_tail.clear();

        self.state = ActorState::Initializing;
        let _ = self
            .event_tx
            .send(HarnessEvent::Status(HarnessStatus::Connecting));

        match spawn_acp_process(
            &self.cwd,
            &self.ai_config,
            conn_gen,
            self.stdout_tx.clone(),
            self.stderr_tx.clone(),
        ) {
            Ok(mut proc) => {
                let id = self.alloc_id();
                let req = build_initialize_request(id);
                if let Err(err) = proc.send_json(&req).await {
                    self.state = ActorState::Failed;
                    self.queued_prompt = None;
                    let _ = self.event_tx.send(HarnessEvent::Status(HarnessStatus::Error(
                        format!("Failed to send initialize: {err}"),
                    )));
                } else {
                    self.pending.insert(id, PendingRequest::Initialize);
                    self.process = Some(proc);
                }
            }
            Err(err) => {
                self.state = ActorState::Failed;
                self.queued_prompt = None;
                let _ = self
                    .event_tx
                    .send(HarnessEvent::Status(HarnessStatus::Error(err.to_string())));
            }
        }
    }

    async fn send_cancel_if_in_turn(&mut self) {
        if self.state == ActorState::InTurn
            && let (Some(proc), Some(sid)) = (self.process.as_mut(), self.session_id.as_deref())
        {
            let notif = json!({
                "jsonrpc": "2.0",
                "method": "session/cancel",
                "params": { "sessionId": sid }
            });
            let _ = proc.send_json(&notif).await;
        }
    }

    async fn start_new_session(&mut self, pending_prompt: Option<(String, PostContext)>) {
        self.session_id = None;
        self.active_slug = None;
        self.session_primed = false;
        self.state = ActorState::CreatingSession;

        let id = self.alloc_id();
        let req = build_session_new_request(id, &self.cwd);
        if let Some(proc) = self.process.as_mut() {
            if let Err(err) = proc.send_json(&req).await {
                self.state = ActorState::Failed;
                let _ = self.event_tx.send(HarnessEvent::Error(format!(
                    "Failed to start ACP session: {err}"
                )));
                return;
            }
            if pending_prompt.is_some() {
                let _ = self
                    .event_tx
                    .send(HarnessEvent::Status(HarnessStatus::Thinking));
            }
            self.pending
                .insert(id, PendingRequest::NewSession { pending_prompt });
        }
    }

    async fn dispatch_prompt_on_current_session(&mut self, text: String, ctx: PostContext) {
        let Some(sid) = self.session_id.clone() else {
            self.start_new_session(Some((text, ctx))).await;
            return;
        };

        self.active_slug = Some(ctx.slug.clone());
        let full_text = if !self.session_primed {
            self.session_primed = true;
            build_contextual_prompt(&text, &ctx)
        } else {
            text
        };

        let id = self.alloc_id();
        let req = build_session_prompt_request(id, &sid, &full_text);
        if let Some(proc) = self.process.as_mut() {
            if let Err(err) = proc.send_json(&req).await {
                self.state = ActorState::Idle;
                let _ = self
                    .event_tx
                    .send(HarnessEvent::Error(format!("Failed to send prompt: {err}")));
                let _ = self.event_tx.send(HarnessEvent::Status(HarnessStatus::Ready {
                    agent_name: self.agent_name.clone(),
                }));
            } else {
                self.state = ActorState::InTurn;
                self.pending.insert(
                    id,
                    PendingRequest::Prompt {
                        session_id: sid,
                    },
                );
                let _ = self
                    .event_tx
                    .send(HarnessEvent::Status(HarnessStatus::Thinking));
            }
        }
    }

    async fn handle_command(&mut self, cmd: HarnessCommand) -> bool {
        match cmd {
            HarnessCommand::Shutdown => {
                self.send_cancel_if_in_turn().await;
                if let Some(mut p) = self.process.take() {
                    p.shutdown();
                }
                return false;
            }
            HarnessCommand::Connect => {
                self.connect(None).await;
            }
            HarnessCommand::ResetSession => {
                self.send_cancel_if_in_turn().await;
                self.clear_queued_prompts();
                self.pending
                    .retain(|_, v| !matches!(v, PendingRequest::Prompt { .. }));
                if self.process.is_some()
                    && matches!(self.state, ActorState::Idle | ActorState::InTurn)
                {
                    self.start_new_session(None).await;
                }
            }
            HarnessCommand::Cancel => {
                self.clear_queued_prompts();
                self.send_cancel_if_in_turn().await;
            }
            HarnessCommand::RespondPermission {
                request_id,
                option_id,
            } => {
                if let Some(proc) = self.process.as_mut() {
                    let resp = build_permission_response(request_id, option_id);
                    if let Err(err) = proc.send_json(&resp).await {
                        let _ = self.event_tx.send(HarnessEvent::Error(format!(
                            "Failed to send permission response: {err}"
                        )));
                    }
                }
            }
            HarnessCommand::SendPrompt { text, context } => match self.state {
                ActorState::Disconnected | ActorState::Failed | ActorState::AuthRequired => {
                    self.connect(Some((text, context))).await;
                }
                ActorState::Initializing
                | ActorState::Authenticating
                | ActorState::CreatingSession => {
                    // Queue safely until handshake completes — never violate initialize ordering
                    self.queued_prompt = Some((text, context));
                }
                ActorState::InTurn => {
                    let _ = self.event_tx.send(HarnessEvent::Error(
                        "An AI turn is already running — wait for completion or press Esc to cancel."
                            .to_string(),
                    ));
                }
                ActorState::Idle => {
                    // Reuse unbound session (`active_slug == None`) OR session already bound to this slug
                    let can_reuse = self.session_id.is_some()
                        && (self.active_slug.is_none()
                            || self.active_slug.as_deref() == Some(context.slug.as_str()));
                    if can_reuse {
                        self.dispatch_prompt_on_current_session(text, context).await;
                    } else {
                        self.start_new_session(Some((text, context))).await;
                    }
                }
            },
        }
        true
    }

    async fn handle_incoming_line(&mut self, line: &str) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            return;
        };

        // 1) Server -> Client notification (method present, no id)
        if let Some(method) = msg.get("method").and_then(|m| m.as_str()) {
            if msg.get("id").is_none() {
                self.handle_notification(method, &msg);
                return;
            }

            // 2) Server -> Client request (method + id)
            self.handle_server_request(method, &msg).await;
            return;
        }

        // 3) Response to our outgoing JSON-RPC request
        if let Some(id) = msg.get("id").and_then(|v| v.as_u64())
            && let Some(kind) = self.pending.remove(&id)
        {
            self.handle_response(kind, &msg).await;
        }
    }

    fn handle_notification(&self, method: &str, msg: &Value) {
        if method != "session/update" {
            return;
        }

        // Ignore notifications belonging to an old/cancelled session
        if let Some(notif_sid) = msg.pointer("/params/sessionId").and_then(|v| v.as_str())
            && self.session_id.as_deref() != Some(notif_sid)
        {
            return;
        }

        let Some(update) = msg.pointer("/params/update") else {
            return;
        };
        let kind = update
            .get("sessionUpdate")
            .and_then(|v| v.as_str())
            .unwrap_or("");

        match kind {
            "agent_message_chunk" => {
                if let Some(text) = update.pointer("/content/text").and_then(|v| v.as_str()) {
                    let _ = self
                        .event_tx
                        .send(HarnessEvent::AssistantChunk(text.to_string()));
                }
            }
            "agent_thought_chunk" => {
                if let Some(text) = update.pointer("/content/text").and_then(|v| v.as_str()) {
                    let _ = self
                        .event_tx
                        .send(HarnessEvent::ThoughtChunk(text.to_string()));
                }
            }
            "tool_call" | "tool_call_update" => {
                let id = update
                    .get("toolCallId")
                    .and_then(|v| v.as_str())
                    .unwrap_or("tool")
                    .to_string();
                let title = update
                    .get("title")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string())
                    .or_else(|| {
                        if kind == "tool_call" {
                            update
                                .get("kind")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string())
                        } else {
                            None
                        }
                    });
                let status = update
                    .get("status")
                    .and_then(|v| v.as_str())
                    .unwrap_or("running")
                    .to_string();
                let _ = self.event_tx.send(HarnessEvent::ToolCall {
                    id,
                    title,
                    status,
                });
            }
            _ => {}
        }
    }

    async fn handle_server_request(&mut self, method: &str, msg: &Value) {
        let Some(request_id) = msg.get("id").cloned() else {
            return;
        };

        if method == "session/request_permission" {
            // If this permission request belongs to a cancelled/old session, cancel it cleanly.
            if let Some(req_sid) = msg.pointer("/params/sessionId").and_then(|v| v.as_str())
                && self.session_id.as_deref() != Some(req_sid)
            {
                if let Some(proc) = self.process.as_mut() {
                    let _ = proc
                        .send_json(&build_permission_response(request_id, None))
                        .await;
                }
                return;
            }

            let title = msg
                .pointer("/params/toolCall/title")
                .and_then(|v| v.as_str())
                .unwrap_or("Tool action")
                .to_string();
            let kind = msg
                .pointer("/params/toolCall/kind")
                .and_then(|v| v.as_str())
                .unwrap_or("edit")
                .to_string();

            let options: Vec<PermissionOption> = msg
                .pointer("/params/options")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|opt| {
                            let option_id = opt.get("optionId")?.as_str()?.to_string();
                            let name = opt
                                .get("name")
                                .and_then(|v| v.as_str())
                                .unwrap_or(&option_id)
                                .to_string();
                            let kind = opt
                                .get("kind")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            Some(PermissionOption {
                                option_id,
                                name,
                                kind,
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();

            if self.ai_config.auto_approve
                && let Some(chosen) = pick_allow_option(&options, false)
            {
                if let Some(proc) = self.process.as_mut() {
                    let resp = build_permission_response(request_id, Some(chosen));
                    let _ = proc.send_json(&resp).await;
                }
                return;
            }

            let _ = self.event_tx.send(HarnessEvent::PermissionRequest {
                request_id,
                title,
                kind,
                options,
            });
        } else if let Some(proc) = self.process.as_mut() {
            let resp = json!({
                "jsonrpc": "2.0",
                "id": request_id,
                "error": {
                    "code": -32601,
                    "message": format!("Method not supported by galley: {method}")
                }
            });
            let _ = proc.send_json(&resp).await;
        }
    }

    async fn handle_response(&mut self, kind: PendingRequest, msg: &Value) {
        if let Some(err) = msg.get("error") {
            let code = err.get("code").and_then(|v| v.as_i64()).unwrap_or(0);
            let message = err
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("Unknown ACP error")
                .to_string();

            match kind {
                PendingRequest::NewSession { pending_prompt } => {
                    let needs_auth = code == -32000 || message.to_lowercase().contains("auth");
                    if needs_auth && !self.tried_auth {
                        self.tried_auth = true;
                        if pending_prompt.is_some() {
                            self.queued_prompt = pending_prompt;
                        }
                        if let Some(method_id) = self.select_auth_method() {
                            self.state = ActorState::Authenticating;
                            let id = self.alloc_id();
                            let req = build_authenticate_request(id, &method_id);
                            if let Some(proc) = self.process.as_mut()
                                && proc.send_json(&req).await.is_ok()
                            {
                                self.pending.insert(id, PendingRequest::Authenticate);
                                return;
                            }
                        }
                    }
                    if needs_auth {
                        self.state = ActorState::AuthRequired;
                        let hint = self.format_auth_hint(&message);
                        let _ = self
                            .event_tx
                            .send(HarnessEvent::Status(HarnessStatus::AuthRequired(hint)));
                    } else {
                        self.state = ActorState::Failed;
                        let _ = self
                            .event_tx
                            .send(HarnessEvent::Status(HarnessStatus::Error(message)));
                    }
                }
                PendingRequest::Authenticate => {
                    self.state = ActorState::AuthRequired;
                    let hint = self.format_auth_hint(&message);
                    let _ = self
                        .event_tx
                        .send(HarnessEvent::Status(HarnessStatus::AuthRequired(hint)));
                }
                PendingRequest::Prompt { session_id } => {
                    if self.session_id.as_deref() != Some(session_id.as_str()) {
                        return;
                    }
                    self.state = ActorState::Idle;
                    let _ = self.event_tx.send(HarnessEvent::Error(message));
                    let _ = self.event_tx.send(HarnessEvent::Status(HarnessStatus::Ready {
                        agent_name: self.agent_name.clone(),
                    }));
                    let _ = self
                        .event_tx
                        .send(HarnessEvent::TurnComplete { stop_reason: None });
                }
                PendingRequest::Initialize => {
                    self.state = ActorState::Failed;
                    let _ = self.event_tx.send(HarnessEvent::Status(HarnessStatus::Error(
                        format!("ACP initialize failed: {message}"),
                    )));
                }
            }
            return;
        }

        let result = msg.get("result").unwrap_or(&Value::Null);

        match kind {
            PendingRequest::Initialize => {
                if let Some(ver) = result.get("protocolVersion").and_then(|v| v.as_u64())
                    && ver != 1
                {
                    self.state = ActorState::Failed;
                    let _ = self.event_tx.send(HarnessEvent::Status(HarnessStatus::Error(
                        format!("Unsupported ACP protocolVersion {ver} (galley supports v1)"),
                    )));
                    return;
                }

                if let Some(name) = result.pointer("/agentInfo/name").and_then(|v| v.as_str()) {
                    self.agent_name = name.to_string();
                }

                self.offered_auth_methods = result
                    .get("authMethods")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|m| m.get("id").and_then(|v| v.as_str()).map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();

                let queued = self.queued_prompt.take();
                self.start_new_session(queued).await;
            }
            PendingRequest::Authenticate => {
                let queued = self.queued_prompt.take();
                self.start_new_session(queued).await;
            }
            PendingRequest::NewSession { pending_prompt } => {
                let sid = result
                    .get("sessionId")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                self.session_id = sid;
                self.session_primed = false;
                self.state = ActorState::Idle;

                let next_prompt = pending_prompt.or_else(|| self.queued_prompt.take());
                if let Some((text, ctx)) = next_prompt {
                    self.dispatch_prompt_on_current_session(text, ctx).await;
                } else {
                    let _ = self.event_tx.send(HarnessEvent::Status(HarnessStatus::Ready {
                        agent_name: self.agent_name.clone(),
                    }));
                }
            }
            PendingRequest::Prompt { session_id } => {
                if self.session_id.as_deref() != Some(session_id.as_str()) {
                    return;
                }
                let stop_reason = result
                    .get("stopReason")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                self.state = ActorState::Idle;
                let _ = self
                    .event_tx
                    .send(HarnessEvent::TurnComplete { stop_reason });
                let _ = self.event_tx.send(HarnessEvent::Status(HarnessStatus::Ready {
                    agent_name: self.agent_name.clone(),
                }));
            }
        }
    }

    fn select_auth_method(&self) -> Option<String> {
        if let Some(pref) = &self.ai_config.auth_method
            && (self.offered_auth_methods.is_empty()
                || self.offered_auth_methods.iter().any(|m| m == pref))
        {
            return Some(pref.clone());
        }
        self.offered_auth_methods.first().cloned()
    }

    fn format_auth_hint(&self, server_message: &str) -> String {
        let (bin, _) = self.ai_config.resolved_command();
        if bin == "agy" {
            format!(
                "{server_message}\nRun `agy acp --login` in your terminal, then press F5 to reconnect."
            )
        } else {
            format!(
                "{server_message}\nAuthenticate `{bin}` in your terminal, then press F5 to reconnect."
            )
        }
    }
}

async fn run_acp_actor(
    cwd: PathBuf,
    ai_config: AiConfig,
    mut cmd_rx: mpsc::UnboundedReceiver<HarnessCommand>,
    event_tx: mpsc::UnboundedSender<HarnessEvent>,
) {
    let (stdout_tx, mut stdout_rx) = mpsc::unbounded_channel::<StdoutMsg>();
    let (stderr_tx, mut stderr_rx) = mpsc::unbounded_channel::<String>();
    let mut actor = Actor::new(cwd, ai_config, event_tx, stdout_tx, stderr_tx);

    loop {
        tokio::select! {
            Some(err_line) = stderr_rx.recv() => {
                if actor.stderr_tail.len() >= 20 {
                    actor.stderr_tail.remove(0);
                }
                actor.stderr_tail.push(err_line);
            }

            maybe_cmd = cmd_rx.recv() => {
                let Some(cmd) = maybe_cmd else {
                    if let Some(mut p) = actor.process.take() {
                        p.shutdown();
                    }
                    break;
                };
                if !actor.handle_command(cmd).await {
                    break;
                }
            }

            // Dedicated stdout reader task guarantees `read_until` is never cancelled mid-line by `select!`.
            Some(msg) = stdout_rx.recv() => {
                match msg {
                    StdoutMsg::Line(conn_gen, line) => {
                        if conn_gen == actor.conn_gen {
                            actor.handle_incoming_line(&line).await;
                        }
                    }
                    StdoutMsg::Eof(conn_gen) => {
                        if conn_gen != actor.conn_gen {
                            continue;
                        }
                        actor.process = None;
                        actor.session_id = None;
                        actor.active_slug = None;
                        actor.pending.clear();
                        actor.queued_prompt = None;
                        actor.state = ActorState::Failed;
                        let detail = if actor.stderr_tail.is_empty() {
                            "ACP process exited unexpectedly".to_string()
                        } else {
                            format!(
                                "ACP exited: {}",
                                actor.stderr_tail.last().cloned().unwrap_or_default()
                            )
                        };
                        let _ = actor.event_tx.send(HarnessEvent::TurnComplete { stop_reason: None });
                        let _ = actor.event_tx.send(HarnessEvent::Status(HarnessStatus::Error(detail)));
                    }
                    StdoutMsg::Err(conn_gen, err) => {
                        if conn_gen != actor.conn_gen {
                            continue;
                        }
                        actor.process = None;
                        actor.session_id = None;
                        actor.active_slug = None;
                        actor.pending.clear();
                        actor.queued_prompt = None;
                        actor.state = ActorState::Failed;
                        let _ = actor.event_tx.send(HarnessEvent::TurnComplete { stop_reason: None });
                        let _ = actor.event_tx.send(HarnessEvent::Status(HarnessStatus::Error(
                            format!("ACP stdout read error: {err}")
                        )));
                    }
                }
            }
        }
    }
}

fn spawn_acp_process(
    cwd: &Path,
    ai_config: &AiConfig,
    conn_gen: u64,
    stdout_tx: mpsc::UnboundedSender<StdoutMsg>,
    stderr_tx: mpsc::UnboundedSender<String>,
) -> Result<AcpProcess> {
    let (program, args) = ai_config.resolved_command();
    let mut cmd = Command::new(&program);
    cmd.args(&args)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = cmd.spawn().with_context(|| {
        format!(
            "Failed to spawn ACP harness '{} {}' — is '{}' installed and on your PATH?",
            program,
            args.join(" "),
            program
        )
    })?;

    let pid = child.id();
    let stdin = child.stdin.take().context("ACP child missing stdin")?;
    let stdout = child.stdout.take().context("ACP child missing stdout")?;

    // Dedicated cancel-safe stdout line reader task
    tokio::spawn(async move {
        let mut reader = BufReader::new(stdout);
        let mut buf = Vec::with_capacity(4096);
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf).await {
                Ok(0) => {
                    let _ = stdout_tx.send(StdoutMsg::Eof(conn_gen));
                    break;
                }
                Ok(_) => {
                    let line = String::from_utf8_lossy(&buf).into_owned();
                    if stdout_tx.send(StdoutMsg::Line(conn_gen, line)).is_err() {
                        break;
                    }
                }
                Err(err) => {
                    let _ = stdout_tx.send(StdoutMsg::Err(conn_gen, err.to_string()));
                    break;
                }
            }
        }
    });

    if let Some(stderr) = child.stderr.take() {
        tokio::spawn(async move {
            let mut reader = BufReader::new(stderr);
            let mut buf = Vec::with_capacity(512);
            loop {
                buf.clear();
                match reader.read_until(b'\n', &mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let line = String::from_utf8_lossy(&buf)
                            .trim_end_matches(['\r', '\n'])
                            .to_string();
                        let _ = stderr_tx.send(line);
                    }
                }
            }
        });
    }

    Ok(AcpProcess {
        child,
        pid,
        stdin: BufWriter::new(stdin),
    })
}

fn build_initialize_request(id: u64) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "initialize",
        "params": {
            "protocolVersion": 1,
            "clientCapabilities": {},
            "clientInfo": {
                "name": "galley",
                "version": env!("CARGO_PKG_VERSION")
            }
        }
    })
}

fn build_session_new_request(id: u64, cwd: &Path) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "session/new",
        "params": {
            "cwd": cwd.to_string_lossy(),
            "mcpServers": []
        }
    })
}

fn build_authenticate_request(id: u64, method_id: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "authenticate",
        "params": {
            "methodId": method_id
        }
    })
}

fn build_session_prompt_request(id: u64, session_id: &str, text: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "session/prompt",
        "params": {
            "sessionId": session_id,
            "prompt": [
                {
                    "type": "text",
                    "text": text
                }
            ]
        }
    })
}

pub fn build_permission_response(request_id: Value, option_id: Option<String>) -> Value {
    let outcome = match option_id {
        Some(opt) => json!({
            "outcome": "selected",
            "optionId": opt
        }),
        None => json!({
            "outcome": "cancelled"
        }),
    };

    json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "result": {
            "outcome": outcome
        }
    })
}

fn build_contextual_prompt(user_prompt: &str, ctx: &PostContext) -> String {
    let mut preamble = format!(
        "[Galley Publishing Studio Context]\n\
         You are assisting the author inside Galley while editing the markdown post at:\n\
         - File: {}\n\
         - Slug: {}\n\
         - Frontmatter schema:\n{}\n\
         Guidelines:\n\
         - Preserve the author's authentic voice unless asked to change tone.\n\
         - When asked to edit, restructure, fix grammar, or fill in frontmatter (description/tags), edit the file directly and reply with a concise summary of what you changed.\n\
         - When asked for ideas, critique, or feedback only, reply concisely without modifying the file.\n\
         - Keep frontmatter strictly valid according to the schema above.\n",
        ctx.path.display(),
        ctx.slug,
        ctx.frontmatter_schema,
    );

    if let Some(extra) = &ctx.custom_instructions
        && !extra.trim().is_empty()
    {
        preamble.push_str(&format!("- Author instructions: {}\n", extra.trim()));
    }

    format!("{preamble}\n[Author request]\n{user_prompt}")
}

pub fn pick_allow_option(options: &[PermissionOption], always: bool) -> Option<String> {
    let target_kind = if always { "allow_always" } else { "allow_once" };
    options
        .iter()
        .find(|o| o.kind == target_kind)
        .or_else(|| options.iter().find(|o| o.kind.starts_with("allow")))
        .or_else(|| {
            options.iter().find(|o| {
                let lower = o.option_id.to_lowercase();
                lower.contains("allow") || lower.contains("proceed")
            })
        })
        .map(|o| o.option_id.clone())
}

pub fn pick_reject_option(options: &[PermissionOption]) -> Option<String> {
    options
        .iter()
        .find(|o| o.kind == "reject_once")
        .or_else(|| options.iter().find(|o| o.kind.starts_with("reject")))
        .or_else(|| {
            options.iter().find(|o| {
                let lower = o.option_id.to_lowercase();
                lower.contains("reject") || lower.contains("deny")
            })
        })
        .map(|o| o.option_id.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_valid_acp_permission_responses() {
        let selected = build_permission_response(json!(7), Some("proceed_once".to_string()));
        assert_eq!(selected["id"], 7);
        assert_eq!(selected["result"]["outcome"]["outcome"], "selected");
        assert_eq!(selected["result"]["outcome"]["optionId"], "proceed_once");

        let cancelled = build_permission_response(json!(8), None);
        assert_eq!(cancelled["result"]["outcome"]["outcome"], "cancelled");
    }

    #[test]
    fn picks_allow_and_reject_options_safely() {
        let opts = vec![
            PermissionOption {
                option_id: "deny".into(),
                name: "Reject".into(),
                kind: "reject_once".into(),
            },
            PermissionOption {
                option_id: "once".into(),
                name: "Allow once".into(),
                kind: "allow_once".into(),
            },
            PermissionOption {
                option_id: "always".into(),
                name: "Allow always".into(),
                kind: "allow_always".into(),
            },
        ];
        assert_eq!(pick_allow_option(&opts, false).as_deref(), Some("once"));
        assert_eq!(pick_allow_option(&opts, true).as_deref(), Some("always"));
        assert_eq!(pick_reject_option(&opts).as_deref(), Some("deny"));

        // Must NEVER fall back to a reject option when looking for allow
        let reject_only = vec![opts[0].clone()];
        assert_eq!(pick_allow_option(&reject_only, false), None);
    }

    #[tokio::test]
    async fn end_to_end_mock_acp_reuses_unbound_session_and_handles_permissions() {
        let script = r#"
import json, sys

session_count = 0
for line in sys.stdin:
    msg = json.loads(line)
    method = msg.get("method")
    req_id = msg.get("id")
    if method == "initialize":
        print(json.dumps({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {"protocolVersion": 1, "agentInfo": {"name": "Mock ACP"}}
        }), flush=True)
    elif method == "session/new":
        session_count += 1
        print(json.dumps({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {"sessionId": f"sess-{session_count}"}
        }), flush=True)
    elif method == "session/prompt":
        assert session_count == 1, f"Expected 1 session, got {session_count}"
        sid = msg["params"]["sessionId"]
        print(json.dumps({
            "jsonrpc": "2.0",
            "id": 99,
            "method": "session/request_permission",
            "params": {
                "sessionId": sid,
                "toolCall": {"title": "Edit post.md", "kind": "edit"},
                "options": [
                    {"optionId": "allow_1", "name": "Allow once", "kind": "allow_once"},
                    {"optionId": "deny_1", "name": "Reject", "kind": "reject_once"}
                ]
            }
        }), flush=True)
        resp = json.loads(sys.stdin.readline())
        assert resp["id"] == 99
        assert resp["result"]["outcome"]["optionId"] == "allow_1"

        # Stale session notification should be ignored
        print(json.dumps({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "stale-session",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "STALE"}
                }
            }
        }), flush=True)

        print(json.dumps({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "Polished your intro!"}
                }
            }
        }), flush=True)
        print(json.dumps({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {"stopReason": "end_turn"}
        }), flush=True)
"#;

        let ai_cfg = AiConfig {
            harness: "mock".to_string(),
            command: Some("python3".to_string()),
            args: Some(vec!["-u".to_string(), "-c".to_string(), script.to_string()]),
            auth_method: None,
            auto_approve: false,
            system_prompt: None,
        };

        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let handle = AcpHandle::spawn(PathBuf::from("/tmp"), ai_cfg, ev_tx);
        handle.send(HarnessCommand::Connect);

        let mut ready = false;
        while let Ok(Some(ev)) =
            tokio::time::timeout(std::time::Duration::from_secs(5), ev_rx.recv()).await
        {
            if matches!(ev, HarnessEvent::Status(HarnessStatus::Ready { .. })) {
                ready = true;
                break;
            }
        }
        assert!(ready, "ACP harness should reach Ready status");

        handle.send(HarnessCommand::SendPrompt {
            text: "Tighten intro".to_string(),
            context: PostContext {
                slug: "test-post".to_string(),
                path: PathBuf::from("/tmp/test-post.md"),
                frontmatter_schema: "title: string".to_string(),
                custom_instructions: None,
            },
        });

        let mut received_text = String::new();
        let mut saw_perm = false;
        let mut completed = false;
        while let Ok(Some(ev)) =
            tokio::time::timeout(std::time::Duration::from_secs(5), ev_rx.recv()).await
        {
            match ev {
                HarnessEvent::PermissionRequest {
                    request_id,
                    options,
                    ..
                } => {
                    saw_perm = true;
                    let chosen = pick_allow_option(&options, false);
                    handle.send(HarnessCommand::RespondPermission {
                        request_id,
                        option_id: chosen,
                    });
                }
                HarnessEvent::AssistantChunk(chunk) => received_text.push_str(&chunk),
                HarnessEvent::TurnComplete { stop_reason } => {
                    assert_eq!(stop_reason.as_deref(), Some("end_turn"));
                    completed = true;
                    break;
                }
                _ => {}
            }
        }

        handle.send(HarnessCommand::Shutdown);
        assert!(saw_perm);
        assert_eq!(received_text, "Polished your intro!");
        assert!(completed);
    }
}
