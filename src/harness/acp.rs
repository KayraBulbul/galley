use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, BufReader, BufWriter};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::mpsc;

use crate::config::ResolvedProvider;
use crate::harness::{
    HarnessCommand, HarnessEvent, HarnessStatus, MAX_HARNESS_STDERR_LINE, MAX_HARNESS_STDOUT_LINE,
    PermissionOption, PostContext, build_contextual_prompt, read_capped_line,
};
use crate::preview::{process_group_alive, signal_process_group};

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
    SetConfigOption {
        session_id: String,
        model: String,
        pending_prompt: Option<(String, PostContext)>,
    },
    SetModel {
        session_id: String,
        model: String,
        prior_error: Option<String>,
        pending_prompt: Option<(String, PostContext)>,
    },
    Prompt {
        session_id: String,
    },
}

struct AcpProcess {
    child: Child,
    pgid: Option<u32>,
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

    async fn shutdown_async(&mut self) {
        let _ = self.child.try_wait();
        if let Some(pgid) = self.pgid.take() {
            signal_process_group(pgid, false);
            tokio::time::sleep(Duration::from_millis(80)).await;
            if process_group_alive(pgid) {
                signal_process_group(pgid, true);
            }
        }
        let _ = self.child.start_kill();
        let _ = self.child.try_wait();
    }

    fn shutdown_sync(&mut self) {
        let _ = self.child.try_wait();
        if let Some(pgid) = self.pgid.take() {
            signal_process_group(pgid, false);
            std::thread::sleep(Duration::from_millis(80));
            if process_group_alive(pgid) {
                signal_process_group(pgid, true);
            }
        }
        let _ = self.child.start_kill();
        let _ = self.child.try_wait();
    }
}

impl Drop for AcpProcess {
    fn drop(&mut self) {
        self.shutdown_sync();
    }
}

enum StdoutMsg {
    Line(u64, String),
    Eof(u64),
    Err(u64, String),
}

struct Actor {
    cwd: PathBuf,
    provider: ResolvedProvider,
    event_tx: mpsc::UnboundedSender<HarnessEvent>,
    stdout_tx: mpsc::UnboundedSender<StdoutMsg>,
    stderr_tx: mpsc::UnboundedSender<String>,

    state: ActorState,
    process: Option<AcpProcess>,
    conn_gen: u64,
    next_id: u64,
    pending: HashMap<u64, PendingRequest>,
    agent_name: String,
    offered_auth_methods: Vec<(String, Option<String>)>,
    session_id: Option<String>,
    /// `None` means the newly created session is unbound and ready to bind to the first post prompted.
    active_slug: Option<String>,
    session_primed: bool,
    tried_auth: bool,
    cancelling: bool,
    queued_prompt: Option<(String, PostContext)>,
    stderr_tail: Vec<String>,
}

impl Actor {
    fn new(
        cwd: PathBuf,
        provider: ResolvedProvider,
        event_tx: mpsc::UnboundedSender<HarnessEvent>,
        stdout_tx: mpsc::UnboundedSender<StdoutMsg>,
        stderr_tx: mpsc::UnboundedSender<String>,
    ) -> Self {
        let agent_name = provider.display_name.clone();
        Self {
            cwd,
            provider,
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
            cancelling: false,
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
            match req {
                PendingRequest::NewSession { pending_prompt }
                | PendingRequest::SetConfigOption { pending_prompt, .. }
                | PendingRequest::SetModel { pending_prompt, .. } => {
                    *pending_prompt = None;
                }
                _ => {}
            }
        }
    }

    async fn fail_and_cleanup(&mut self, message: String) {
        // Bump conn_gen first so any already-buffered stdout lines from the dead process are dropped.
        self.conn_gen = self.conn_gen.wrapping_add(1);
        if let Some(mut p) = self.process.take() {
            p.shutdown_async().await;
        }
        self.session_id = None;
        self.active_slug = None;
        self.pending.clear();
        self.queued_prompt = None;
        self.cancelling = false;
        self.state = ActorState::Failed;
        let _ = self
            .event_tx
            .send(HarnessEvent::TurnComplete { stop_reason: None });
        let _ = self
            .event_tx
            .send(HarnessEvent::Status(HarnessStatus::Error(message)));
    }

