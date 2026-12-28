use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::process::{ChildStdin, Command};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};

use super::process::{
    ProcessGroup, StreamMsg, push_stderr_line, spawn_stderr_reader, spawn_stdout_reader,
};
use super::{
    EventSender, HarnessCommand, HarnessEvent, HarnessStatus, PermissionOption, PostContext,
    array_items, build_contextual_prompt,
};
use crate::config::ResolvedProvider;

const KILL_GRACE: Duration = Duration::from_millis(80);
/// JSON-RPC "method not found".
const METHOD_NOT_FOUND: i64 = -32601;

/// A user prompt and the post it is about, held until a session can take it.
type QueuedPrompt = (String, PostContext);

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

#[derive(Debug)]
enum PendingRequest {
    Initialize,
    Authenticate,
    NewSession {
        pending_prompt: Option<QueuedPrompt>,
    },
    SetConfigOption {
        session_id: String,
        model: String,
        pending_prompt: Option<QueuedPrompt>,
    },
    SetModel {
        session_id: String,
        model: String,
        prior_error: Option<String>,
        pending_prompt: Option<QueuedPrompt>,
    },
    Prompt {
        session_id: String,
    },
}

impl PendingRequest {
    /// The session this request was made for, if it already existed.
    fn session_id(&self) -> Option<&str> {
        match self {
            Self::SetConfigOption { session_id, .. }
            | Self::SetModel { session_id, .. }
            | Self::Prompt { session_id } => Some(session_id),
            Self::Initialize | Self::Authenticate | Self::NewSession { .. } => None,
        }
    }
}

struct AcpProcess {
    group: ProcessGroup,
    stdin: ChildStdin,
}

impl AcpProcess {
    async fn send_json(&mut self, value: &Value) -> Result<()> {
        let mut line = serde_json::to_vec(value)?;
        line.push(b'\n');
        self.stdin.write_all(&line).await?;
        self.stdin.flush().await?;
        Ok(())
    }
}

struct Actor {
    cwd: PathBuf,
    provider: ResolvedProvider,
    events: EventSender,
    stdout_tx: UnboundedSender<(u64, StreamMsg)>,
    stderr_tx: UnboundedSender<(u64, String)>,

    state: ActorState,
    process: Option<AcpProcess>,
    conn_gen: u64,
    next_id: u64,
    pending: HashMap<u64, PendingRequest>,
    offered_auth_methods: Vec<(String, Option<String>)>,
    session_id: Option<String>,
    /// `None` means the newly created session is unbound and ready to bind to the first post prompted.
    active_path: Option<PathBuf>,
    session_primed: bool,
    tried_auth: bool,
    /// Set from a cancel request until its turn ends; late permission requests are then refused.
    cancelling: bool,
    queued_prompt: Option<QueuedPrompt>,
    stderr_tail: Vec<String>,
}

impl Actor {
    fn new(
        cwd: PathBuf,
        provider: ResolvedProvider,
        events: EventSender,
        stdout_tx: UnboundedSender<(u64, StreamMsg)>,
        stderr_tx: UnboundedSender<(u64, String)>,
    ) -> Self {
        Self {
            cwd,
            provider,
            events,
            stdout_tx,
            stderr_tx,
            state: ActorState::Disconnected,
            process: None,
            conn_gen: 0,
            next_id: 1,
            pending: HashMap::new(),
            offered_auth_methods: Vec::new(),
            session_id: None,
            active_path: None,
            session_primed: false,
            tried_auth: false,
            cancelling: false,
            queued_prompt: None,
            stderr_tail: Vec::new(),
        }
    }

    /// Send a message to the agent. Does nothing while no agent is running.
    async fn send(&mut self, msg: &Value) -> Result<()> {
        match self.process.as_mut() {
            Some(proc) => proc.send_json(msg).await,
            None => Ok(()),
        }
    }