    async fn connect(&mut self, initial_prompt: Option<(String, PostContext)>) {
        if let Some(mut p) = self.process.take() {
            p.shutdown_async().await;
        }
        self.conn_gen = self.conn_gen.wrapping_add(1);
        let conn_gen = self.conn_gen;
        self.pending.clear();
        self.session_id = None;
        self.active_slug = None;
        self.session_primed = false;
        self.tried_auth = false;
        self.cancelling = false;
        self.offered_auth_methods.clear();
        self.queued_prompt = initial_prompt;
        self.stderr_tail.clear();

        self.state = ActorState::Initializing;
        let _ = self
            .event_tx
            .send(HarnessEvent::Status(HarnessStatus::Connecting));

        match spawn_acp_process(
            &self.cwd,
            &self.provider,
            conn_gen,
            self.stdout_tx.clone(),
            self.stderr_tx.clone(),
        ) {
            Ok(mut proc) => {
                let id = self.alloc_id();
                let req = build_initialize_request(id);
                if let Err(err) = proc.send_json(&req).await {
                    proc.shutdown_async().await;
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
            self.cancelling = true;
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
        self.cancelling = false;
        self.state = ActorState::CreatingSession;

        let id = self.alloc_id();
        let req = build_session_new_request(id, &self.cwd);
        if let Some(proc) = self.process.as_mut() {
            if let Err(err) = proc.send_json(&req).await {
                self.fail_and_cleanup(format!("Failed to start ACP session: {err}"))
                    .await;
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
            self.fail_and_cleanup("ACP session lost before prompt dispatch".to_string())
                .await;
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
                self.cancelling = false;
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
                    p.shutdown_async().await;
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
            HarnessCommand::SetAutoApprove(enabled) => {
                self.provider.auto_approve = enabled;
            }
            HarnessCommand::SendPrompt { text, context } => match self.state {
                ActorState::Disconnected | ActorState::Failed | ActorState::AuthRequired => {
                    self.connect(Some((text, context))).await;
                }
                ActorState::Initializing
                | ActorState::Authenticating
                | ActorState::CreatingSession => {
                    self.queued_prompt = Some((text, context));
                }
                ActorState::InTurn => {
                    let _ = self.event_tx.send(HarnessEvent::Error(
                        "An AI turn is already running. Wait for completion or press Ctrl+X to stop."
                            .to_string(),
                    ));
                }
                ActorState::Idle => {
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

        // 3) Response to our outgoing JSON-RPC request (supports numeric or stringified numeric IDs)
        let parsed_id = msg.get("id").and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
        });
        if let Some(id) = parsed_id
            && let Some(kind) = self.pending.remove(&id)
        {
            self.handle_response(kind, &msg).await;
        }
    }

    fn handle_notification(&self, method: &str, msg: &Value) {
        if method != "session/update" {
            return;
        }

        // Drop ALL updates while `session_id` is None (e.g. during ResetSession) or when sessionId does not match!
        let notif_sid = msg.pointer("/params/sessionId").and_then(|v| v.as_str());
        if self.session_id.is_none() || notif_sid != self.session_id.as_deref() {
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
            // Cancel any permission request arriving while no session is active, belonging to an old
            // session, or after the user requested cancel for the active turn!
            let req_sid = msg.pointer("/params/sessionId").and_then(|v| v.as_str());
            if self.session_id.is_none() || req_sid != self.session_id.as_deref() || self.cancelling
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

            if self.provider.auto_approve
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
                        self.fail_and_cleanup(message).await;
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
                    self.cancelling = false;
                    self.state = ActorState::Idle;
                    let _ = self.event_tx.send(HarnessEvent::Error(message));
                    let _ = self.event_tx.send(HarnessEvent::Status(HarnessStatus::Ready {
                        agent_name: self.agent_name.clone(),
                    }));
                    let _ = self
                        .event_tx
                        .send(HarnessEvent::TurnComplete { stop_reason: None });
                }
                PendingRequest::SetConfigOption {
                    session_id,
                    model,
                    pending_prompt,
                } => {
                    if self.session_id.as_deref() != Some(session_id.as_str()) {
                        return;
                    }
                    // Fall back to pre-v1 `session/set_model` on any error from `set_config_option`
                    // (e.g. -32601 unsupported method or -32602 missing config option).
                    let id = self.alloc_id();
                    let req = build_session_set_model_request(id, &session_id, &model);
                    if let Some(proc) = self.process.as_mut()
                        && proc.send_json(&req).await.is_ok()
                    {
                        self.pending.insert(
                            id,
                            PendingRequest::SetModel {
                                session_id,
                                model,
                                prior_error: if code == -32601 { None } else { Some(message) },
                                pending_prompt,
                            },
                        );
                        return;
                    }
                    let _ = self.event_tx.send(HarnessEvent::Error(format!(
                        "Model override '{model}' was not applied by {}: {message}",
                        self.agent_name
                    )));
                    self.finish_session_ready(pending_prompt).await;
                }
                PendingRequest::SetModel {
                    session_id,
                    model,
                    prior_error,
                    pending_prompt,
                } => {
                    if self.session_id.as_deref() != Some(session_id.as_str()) {
                        return;
                    }
                    let reason = if code == -32601 {
                        prior_error.unwrap_or(message)
                    } else {
                        message
                    };
                    let _ = self.event_tx.send(HarnessEvent::Error(format!(
                        "Model override '{model}' was not applied by {}: {reason}",
                        self.agent_name
                    )));
                    self.finish_session_ready(pending_prompt).await;
                }
                PendingRequest::Initialize => {
                    self.fail_and_cleanup(format!("ACP initialize failed: {message}"))
                        .await;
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
                    self.fail_and_cleanup(format!(
                        "Unsupported ACP protocolVersion {ver} (galley supports v1)"
                    ))
                    .await;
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
                            .filter_map(|m| {
                                let id = m.get("id")?.as_str()?.to_string();
                                let desc = m
                                    .get("description")
                                    .and_then(|v| v.as_str())
                                    .map(String::from);
                                Some((id, desc))
                            })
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
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| s.to_string());

                // Never spin in a loop if an agent returns a response without a valid `sessionId`
                let Some(sid) = sid else {
                    self.fail_and_cleanup(
                        "ACP agent returned `session/new` without a valid sessionId".to_string(),
                    )
                    .await;
                    return;
                };

                self.session_id = Some(sid.clone());
                self.session_primed = false;

                if let Some(model) = self.provider.model.clone() {
                    let has_config_options = result
                        .get("configOptions")
                        .and_then(|v| v.as_array())
                        .is_some_and(|a| !a.is_empty());
                    let use_set_model_directly =
                        !has_config_options && result.get("models").is_some();

                    let id = self.alloc_id();
                    if use_set_model_directly {
                        let req = build_session_set_model_request(id, &sid, &model);
                        if let Some(proc) = self.process.as_mut()
                            && proc.send_json(&req).await.is_ok()
                        {
                            self.pending.insert(
                                id,
                                PendingRequest::SetModel {
                                    session_id: sid,
                                    model,
                                    prior_error: None,
                                    pending_prompt,
                                },
                            );
                            return;
                        }
                    } else {
                        let config_id = find_model_config_id(result);
                        let req = build_session_set_config_option_request(
                            id, &sid, &config_id, &model,
                        );
                        if let Some(proc) = self.process.as_mut()
                            && proc.send_json(&req).await.is_ok()
                        {
                            self.pending.insert(
                                id,
                                PendingRequest::SetConfigOption {
                                    session_id: sid,
                                    model,
                                    pending_prompt,
                                },
                            );
                            return;
                        }
                    }
                    let _ = self.event_tx.send(HarnessEvent::Error(format!(
                        "Failed to send model override '{model}' to {}",
                        self.agent_name
                    )));
                }

                self.finish_session_ready(pending_prompt).await;
            }
            PendingRequest::SetConfigOption {
                session_id,
                pending_prompt,
                ..
            }
            | PendingRequest::SetModel {
                session_id,
                pending_prompt,
                ..
            } => {
                if self.session_id.as_deref() != Some(session_id.as_str()) {
                    return;
                }
                self.finish_session_ready(pending_prompt).await;
            }
            PendingRequest::Prompt { session_id } => {
                if self.session_id.as_deref() != Some(session_id.as_str()) {
                    return;
                }
                let stop_reason = result
                    .get("stopReason")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                self.cancelling = false;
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

    async fn finish_session_ready(&mut self, pending_prompt: Option<(String, PostContext)>) {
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

    fn select_auth_method(&self) -> Option<String> {
        if let Some(pref) = &self.provider.auth_method
            && (self.offered_auth_methods.is_empty()
                || self.offered_auth_methods.iter().any(|(m, _)| m == pref))
        {
            return Some(pref.clone());
        }
        self.offered_auth_methods.first().map(|(id, _)| id.clone())
    }

    fn format_auth_hint(&self, server_message: &str) -> String {
        if let Some((_, Some(desc))) = self.offered_auth_methods.first()
            && !desc.trim().is_empty()
            && self.provider.command != "agy"
        {
            return format!("{server_message}\n{desc}, then press F5 to reconnect.");
        }
        let bin = &self.provider.command;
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

pub async fn run_acp_actor(
    cwd: PathBuf,
    provider: ResolvedProvider,
    mut cmd_rx: mpsc::UnboundedReceiver<HarnessCommand>,
    event_tx: mpsc::UnboundedSender<HarnessEvent>,
) {
    let (stdout_tx, mut stdout_rx) = mpsc::unbounded_channel::<StdoutMsg>();
    let (stderr_tx, mut stderr_rx) = mpsc::unbounded_channel::<String>();
    let mut actor = Actor::new(cwd, provider, event_tx, stdout_tx, stderr_tx);
    let mut watchdog = tokio::time::interval(Duration::from_millis(250));

    loop {
        tokio::select! {
            _ = watchdog.tick() => {
                // Detect agent crash even if a grandchild process inherited and holds stdout open
                if let Some(proc) = actor.process.as_mut()
                    && let Ok(Some(exit_status)) = proc.child.try_wait()
                {
                    let detail = if actor.stderr_tail.is_empty() {
                        format!("ACP process exited ({exit_status})")
                    } else {
                        format!(
                            "ACP exited ({exit_status}): {}",
                            actor.stderr_tail.last().cloned().unwrap_or_default()
                        )
                    };
                    actor.fail_and_cleanup(detail).await;
                }
            }

            Some(err_line) = stderr_rx.recv() => {
                if actor.stderr_tail.len() >= 20 {
                    actor.stderr_tail.remove(0);
                }
                actor.stderr_tail.push(err_line);
            }

            maybe_cmd = cmd_rx.recv() => {
                let Some(cmd) = maybe_cmd else {
                    if let Some(mut p) = actor.process.take() {
                        p.shutdown_async().await;
                    }
                    break;
                };
                if !actor.handle_command(cmd).await {
                    break;
                }
            }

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
                        let detail = if actor.stderr_tail.is_empty() {
                            "ACP process exited unexpectedly".to_string()
                        } else {
                            format!(
                                "ACP exited: {}",
                                actor.stderr_tail.last().cloned().unwrap_or_default()
                            )
                        };
                        actor.fail_and_cleanup(detail).await;
                    }
                    StdoutMsg::Err(conn_gen, err) => {
                        if conn_gen != actor.conn_gen {
                            continue;
                        }
                        actor.fail_and_cleanup(format!("ACP stdout read error: {err}")).await;
                    }
                }
            }
        }
    }
}

fn spawn_acp_process(
    cwd: &Path,
    provider: &ResolvedProvider,
    conn_gen: u64,
    stdout_tx: mpsc::UnboundedSender<StdoutMsg>,
    stderr_tx: mpsc::UnboundedSender<String>,
) -> Result<AcpProcess> {
    let program = &provider.command;
    let args = &provider.args;
    let mut cmd = Command::new(program);
    cmd.args(args)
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

    let pgid = child.id();
    let stdin = child.stdin.take().context("ACP child missing stdin")?;
    let stdout = child.stdout.take().context("ACP child missing stdout")?;

    // Dedicated cancel-safe stdout line reader with safety cap
    tokio::spawn(async move {
        let mut reader = BufReader::new(stdout);
        let mut buf = Vec::with_capacity(4096);
        loop {
            buf.clear();
            match read_capped_line(&mut reader, &mut buf, MAX_HARNESS_STDOUT_LINE).await {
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
                match read_capped_line(&mut reader, &mut buf, MAX_HARNESS_STDERR_LINE).await {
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
        pgid,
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

fn find_model_config_id(session_new_result: &Value) -> String {
    if let Some(opts) = session_new_result
        .get("configOptions")
        .and_then(|v| v.as_array())
    {
        for opt in opts {
            let is_model_cat = opt
                .get("category")
                .and_then(|v| v.as_str())
                .is_some_and(|c| c == "model");
            let id = opt.get("id").and_then(|v| v.as_str());
            if is_model_cat && let Some(id) = id {
                return id.to_string();
            }
        }
        for opt in opts {
            if let Some(id) = opt.get("id").and_then(|v| v.as_str())
                && id.eq_ignore_ascii_case("model")
            {
                return id.to_string();
            }
        }
    }
    "model".to_string()
}

fn build_session_set_config_option_request(
    id: u64,
    session_id: &str,
    config_id: &str,
    value: &str,
) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "session/set_config_option",
        "params": {
            "sessionId": session_id,
            "configId": config_id,
            "value": value
        }
    })
}

fn build_session_set_model_request(id: u64, session_id: &str, model_id: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "session/set_model",
        "params": {
            "sessionId": session_id,
            "modelId": model_id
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

pub fn pick_allow_option(options: &[PermissionOption], always: bool) -> Option<String> {
    let target_kind = if always { "allow_always" } else { "allow_once" };
    if let Some(exact) = options.iter().find(|o| o.kind == target_kind) {
        return Some(exact.option_id.clone());
    }
    // Never pick a reject option, and never downgrade `always` silently if not offered
    if !always
        && let Some(any_allow) = options.iter().find(|o| o.kind.starts_with("allow"))
    {
        return Some(any_allow.option_id.clone());
    }
    // Fallback by option_id only when `kind` is empty/unknown and explicitly not a disallow/reject/deny option
    options
        .iter()
        .find(|o| {
            if !o.kind.is_empty() && !o.kind.starts_with("allow") {
                return false;
            }
            let lower = o.option_id.to_lowercase();
            if lower.contains("disallow")
                || lower.contains("disapprove")
                || lower.contains("deny")
                || lower.contains("reject")
                || lower.contains("cancel")
                || lower.contains("refuse")
                || lower.contains("decline")
            {
                return false;
            }
            if always {
                lower.contains("always")
            } else {
                lower.contains("allow") || lower.contains("proceed") || lower.contains("approve")
            }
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
                if !o.kind.is_empty() && !o.kind.starts_with("reject") {
                    return false;
                }
                let lower = o.option_id.to_lowercase();
                lower.contains("reject")
                    || lower.contains("deny")
                    || lower.contains("disallow")
                    || lower.contains("disapprove")
                    || lower.contains("cancel")
                    || lower.contains("refuse")
                    || lower.contains("decline")
            })
        })
        .map(|o| o.option_id.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AiConfig;
    use crate::harness::HarnessHandle;

    fn spawn_mock_acp(
        ai_cfg: AiConfig,
    ) -> (HarnessHandle, mpsc::UnboundedReceiver<(u64, HarnessEvent)>) {
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        let handle = HarnessHandle::spawn(PathBuf::from("/tmp"), ai_cfg.active_provider(), 1, ev_tx);
        (handle, ev_rx)
    }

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
                option_id: "disallow".into(),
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
        assert_eq!(pick_reject_option(&opts).as_deref(), Some("disallow"));

        // Must NEVER pick "disallow" or "disapprove" even if kind is empty
        let disallow_only = vec![PermissionOption {
            option_id: "disallow".into(),
            name: "Disallow".into(),
            kind: "".into(),
        }];
        assert_eq!(pick_allow_option(&disallow_only, false), None);

        let disapprove_then_approve = vec![
            PermissionOption {
                option_id: "disapprove".into(),
                name: "Disapprove".into(),
                kind: "".into(),
            },
            PermissionOption {
                option_id: "approve".into(),
                name: "Approve".into(),
                kind: "".into(),
            },
        ];
        assert_eq!(
            pick_allow_option(&disapprove_then_approve, false).as_deref(),
            Some("approve")
        );
        assert_eq!(
            pick_reject_option(&disapprove_then_approve).as_deref(),
            Some("disapprove")
        );

        // pick_reject_option must NEVER pick an option whose kind starts with "allow"
        let allow_with_cancel_id = vec![PermissionOption {
            option_id: "allow_cancel_job".into(),
            name: "Allow cancelling job".into(),
            kind: "allow_once".into(),
        }];
        assert_eq!(pick_reject_option(&allow_with_cancel_id), None);
    }

    #[tokio::test]
    async fn missing_session_id_fails_instead_of_looping() {
        let script = r#"
import json, sys
for line in sys.stdin:
    msg = json.loads(line)
    if msg.get("method") == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"protocolVersion":1}}), flush=True)
    elif msg.get("method") == "session/new":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{}}), flush=True)
"#;
        let ai_cfg = AiConfig {
            harness: "mock".into(),
            command: Some("python3".into()),
            args: Some(vec!["-u".into(), "-c".into(), script.into()]),
            ..Default::default()
        };
        let (handle, mut ev_rx) = spawn_mock_acp(ai_cfg);
        handle.send(HarnessCommand::Connect);

        let mut saw_error = false;
        while let Ok(Some((_, ev))) =
            tokio::time::timeout(Duration::from_secs(4), ev_rx.recv()).await
        {
            if matches!(ev, HarnessEvent::Status(HarnessStatus::Error(_))) {
                saw_error = true;
                break;
            }
        }
        handle.send(HarnessCommand::Shutdown);
        assert!(saw_error, "Missing sessionId must transition to Error cleanly");
    }

    #[tokio::test]
    async fn stale_session_traffic_during_reset_is_dropped_and_cancelled() {
        let script = r#"
import json, sys, time
session_count = 0
for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"protocolVersion":1}}), flush=True)
    elif m == "session/new":
        session_count += 1
        if session_count == 1:
            print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"sessionId":"s1"}}), flush=True)
        else:
            # Before replying with s2, emit stale s1 chunk + permission request while session_id is None!
            print(json.dumps({
                "jsonrpc":"2.0",
                "method":"session/update",
                "params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"LEAKED"}}}
            }), flush=True)
            print(json.dumps({
                "jsonrpc":"2.0",
                "id":777,
                "method":"session/request_permission",
                "params":{"sessionId":"s1","toolCall":{"title":"Stale edit","kind":"edit"},"options":[{"optionId":"a1","name":"Allow","kind":"allow_once"}]}
            }), flush=True)
            # Galley must cancel the stale permission immediately
            resp = json.loads(sys.stdin.readline())
            assert resp["id"] == 777
            assert resp["result"]["outcome"]["outcome"] == "cancelled"
            print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"sessionId":"s2"}}), flush=True)
"#;
        let ai_cfg = AiConfig {
            harness: "mock".into(),
            command: Some("python3".into()),
            args: Some(vec!["-u".into(), "-c".into(), script.into()]),
            auto_approve: true, // even with auto_approve, stale s1 permission MUST be cancelled!
            ..Default::default()
        };
        let (handle, mut ev_rx) = spawn_mock_acp(ai_cfg);
        handle.send(HarnessCommand::Connect);

        // Wait for initial Ready (s1)
        while let Ok(Some((_, ev))) =
            tokio::time::timeout(Duration::from_secs(4), ev_rx.recv()).await
        {
            if matches!(ev, HarnessEvent::Status(HarnessStatus::Ready { .. })) {
                break;
            }
        }

        // Trigger ResetSession; wait for Ready (s2) and assert zero leaks
        handle.send(HarnessCommand::ResetSession);
        let mut saw_ready_2 = false;
        let mut leaked_text = false;
        let mut leaked_perm = false;
        while let Ok(Some((_, ev))) =
            tokio::time::timeout(Duration::from_secs(4), ev_rx.recv()).await
        {
            match ev {
                HarnessEvent::AssistantChunk(_) => leaked_text = true,
                HarnessEvent::PermissionRequest { .. } => leaked_perm = true,
                HarnessEvent::Status(HarnessStatus::Ready { .. }) => {
                    saw_ready_2 = true;
                    break;
                }
                _ => {}
            }
        }
        handle.send(HarnessCommand::Shutdown);
        assert!(saw_ready_2, "ResetSession should complete cleanly to s2");
        assert!(!leaked_text, "Stale s1 text leaked during ResetSession");
        assert!(!leaked_perm, "Stale s1 permission leaked during ResetSession");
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
            ..Default::default()
        };

        let (handle, mut ev_rx) = spawn_mock_acp(ai_cfg);
        handle.send(HarnessCommand::Connect);

        let mut ready = false;
        while let Ok(Some((_, ev))) =
            tokio::time::timeout(Duration::from_secs(5), ev_rx.recv()).await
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
        while let Ok(Some((_, ev))) =
            tokio::time::timeout(Duration::from_secs(5), ev_rx.recv()).await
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

    #[tokio::test]
    async fn acp_applies_model_override_via_set_config_option() {
        let script = r#"
import json, sys

applied_model = None
for raw in sys.stdin:
    msg = json.loads(raw)
    mid = msg.get("id")
    method = msg.get("method")
    if method == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"protocolVersion":1,"agentInfo":{"name":"MockOpenCode"}}}), flush=True)
    elif method == "session/new":
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"sessionId":"s1","configOptions":[{"id":"model","category":"model","type":"select","currentValue":"default"}]}}), flush=True)
    elif method == "session/set_config_option":
        params = msg["params"]
        assert params["sessionId"] == "s1"
        assert params["configId"] == "model"
        applied_model = params["value"]
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"configOptions":[{"id":"model","currentValue":applied_model}]}}), flush=True)
    elif method == "session/prompt":
        print(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":f"model={applied_model}"}}}}), flush=True)
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"stopReason":"end_turn"}}), flush=True)
"#;
        let ai_cfg = AiConfig {
            harness: "mock-acp".to_string(),
            model: Some("openai/gpt-6-astra".to_string()),
            command: Some("python3".to_string()),
            args: Some(vec!["-u".to_string(), "-c".to_string(), script.to_string()]),
            ..Default::default()
        };

        let (handle, mut ev_rx) = spawn_mock_acp(ai_cfg);
        handle.send(HarnessCommand::SendPrompt {
            text: "Hi".to_string(),
            context: PostContext {
                slug: "demo".to_string(),
                path: PathBuf::from("/tmp/demo.md"),
                frontmatter_schema: "title: string".to_string(),
                custom_instructions: None,
            },
        });

        let mut text = String::new();
        while let Ok(Some((_, ev))) =
            tokio::time::timeout(Duration::from_secs(5), ev_rx.recv()).await
        {
            match ev {
                HarnessEvent::AssistantChunk(c) => text.push_str(&c),
                HarnessEvent::TurnComplete { .. } => break,
                _ => {}
            }
        }
        handle.send(HarnessCommand::Shutdown);
        assert_eq!(text, "model=openai/gpt-6-astra");
    }

    #[tokio::test]
    async fn acp_live_toggle_auto_approve_takes_effect_without_restarting_session() {
        let script = r#"
import json, sys

session_count = 0
turn = 0
for raw in sys.stdin:
    msg = json.loads(raw)
    mid = msg.get("id")
    method = msg.get("method")
    if method == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"protocolVersion":1,"agentInfo":{"name":"MockAgy"}}}), flush=True)
    elif method == "session/new":
        session_count += 1
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"sessionId":f"s{session_count}"}}), flush=True)
    elif method == "session/prompt":
        assert session_count == 1, f"session restarted unexpectedly: {session_count}"
        turn += 1
        sid = msg["params"]["sessionId"]
        perm_id = 100 + turn
        print(json.dumps({
            "jsonrpc":"2.0",
            "id":perm_id,
            "method":"session/request_permission",
            "params":{
                "sessionId":sid,
                "toolCall":{"title":f"Edit turn {turn}","kind":"edit"},
                "options":[
                    {"optionId":"allow_once_id","name":"Allow","kind":"allow_once"},
                    {"optionId":"reject_once_id","name":"Reject","kind":"reject_once"}
                ]
            }
        }), flush=True)
        resp = json.loads(sys.stdin.readline())
        assert resp["id"] == perm_id
        assert resp["result"]["outcome"]["optionId"] == "allow_once_id"
        print(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":sid,"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":f"turn{turn}-ok"}}}}), flush=True)
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"stopReason":"end_turn"}}), flush=True)
"#;
        let ai_cfg = AiConfig {
            harness: "mock-acp".to_string(),
            command: Some("python3".to_string()),
            args: Some(vec!["-u".to_string(), "-c".to_string(), script.to_string()]),
            auto_approve: false,
            ..Default::default()
        };

        let (handle, mut ev_rx) = spawn_mock_acp(ai_cfg);
        handle.send(HarnessCommand::Connect);
        while let Ok(Some((_, ev))) =
            tokio::time::timeout(Duration::from_secs(4), ev_rx.recv()).await
        {
            if matches!(ev, HarnessEvent::Status(HarnessStatus::Ready { .. })) {
                break;
            }
        }

        let ctx = PostContext {
            slug: "demo".to_string(),
            path: PathBuf::from("/tmp/demo.md"),
            frontmatter_schema: "title: string".to_string(),
            custom_instructions: None,
        };

        // Turn 1: auto_approve starts false -> must surface PermissionRequest; turn auto_approve ON mid-flight
        handle.send(HarnessCommand::SendPrompt {
            text: "First".to_string(),
            context: ctx.clone(),
        });
        let mut saw_perm_t1 = false;
        while let Ok(Some((_, ev))) =
            tokio::time::timeout(Duration::from_secs(4), ev_rx.recv()).await
        {
            match ev {
                HarnessEvent::PermissionRequest {
                    request_id,
                    options,
                    ..
                } => {
                    saw_perm_t1 = true;
                    handle.send(HarnessCommand::SetAutoApprove(true));
                    let chosen = pick_allow_option(&options, false);
                    handle.send(HarnessCommand::RespondPermission {
                        request_id,
                        option_id: chosen,
                    });
                }
                HarnessEvent::TurnComplete { .. } => break,
                _ => {}
            }
        }
        assert!(saw_perm_t1);

        // Turn 2: auto_approve is now true -> must auto-approve silently with zero PermissionRequest events
        handle.send(HarnessCommand::SendPrompt {
            text: "Second".to_string(),
            context: ctx.clone(),
        });
        let mut saw_perm_t2 = false;
        let mut t2_text = String::new();
        while let Ok(Some((_, ev))) =
            tokio::time::timeout(Duration::from_secs(4), ev_rx.recv()).await
        {
            match ev {
                HarnessEvent::PermissionRequest { .. } => saw_perm_t2 = true,
                HarnessEvent::AssistantChunk(c) => t2_text.push_str(&c),
                HarnessEvent::TurnComplete { .. } => break,
                _ => {}
            }
        }
        assert!(!saw_perm_t2, "Turn 2 should auto-approve silently");
        assert_eq!(t2_text, "turn2-ok");

        // Turn 3: toggle auto_approve back OFF -> must surface PermissionRequest again on the same session
        handle.send(HarnessCommand::SetAutoApprove(false));
        handle.send(HarnessCommand::SendPrompt {
            text: "Third".to_string(),
            context: ctx,
        });
        let mut saw_perm_t3 = false;
        while let Ok(Some((_, ev))) =
            tokio::time::timeout(Duration::from_secs(4), ev_rx.recv()).await
        {
            match ev {
                HarnessEvent::PermissionRequest {
                    request_id,
                    options,
                    ..
                } => {
                    saw_perm_t3 = true;
                    let chosen = pick_allow_option(&options, false);
                    handle.send(HarnessCommand::RespondPermission {
                        request_id,
                        option_id: chosen,
                    });
                }
                HarnessEvent::TurnComplete { .. } => break,
                _ => {}
            }
        }
        handle.send(HarnessCommand::Shutdown);
        assert!(saw_perm_t3, "Turn 3 should ask permission again after toggling off");
    }

    #[tokio::test]
    async fn acp_cancels_permission_request_after_stop_even_in_auto_mode() {
        let script = r#"
import json, sys

for raw in sys.stdin:
    msg = json.loads(raw)
    mid = msg.get("id")
    method = msg.get("method")
    if method == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"protocolVersion":1,"agentInfo":{"name":"MockAgy"}}}), flush=True)
    elif method == "session/new":
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"sessionId":"s1"}}), flush=True)
    elif method == "session/prompt":
        prompt_id = mid
        # Emit a chunk so client knows turn is active, then wait for session/cancel
        print(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"working"}}}}), flush=True)
        cancel_msg = json.loads(sys.stdin.readline())
        assert cancel_msg.get("method") == "session/cancel"
        # Now send a late permission request during cancellation -> MUST be cancelled, NOT selected!
        print(json.dumps({
            "jsonrpc":"2.0",
            "id":555,
            "method":"session/request_permission",
            "params":{
                "sessionId":"s1",
                "toolCall":{"title":"Late shell cmd","kind":"execute"},
                "options":[{"optionId":"ok","name":"Allow","kind":"allow_once"}]
            }
        }), flush=True)
        resp = json.loads(sys.stdin.readline())
        assert resp["id"] == 555
        assert resp["result"]["outcome"]["outcome"] == "cancelled", f"expected cancelled, got {resp}"
        print(json.dumps({"jsonrpc":"2.0","id":prompt_id,"result":{"stopReason":"cancelled"}}), flush=True)