    /// Send a JSON-RPC request, returning its ID, or `None` while no agent is running.
    async fn send_request(&mut self, method: &str, params: Value) -> Result<Option<u64>> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        }))
        .await?;
        Ok(self.process.is_some().then_some(id))
    }

    async fn send_set_model(&mut self, session_id: &str, model: &str) -> Result<Option<u64>> {
        let params = json!({ "sessionId": session_id, "modelId": model });
        self.send_request("session/set_model", params).await
    }

    async fn stop_process(&mut self) {
        if let Some(mut proc) = self.process.take() {
            proc.group.kill(KILL_GRACE).await;
        }
    }

    fn is_current_session(&self, session_id: Option<&str>) -> bool {
        session_id.is_some() && session_id == self.session_id.as_deref()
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
        self.stop_process().await;
        self.session_id = None;
        self.active_path = None;
        self.pending.clear();
        self.queued_prompt = None;
        self.cancelling = false;
        self.state = ActorState::Failed;
        self.events.turn_complete(None);
        self.events.status(HarnessStatus::Error(message));
    }

    async fn connect(&mut self, initial_prompt: Option<QueuedPrompt>) {
        self.stop_process().await;
        self.conn_gen = self.conn_gen.wrapping_add(1);
        self.pending.clear();
        self.session_id = None;
        self.active_path = None;
        self.session_primed = false;
        self.tried_auth = false;
        self.cancelling = false;
        self.offered_auth_methods.clear();
        self.queued_prompt = initial_prompt;
        self.stderr_tail.clear();

        self.state = ActorState::Initializing;
        self.events.status(HarnessStatus::Connecting);

        if let Err(message) = self.spawn_and_initialize().await {
            self.stop_process().await;
            self.state = ActorState::Failed;
            self.queued_prompt = None;
            self.events.status(HarnessStatus::Error(message));
        }
    }

    async fn spawn_and_initialize(&mut self) -> Result<(), String> {
        let proc = spawn_acp_process(
            &self.cwd,
            &self.provider,
            self.conn_gen,
            self.stdout_tx.clone(),
            self.stderr_tx.clone(),
        )
        .map_err(|err| err.to_string())?;
        self.process = Some(proc);

        let params = json!({
            "protocolVersion": 1,
            "clientCapabilities": {},
            "clientInfo": {
                "name": "galley",
                "version": env!("CARGO_PKG_VERSION")
            }
        });
        let id = self
            .send_request("initialize", params)
            .await
            .map_err(|err| format!("Failed to send initialize: {err}"))?;
        if let Some(id) = id {
            self.pending.insert(id, PendingRequest::Initialize);
        }
        Ok(())
    }

    async fn send_cancel_if_in_turn(&mut self) {
        if self.state == ActorState::InTurn
            && let Some(sid) = &self.session_id
        {
            self.cancelling = true;
            let notif = json!({
                "jsonrpc": "2.0",
                "method": "session/cancel",
                "params": { "sessionId": sid }
            });
            let _ = self.send(&notif).await;
        }
    }

    async fn start_new_session(&mut self, pending_prompt: Option<QueuedPrompt>) {
        self.session_id = None;
        self.active_path = None;
        self.session_primed = false;
        self.cancelling = false;
        self.state = ActorState::CreatingSession;

        let params = json!({ "cwd": self.cwd.to_string_lossy(), "mcpServers": [] });
        match self.send_request("session/new", params).await {
            Ok(Some(id)) => {
                if pending_prompt.is_some() {
                    self.events.status(HarnessStatus::Thinking);
                }
                self.pending
                    .insert(id, PendingRequest::NewSession { pending_prompt });
            }
            Ok(None) => {}
            Err(err) => {
                self.fail_and_cleanup(format!("Failed to start ACP session: {err}"))
                    .await;
            }
        }
    }

    async fn dispatch_prompt_on_current_session(&mut self, text: String, ctx: PostContext) {
        let Some(session_id) = self.session_id.clone() else {
            self.fail_and_cleanup("ACP session lost before prompt dispatch".to_string())
                .await;
            return;
        };

        let full_text = if self.session_primed {
            text
        } else {
            self.session_primed = true;
            build_contextual_prompt(&text, &ctx)
        };
        self.active_path = Some(ctx.path);

        let params = json!({
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": full_text }]
        });
        match self.send_request("session/prompt", params).await {
            Ok(Some(id)) => {
                self.cancelling = false;
                self.state = ActorState::InTurn;
                self.pending
                    .insert(id, PendingRequest::Prompt { session_id });
                self.events.status(HarnessStatus::Thinking);
            }
            Ok(None) => {}
            Err(err) => {
                self.state = ActorState::Idle;
                self.events.error(format!("Failed to send prompt: {err}"));
                self.events.ready();
            }
        }
    }

    /// Returns `false` once the actor should stop.
    async fn handle_command(&mut self, cmd: HarnessCommand) -> bool {
        match cmd {
            HarnessCommand::Shutdown => {
                self.send_cancel_if_in_turn().await;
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
                let resp = build_permission_response(request_id, option_id);
                if let Err(err) = self.send(&resp).await {
                    self.events
                        .error(format!("Failed to send permission response: {err}"));
                }
            }
            HarnessCommand::SetAutoApprove(enabled) => self.provider.auto_approve = enabled,
            HarnessCommand::SendPrompt { text, context } => match self.state {
                ActorState::Disconnected | ActorState::Failed | ActorState::AuthRequired => {
                    self.connect(Some((text, context))).await;
                }
                ActorState::Initializing
                | ActorState::Authenticating
                | ActorState::CreatingSession => {
                    self.queued_prompt = Some((text, context));
                }
                ActorState::InTurn => self.events.error(
                    "An AI turn is already running. Wait for completion or press Ctrl+X to stop.",
                ),
                ActorState::Idle => {
                    let can_reuse = self.session_id.is_some()
                        && self
                            .active_path
                            .as_ref()
                            .is_none_or(|path| *path == context.path);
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

    async fn handle_message(&mut self, msg: &Value) {
        if let Some(method) = msg["method"].as_str() {
            match msg.get("id") {
                // 1) Server -> Client notification (method present, no id)
                None => self.handle_notification(method, msg),
                // 2) Server -> Client request (method + id)
                Some(id) => self.handle_server_request(method, id.clone(), msg).await,
            }
            return;
        }

        // 3) Response to our outgoing JSON-RPC request (supports numeric or stringified numeric IDs)
        let id = &msg["id"];
        let parsed_id = id
            .as_u64()
            .or_else(|| id.as_str().and_then(|s| s.parse().ok()));
        if let Some(id) = parsed_id
            && let Some(kind) = self.pending.remove(&id)
        {
            self.handle_response(kind, msg).await;
        }
    }

    fn handle_notification(&self, method: &str, msg: &Value) {
        let params = &msg["params"];
        // Drop ALL updates while `session_id` is None (e.g. during ResetSession) or when sessionId does not match!
        if method != "session/update" || !self.is_current_session(params["sessionId"].as_str()) {
            return;
        }

        let update = &params["update"];
        let kind = update["sessionUpdate"].as_str().unwrap_or("");
        match kind {
            "agent_message_chunk" => {
                if let Some(text) = update["content"]["text"].as_str() {
                    self.events.assistant_chunk(text);
                }
            }
            "agent_thought_chunk" => {
                if let Some(text) = update["content"]["text"].as_str() {
                    self.events.thought_chunk(text);
                }
            }
            "tool_call" | "tool_call_update" => {
                let mut title = update["title"].as_str().filter(|s| !s.is_empty());
                if title.is_none() && kind == "tool_call" {
                    title = update["kind"].as_str();
                }
                self.events.tool_call(
                    update["toolCallId"].as_str().unwrap_or("tool"),
                    title.map(String::from),
                    update["status"].as_str().unwrap_or("running"),
                );
            }
            _ => {}
        }
    }

    async fn handle_server_request(&mut self, method: &str, request_id: Value, msg: &Value) {
        if method != "session/request_permission" {
            let resp = json!({
                "jsonrpc": "2.0",
                "id": request_id,
                "error": {
                    "code": METHOD_NOT_FOUND,
                    "message": format!("Method not supported by galley: {method}")
                }
            });
            let _ = self.send(&resp).await;
            return;
        }

        let params = &msg["params"];
        // Cancel any permission request arriving while no session is active, belonging to an old
        // session, or after the user requested cancel for the active turn!
        if self.cancelling || !self.is_current_session(params["sessionId"].as_str()) {
            let _ = self
                .send(&build_permission_response(request_id, None))
                .await;
            return;
        }

        let options = parse_permission_options(&params["options"]);
        if self.provider.auto_approve
            && let Some(chosen) = pick_allow_option(&options, false)
        {
            let resp = build_permission_response(request_id, Some(chosen));
            let _ = self.send(&resp).await;
            return;
        }

        let tool_call = &params["toolCall"];
        self.events.send(HarnessEvent::PermissionRequest {
            request_id,
            title: tool_call["title"]
                .as_str()
                .unwrap_or("Tool action")
                .to_string(),
            kind: tool_call["kind"].as_str().unwrap_or("edit").to_string(),
            options,
        });
    }

    async fn handle_response(&mut self, kind: PendingRequest, msg: &Value) {
        // Ignore replies to requests made for a session that has since been replaced.
        if let Some(session_id) = kind.session_id()
            && !self.is_current_session(Some(session_id))
        {
            return;
        }
        if let Some(err) = msg.get("error") {
            let code = err["code"].as_i64().unwrap_or(0);
            let message = err["message"].as_str().unwrap_or("Unknown ACP error");
            self.handle_error_response(kind, code, message.to_string())
                .await;
        } else {
            self.handle_result(kind, &msg["result"]).await;
        }
    }

    async fn handle_error_response(&mut self, kind: PendingRequest, code: i64, message: String) {
        match kind {
            PendingRequest::NewSession { pending_prompt } => {
                let needs_auth = code == -32000 || message.to_lowercase().contains("auth");
                if !needs_auth {
                    self.fail_and_cleanup(message).await;
                    return;
                }
                if !self.tried_auth {
                    self.tried_auth = true;
                    if pending_prompt.is_some() {
                        self.queued_prompt = pending_prompt;
                    }
                    if let Some(method_id) = self.select_auth_method() {
                        self.state = ActorState::Authenticating;
                        let params = json!({ "methodId": method_id });
                        if let Ok(Some(id)) = self.send_request("authenticate", params).await {
                            self.pending.insert(id, PendingRequest::Authenticate);
                            return;
                        }
                    }
                }
                self.require_auth(&message);
            }
            PendingRequest::Authenticate => self.require_auth(&message),
            PendingRequest::Prompt { .. } => {
                self.cancelling = false;
                self.state = ActorState::Idle;
                self.events.error(message);
                self.events.ready();
                self.events.turn_complete(None);
            }
            PendingRequest::SetConfigOption {
                session_id,
                model,
                pending_prompt,
            } => {
                // Fall back to pre-v1 `session/set_model` on any error from `set_config_option`
                // (e.g. -32601 unsupported method or -32602 missing config option).
                if let Ok(Some(id)) = self.send_set_model(&session_id, &model).await {
                    let req = PendingRequest::SetModel {
                        session_id,
                        model,
                        prior_error: (code != METHOD_NOT_FOUND).then_some(message),
                        pending_prompt,
                    };
                    self.pending.insert(id, req);
                    return;
                }
                self.report_model_not_applied(&model, &message);
                self.finish_session_ready(pending_prompt).await;
            }
            PendingRequest::SetModel {
                model,
                prior_error,
                pending_prompt,
                ..
            } => {
                // An unsupported fallback says less than the error that led to it.
                let reason = prior_error
                    .filter(|_| code == METHOD_NOT_FOUND)
                    .unwrap_or(message);
                self.report_model_not_applied(&model, &reason);
                self.finish_session_ready(pending_prompt).await;
            }
            PendingRequest::Initialize => {
                self.fail_and_cleanup(format!("ACP initialize failed: {message}"))
                    .await;
            }
        }
    }

    async fn handle_result(&mut self, kind: PendingRequest, result: &Value) {
        match kind {
            PendingRequest::Initialize => {
                if let Some(ver) = result["protocolVersion"].as_u64()
                    && ver != 1
                {
                    self.fail_and_cleanup(format!(
                        "Unsupported ACP protocolVersion {ver} (galley supports v1)"
                    ))
                    .await;
                    return;
                }
                if let Some(name) = result["agentInfo"]["name"].as_str() {
                    self.events.agent_name = name.to_string();
                }
                self.offered_auth_methods = array_items(&result["authMethods"])
                    .filter_map(|method| {
                        let id = method["id"].as_str()?.to_string();
                        Some((id, method["description"].as_str().map(String::from)))
                    })
                    .collect();

                let queued = self.queued_prompt.take();
                self.start_new_session(queued).await;
            }
            PendingRequest::Authenticate => {
                let queued = self.queued_prompt.take();
                self.start_new_session(queued).await;
            }
            PendingRequest::NewSession { pending_prompt } => {
                self.handle_session_created(result, pending_prompt).await;
            }
            PendingRequest::SetConfigOption { pending_prompt, .. }
            | PendingRequest::SetModel { pending_prompt, .. } => {
                self.finish_session_ready(pending_prompt).await;
            }
            PendingRequest::Prompt { .. } => {
                self.cancelling = false;
                self.state = ActorState::Idle;
                self.events
                    .turn_complete(result["stopReason"].as_str().map(String::from));
                self.events.ready();
            }
        }
    }

    async fn handle_session_created(
        &mut self,
        result: &Value,
        pending_prompt: Option<QueuedPrompt>,
    ) {
        // Never spin in a loop if an agent returns a response without a valid `sessionId`
        let Some(session_id) = result["sessionId"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(String::from)
        else {
            self.fail_and_cleanup(
                "ACP agent returned `session/new` without a valid sessionId".to_string(),
            )
            .await;
            return;
        };

        self.session_id = Some(session_id.clone());
        self.session_primed = false;

        if let Some(model) = self.provider.model.clone() {
            let has_config_options = array_items(&result["configOptions"]).next().is_some();
            if !has_config_options && result.get("models").is_some() {
                if let Ok(Some(id)) = self.send_set_model(&session_id, &model).await {
                    let req = PendingRequest::SetModel {
                        session_id,
                        model,
                        prior_error: None,
                        pending_prompt,
                    };
                    self.pending.insert(id, req);
                    return;
                }
            } else {
                let params = json!({
                    "sessionId": session_id,
                    "configId": find_model_config_id(result),
                    "value": model
                });
                let sent = self.send_request("session/set_config_option", params).await;
                if let Ok(Some(id)) = sent {
                    let req = PendingRequest::SetConfigOption {
                        session_id,
                        model,
                        pending_prompt,
                    };
                    self.pending.insert(id, req);
                    return;
                }
            }
            self.events.error(format!(
                "Failed to send model override '{model}' to {}",
                self.events.agent_name
            ));
        }

        self.finish_session_ready(pending_prompt).await;
    }

    async fn finish_session_ready(&mut self, pending_prompt: Option<QueuedPrompt>) {
        self.state = ActorState::Idle;
        if let Some((text, ctx)) = pending_prompt.or_else(|| self.queued_prompt.take()) {
            self.dispatch_prompt_on_current_session(text, ctx).await;
        } else {
            self.events.ready();
        }
    }

    fn report_model_not_applied(&self, model: &str, reason: &str) {
        self.events.error(format!(
            "Model override '{model}' was not applied by {}: {reason}",
            self.events.agent_name
        ));
    }

    fn require_auth(&mut self, server_message: &str) {
        self.state = ActorState::AuthRequired;
        let hint = self.format_auth_hint(server_message);
        self.events.status(HarnessStatus::AuthRequired(hint));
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
        let bin = &self.provider.command;
        let step = match self.offered_auth_methods.first() {
            _ if bin == "agy" => "Run `agy acp --login` in your terminal",
            Some((_, Some(desc))) if !desc.trim().is_empty() => desc,
            _ => &format!("Authenticate `{bin}` in your terminal"),
        };
        format!("{server_message}\n{step}, then press F5 to reconnect.")
    }
}

pub(super) async fn run_acp_actor(
    cwd: PathBuf,
    provider: ResolvedProvider,
    mut cmd_rx: UnboundedReceiver<HarnessCommand>,
    events: EventSender,
) {
    let (stdout_tx, mut stdout_rx) = mpsc::unbounded_channel();
    let (stderr_tx, mut stderr_rx) = mpsc::unbounded_channel();
    let mut actor = Actor::new(cwd, provider, events, stdout_tx, stderr_tx);
    let mut watchdog = tokio::time::interval(Duration::from_millis(250));

    loop {
        tokio::select! {
            _ = watchdog.tick() => {
                // Detect agent crash even if a grandchild process inherited and holds stdout open
                if let Some(proc) = actor.process.as_mut()
                    && let Ok(Some(exit_status)) = proc.group.child.try_wait()
                {
                    let detail = match actor.stderr_tail.last() {
                        Some(line) => format!("ACP exited ({exit_status}): {line}"),
                        None => format!("ACP process exited ({exit_status})"),
                    };
                    actor.fail_and_cleanup(detail).await;
                }
            }

            // Not filtered by connection: the tail is only cleared when a new connection starts.
            Some((_, err_line)) = stderr_rx.recv() => {
                push_stderr_line(&mut actor.stderr_tail, err_line);
            }

            maybe_cmd = cmd_rx.recv() => {
                let Some(cmd) = maybe_cmd else {
                    break;
                };
                if !actor.handle_command(cmd).await {
                    break;
                }
            }

            Some((conn_gen, msg)) = stdout_rx.recv() => {
                if conn_gen != actor.conn_gen {
                    continue;
                }
                match msg {
                    StreamMsg::Event(msg) => actor.handle_message(&msg).await,
                    StreamMsg::Eof => {
                        let detail = match actor.stderr_tail.last() {
                            Some(line) => format!("ACP exited: {line}"),
                            None => "ACP process exited unexpectedly".to_string(),
                        };
                        actor.fail_and_cleanup(detail).await;
                    }
                    StreamMsg::Err(err) => {
                        actor.fail_and_cleanup(format!("ACP stdout read error: {err}")).await;
                    }
                }
            }
        }
    }
    actor.stop_process().await;
}

fn spawn_acp_process(
    cwd: &Path,
    provider: &ResolvedProvider,
    conn_gen: u64,
    stdout_tx: UnboundedSender<(u64, StreamMsg)>,
    stderr_tx: UnboundedSender<(u64, String)>,
) -> Result<AcpProcess> {
    let program = &provider.command;
    let mut cmd = Command::new(program);
    cmd.args(&provider.args);
    let mut group = ProcessGroup::spawn(&mut cmd, cwd).with_context(|| {
        format!(
            "Failed to spawn ACP harness '{program} {}' — is '{program}' installed and on your PATH?",
            provider.args.join(" ")
        )
    })?;

    let child = &mut group.child;
    let stdin = child.stdin.take().context("ACP child missing stdin")?;
    let stdout = child.stdout.take().context("ACP child missing stdout")?;
    spawn_stdout_reader(stdout, conn_gen, stdout_tx);
    if let Some(stderr) = child.stderr.take() {
        spawn_stderr_reader(stderr, conn_gen, stderr_tx);
    }

    Ok(AcpProcess { group, stdin })
}

fn parse_permission_options(options: &Value) -> Vec<PermissionOption> {
    array_items(options)
        .filter_map(|opt| {
            let option_id = opt["optionId"].as_str()?;
            Some(PermissionOption {
                option_id: option_id.to_string(),
                name: opt["name"].as_str().unwrap_or(option_id).to_string(),
                kind: opt["kind"].as_str().unwrap_or("").to_string(),
            })
        })
        .collect()
}

fn find_model_config_id(session_new_result: &Value) -> &str {
    let options = || {
        array_items(&session_new_result["configOptions"])
            .filter_map(|opt| Some((opt["id"].as_str()?, opt)))
    };
    options()
        .find(|(_, opt)| opt["category"] == "model")
        .or_else(|| options().find(|(id, _)| id.eq_ignore_ascii_case("model")))
        .map_or("model", |(id, _)| id)
}

fn build_permission_response(request_id: Value, option_id: Option<String>) -> Value {
    let outcome = match option_id {
        Some(opt) => json!({ "outcome": "selected", "optionId": opt }),
        None => json!({ "outcome": "cancelled" }),
    };
    json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "result": { "outcome": outcome }
    })
}

/// Whether an option's ID reads as a refusal, for agents that leave `kind` empty or unknown.
fn has_refusal_id(option: &PermissionOption) -> bool {
    let lower = option.option_id.to_lowercase();
    [
        "disallow",
        "disapprove",
        "deny",
        "reject",
        "cancel",
        "refuse",
        "decline",
    ]
    .iter()
    .any(|word| lower.contains(word))
}

pub fn pick_allow_option(options: &[PermissionOption], always: bool) -> Option<String> {
    let (target_kind, id_words): (&str, &[&str]) = if always {
        ("allow_always", &["always"])
    } else {
        ("allow_once", &["allow", "proceed", "approve"])
    };
    options
        .iter()
        .find(|o| o.kind == target_kind)
        // Never pick a reject option, and never downgrade `always` silently if not offered
        .or_else(|| {
            options
                .iter()
                .find(|o| !always && o.kind.starts_with("allow"))
        })
        // Fallback by option_id only when `kind` is empty/unknown and explicitly not a disallow/reject/deny option
        .or_else(|| {
            options.iter().find(|o| {
                let lower = o.option_id.to_lowercase();
                (o.kind.is_empty() || o.kind.starts_with("allow"))
                    && !has_refusal_id(o)
                    && id_words.iter().any(|word| lower.contains(word))
            })
        })
        .map(|o| o.option_id.clone())
}

pub fn pick_reject_option(options: &[PermissionOption]) -> Option<String> {
    options
        .iter()
        .find(|o| o.kind == "reject_once")
        .or_else(|| options.iter().find(|o| o.kind.starts_with("reject")))
        // Fallback by option_id only when `kind` is empty, so an "allow" option is never picked
        .or_else(|| {
            options
                .iter()
                .find(|o| o.kind.is_empty() && has_refusal_id(o))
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