"#;
        let ai_cfg = AiConfig {
            harness: "mock-acp".to_string(),
            command: Some("python3".to_string()),
            args: Some(vec!["-u".to_string(), "-c".to_string(), script.to_string()]),
            auto_approve: true,
            ..Default::default()
        };

        let (handle, mut ev_rx) = spawn_mock_acp(ai_cfg);
        handle.send(HarnessCommand::Connect);
        while let Ok(Some((_, ev))) =
            tokio::time::timeout(Duration::from_secs(4), ev_rx.recv()).await
        {
            if matches!(ev, HarnessEvent::Status(HarnessStatus::Ready { .. })) {
                break;
            }
        }

        handle.send(HarnessCommand::SendPrompt {
            text: "Run something".to_string(),
            context: PostContext {
                slug: "demo".to_string(),
                path: PathBuf::from("/tmp/demo.md"),
                frontmatter_schema: "title: string".to_string(),
                custom_instructions: None,
            },
        });

        let mut cancelled_cleanly = false;
        while let Ok(Some((_, ev))) =
            tokio::time::timeout(Duration::from_secs(4), ev_rx.recv()).await
        {
            match ev {
                HarnessEvent::AssistantChunk(_) => {
                    handle.send(HarnessCommand::Cancel);
                }
                HarnessEvent::TurnComplete { stop_reason } => {
                    assert_eq!(stop_reason.as_deref(), Some("cancelled"));
                    cancelled_cleanly = true;
                    break;
                }
                _ => {}
            }
        }
        handle.send(HarnessCommand::Shutdown);
        assert!(cancelled_cleanly);
    }
}
