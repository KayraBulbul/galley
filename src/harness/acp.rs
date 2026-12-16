use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, BufWriter};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::mpsc;

use crate::config::AiConfig;
use crate::harness::{
    HarnessCommand, HarnessEvent, HarnessStatus, PermissionOption, PostContext,
};

#[derive(Debug, Clone)]
enum PendingRequest {
    Initialize,
    Authenticate,
    NewSession {
        pending_prompt: Option<(String, PostContext)>,
    },
    Prompt,
}

struct AcpProcess {
    child: Child,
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
        let _ = self.child.start_kill();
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

async fn run_acp_actor(
    cwd: PathBuf,
    ai_config: AiConfig,
    mut cmd_rx: mpsc::UnboundedReceiver<HarnessCommand>,
    event_tx: mpsc::UnboundedSender<HarnessEvent>,
) {
    let mut process: Option<AcpProcess> = None;
    let mut stdout_lines: Option<tokio::io::Lines<BufReader<ChildStdout>>> = None;
    let mut next_id: u64 = 1;
    let mut pending: HashMap<u64, PendingRequest> = HashMap::new();
    let mut agent_name = ai_config.harness.clone();
    let mut session_id: Option<String> = None;
    let mut active_slug: Option<String> = None;
    let mut session_primed = false;
    let mut tried_auth = false;
    let mut queued_prompt: Option<(String, PostContext)> = None;
    let mut stderr_tail: Vec<String> = Vec::new();
    let (stderr_tx, mut stderr_rx) = mpsc::unbounded_channel::<String>();

    loop {
        tokio::select! {
            Some(err_line) = stderr_rx.recv() => {
                if stderr_tail.len() >= 20 {
                    stderr_tail.remove(0);
                }
                stderr_tail.push(err_line);
            }

            maybe_cmd = cmd_rx.recv() => {
                let Some(cmd) = maybe_cmd else {
                    if let Some(mut p) = process.take() {
                        p.shutdown();
                    }
                    break;
                };

                match cmd {
                    HarnessCommand::Shutdown => {
                        if let Some(mut p) = process.take() {
                            p.shutdown();
                        }
                        break;
                    }
                    HarnessCommand::Connect => {
                        if let Some(mut p) = process.take() {
                            p.shutdown();
                        }
                        pending.clear();
                        session_id = None;
                        active_slug = None;
                        session_primed = false;
                        tried_auth = false;
                        queued_prompt = None;
                        stderr_tail.clear();

                        let _ = event_tx.send(HarnessEvent::Status(HarnessStatus::Connecting));
                        match spawn_acp_process(&cwd, &ai_config, stderr_tx.clone()) {
                            Ok((mut proc, lines)) => {
                                let id = alloc_id(&mut next_id);
                                let req = build_initialize_request(id);
                                if let Err(err) = proc.send_json(&req).await {
                                    let _ = event_tx.send(HarnessEvent::Status(
                                        HarnessStatus::Error(format!("Failed to initialize ACP: {err}"))
                                    ));
                                } else {
                                    pending.insert(id, PendingRequest::Initialize);
                                    process = Some(proc);
                                    stdout_lines = Some(lines);
                                }
                            }
                            Err(err) => {
                                let _ = event_tx.send(HarnessEvent::Status(
                                    HarnessStatus::Error(err.to_string())
                                ));
                            }
                        }
                    }
                    HarnessCommand::ResetSession => {
                        session_id = None;
                        active_slug = None;
                        session_primed = false;
                        if let Some(proc) = process.as_mut() {
                            let id = alloc_id(&mut next_id);
                            let req = build_session_new_request(id, &cwd);
                            if proc.send_json(&req).await.is_ok() {
                                pending.insert(id, PendingRequest::NewSession { pending_prompt: None });
                            }
                        }
                    }
                    HarnessCommand::Cancel => {
                        if let (Some(proc), Some(sid)) = (process.as_mut(), session_id.as_deref()) {
                            let notif = json!({
                                "jsonrpc": "2.0",
                                "method": "session/cancel",
                                "params": { "sessionId": sid }
                            });
                            let _ = proc.send_json(&notif).await;
                        }
                    }
                    HarnessCommand::RespondPermission { request_id, option_id } => {
                        if let Some(proc) = process.as_mut() {
                            let resp = build_permission_response(request_id, option_id);
                            if let Err(err) = proc.send_json(&resp).await {
                                let _ = event_tx.send(HarnessEvent::Error(format!(
                                    "Failed to send permission response: {err}"
                                )));
                            }
                        }
                    }
                    HarnessCommand::SendPrompt { text, context } => {
                        let need_new_session = session_id.is_none()
                            || active_slug.as_deref() != Some(context.slug.as_str());

                        if process.is_none() {
                            queued_prompt = Some((text, context));
                            let _ = event_tx.send(HarnessEvent::Status(HarnessStatus::Connecting));
                            match spawn_acp_process(&cwd, &ai_config, stderr_tx.clone()) {
                                Ok((mut proc, lines)) => {
                                    let id = alloc_id(&mut next_id);
                                    let req = build_initialize_request(id);
                                    if let Err(err) = proc.send_json(&req).await {
                                        let _ = event_tx.send(HarnessEvent::Status(
                                            HarnessStatus::Error(format!("Failed to initialize ACP: {err}"))
                                        ));
                                    } else {
                                        pending.insert(id, PendingRequest::Initialize);
                                        process = Some(proc);
                                        stdout_lines = Some(lines);
                                    }
                                }
                                Err(err) => {
                                    queued_prompt = None;
                                    let _ = event_tx.send(HarnessEvent::Status(
                                        HarnessStatus::Error(err.to_string())
                                    ));
                                }
                            }
                            continue;
                        }

                        if need_new_session {
                            session_id = None;
                            session_primed = false;
                            if let Some(proc) = process.as_mut() {
                                let id = alloc_id(&mut next_id);
                                let req = build_session_new_request(id, &cwd);
                                if let Err(err) = proc.send_json(&req).await {
                                    let _ = event_tx.send(HarnessEvent::Error(format!(
                                        "Failed to start ACP session: {err}"
                                    )));
                                } else {
                                    let _ = event_tx.send(HarnessEvent::Status(HarnessStatus::Thinking));
                                    pending.insert(
                                        id,
                                        PendingRequest::NewSession {
                                            pending_prompt: Some((text, context)),
                                        },
                                    );
                                }
                            }
                        } else if let (Some(proc), Some(sid)) = (process.as_mut(), session_id.as_deref()) {
                            let full_text = if !session_primed {
                                session_primed = true;
                                build_contextual_prompt(&text, &context)
                            } else {
                                text
                            };
                            let id = alloc_id(&mut next_id);
                            let req = build_session_prompt_request(id, sid, &full_text);
                            if let Err(err) = proc.send_json(&req).await {
                                let _ = event_tx.send(HarnessEvent::Error(format!(
                                    "Failed to send prompt: {err}"
                                )));
                            } else {
                                pending.insert(id, PendingRequest::Prompt);
                                let _ = event_tx.send(HarnessEvent::Status(HarnessStatus::Thinking));
                            }
                        }
                    }
                }
            }

            line_res = async {
                match stdout_lines.as_mut() {
                    Some(lines) => lines.next_line().await,
                    None => std::future::pending().await,
                }
            } => {
                match line_res {
                    Ok(Some(line)) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                            continue;
                        };

                        // 1) Server -> Client notification (method present, no id)
                        if let Some(method) = msg.get("method").and_then(|m| m.as_str()) {
                            if msg.get("id").is_none() {
                                handle_notification(method, &msg, &event_tx);
                                continue;
                            }

                            // 2) Server -> Client request (method + id, e.g. session/request_permission)
                            if let Some(proc) = process.as_mut() {
                                handle_server_request(
                                    method,
                                    &msg,
                                    ai_config.auto_approve,
                                    proc,
                                    &event_tx,
                                )
                                .await;
                            }
                            continue;
                        }

                        // 3) Response to our outgoing JSON-RPC request
                        if let Some(id) = msg.get("id").and_then(|v| v.as_u64())
                            && let Some(kind) = pending.remove(&id)
                        {
                            handle_response(
                                kind,
                                &msg,
                                &cwd,
                                &ai_config,
                                &mut next_id,
                                &mut pending,
                                &mut agent_name,
                                &mut session_id,
                                &mut active_slug,
                                &mut session_primed,
                                &mut tried_auth,
                                &mut queued_prompt,
                                process.as_mut(),
                                &event_tx,
                            )
                            .await;
                        }
                    }
                    Ok(None) => {
                        process = None;
                        stdout_lines = None;
                        session_id = None;
                        pending.clear();
                        let detail = if stderr_tail.is_empty() {
                            "ACP process exited unexpectedly".to_string()
                        } else {
                            format!("ACP exited: {}", stderr_tail.last().cloned().unwrap_or_default())
                        };
                        let _ = event_tx.send(HarnessEvent::Status(HarnessStatus::Error(detail)));
                    }
                    Err(err) => {
                        process = None;
                        stdout_lines = None;
                        session_id = None;
                        pending.clear();
                        let _ = event_tx.send(HarnessEvent::Status(HarnessStatus::Error(format!(
                            "ACP stdout read error: {err}"
                        ))));
                    }
                }
            }
        }
    }
}

fn spawn_acp_process(
    cwd: &PathBuf,
    ai_config: &AiConfig,
    stderr_tx: mpsc::UnboundedSender<String>,
) -> Result<(AcpProcess, tokio::io::Lines<BufReader<ChildStdout>>)> {
    let (program, args) = ai_config.resolved_command();
    let mut cmd = Command::new(&program);
    cmd.args(&args)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = cmd.spawn().with_context(|| {
        format!(
            "Failed to spawn ACP harness '{} {}' — is '{}' installed and on your PATH?",
            program,
            args.join(" "),
            program
        )
    })?;

    let stdin = child.stdin.take().context("ACP child missing stdin")?;
    let stdout = child.stdout.take().context("ACP child missing stdout")?;

    if let Some(stderr) = child.stderr.take() {
        tokio::spawn(async move {
            let mut reader = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                let _ = stderr_tx.send(line);
            }
        });
    }

    let lines = BufReader::new(stdout).lines();
    Ok((
        AcpProcess {
            child,
            stdin: BufWriter::new(stdin),
        },
        lines,
    ))
}

fn alloc_id(next_id: &mut u64) -> u64 {
    let id = *next_id;
    *next_id += 1;
    id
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
        "[Galley Devlog Studio Context]\n\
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

fn handle_notification(
    method: &str,
    msg: &Value,
    event_tx: &mpsc::UnboundedSender<HarnessEvent>,
) {
    if method != "session/update" {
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
                let _ = event_tx.send(HarnessEvent::AssistantChunk(text.to_string()));
            }
        }
        "agent_thought_chunk" => {
            if let Some(text) = update.pointer("/content/text").and_then(|v| v.as_str()) {
                let _ = event_tx.send(HarnessEvent::ThoughtChunk(text.to_string()));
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
                .or_else(|| update.get("kind").and_then(|v| v.as_str()))
                .unwrap_or("Working...")
                .to_string();
            let status = update
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("running")
                .to_string();
            let _ = event_tx.send(HarnessEvent::ToolCall { id, title, status });
        }
        _ => {}
    }
}

async fn handle_server_request(
    method: &str,
    msg: &Value,
    auto_approve: bool,
    proc: &mut AcpProcess,
    event_tx: &mpsc::UnboundedSender<HarnessEvent>,
) {
    let Some(request_id) = msg.get("id").cloned() else {
        return;
    };

    if method == "session/request_permission" {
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

        if auto_approve {
            let chosen = pick_allow_option(&options, false).or_else(|| {
                options.first().map(|o| o.option_id.clone())
            });
            let resp = build_permission_response(request_id, chosen);
            let _ = proc.send_json(&resp).await;
            return;
        }

        let _ = event_tx.send(HarnessEvent::PermissionRequest {
            request_id,
            title,
            kind,
            options,
        });
    } else {
        // Respond cleanly to unsupported server->client requests so the agent doesn't hang.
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

#[allow(clippy::too_many_arguments)]
async fn handle_response(
    kind: PendingRequest,
    msg: &Value,
    cwd: &Path,
    ai_config: &AiConfig,
    next_id: &mut u64,
    pending: &mut HashMap<u64, PendingRequest>,
    agent_name: &mut String,
    session_id: &mut Option<String>,
    active_slug: &mut Option<String>,
    session_primed: &mut bool,
    tried_auth: &mut bool,
    queued_prompt: &mut Option<(String, PostContext)>,
    process: Option<&mut AcpProcess>,
    event_tx: &mpsc::UnboundedSender<HarnessEvent>,
) {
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
                if needs_auth && !*tried_auth {
                    *tried_auth = true;
                    if pending_prompt.is_some() {
                        *queued_prompt = pending_prompt;
                    }
                    if let Some(proc) = process {
                        let id = alloc_id(next_id);
                        let req = build_authenticate_request(id, &ai_config.auth_method);
                        if proc.send_json(&req).await.is_ok() {
                            pending.insert(id, PendingRequest::Authenticate);
                            return;
                        }
                    }
                }
                if needs_auth {
                    let hint = format!(
                        "{message} — Run `{} acp --login` in a terminal, then press R to retry.",
                        ai_config.resolved_command().0
                    );
                    let _ = event_tx.send(HarnessEvent::Status(HarnessStatus::AuthRequired(hint)));
                } else {
                    let _ = event_tx.send(HarnessEvent::Status(HarnessStatus::Error(message)));
                }
            }
            PendingRequest::Authenticate => {
                let hint = format!(
                    "{message}\nRun `{} acp --login` in your terminal, then press R to reconnect.",
                    ai_config.resolved_command().0
                );
                let _ = event_tx.send(HarnessEvent::Status(HarnessStatus::AuthRequired(hint)));
            }
            PendingRequest::Prompt => {
                let _ = event_tx.send(HarnessEvent::Error(message));
                let _ = event_tx.send(HarnessEvent::Status(HarnessStatus::Ready {
                    agent_name: agent_name.clone(),
                }));
                let _ = event_tx.send(HarnessEvent::TurnComplete { stop_reason: None });
            }
            PendingRequest::Initialize => {
                let _ = event_tx.send(HarnessEvent::Status(HarnessStatus::Error(format!(
                    "ACP initialize failed: {message}"
                ))));
            }
        }
        return;
    }

    let result = msg.get("result").unwrap_or(&Value::Null);

    match kind {
        PendingRequest::Initialize => {
            if let Some(name) = result.pointer("/agentInfo/name").and_then(|v| v.as_str()) {
                *agent_name = name.to_string();
            }
            if let Some(proc) = process {
                let id = alloc_id(next_id);
                let req = build_session_new_request(id, cwd);
                if proc.send_json(&req).await.is_ok() {
                    let pending_prompt = queued_prompt.take();
                    pending.insert(id, PendingRequest::NewSession { pending_prompt });
                }
            }
        }
        PendingRequest::Authenticate => {
            if let Some(proc) = process {
                let id = alloc_id(next_id);
                let req = build_session_new_request(id, cwd);
                if proc.send_json(&req).await.is_ok() {
                    let pending_prompt = queued_prompt.take();
                    pending.insert(id, PendingRequest::NewSession { pending_prompt });
                }
            }
        }
        PendingRequest::NewSession { pending_prompt } => {
            let sid = result
                .get("sessionId")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            *session_id = sid.clone();
            *session_primed = false;

            if let (Some((text, ctx)), Some(sid), Some(proc)) = (pending_prompt, sid, process) {
                *active_slug = Some(ctx.slug.clone());
                *session_primed = true;
                let full_text = build_contextual_prompt(&text, &ctx);
                let id = alloc_id(next_id);
                let req = build_session_prompt_request(id, &sid, &full_text);
                if let Err(err) = proc.send_json(&req).await {
                    let _ = event_tx.send(HarnessEvent::Error(format!(
                        "Failed to send prompt: {err}"
                    )));
                    let _ = event_tx.send(HarnessEvent::Status(HarnessStatus::Ready {
                        agent_name: agent_name.clone(),
                    }));
                } else {
                    pending.insert(id, PendingRequest::Prompt);
                    let _ = event_tx.send(HarnessEvent::Status(HarnessStatus::Thinking));
                }
            } else {
                let _ = event_tx.send(HarnessEvent::Status(HarnessStatus::Ready {
                    agent_name: agent_name.clone(),
                }));
            }
        }
        PendingRequest::Prompt => {
            let stop_reason = result
                .get("stopReason")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let _ = event_tx.send(HarnessEvent::TurnComplete { stop_reason });
            let _ = event_tx.send(HarnessEvent::Status(HarnessStatus::Ready {
                agent_name: agent_name.clone(),
            }));
        }
    }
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
    fn picks_allow_once_and_allow_always_options() {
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
    }

    #[tokio::test]
    async fn end_to_end_mock_acp_streaming_and_permission_flow() {
        let script = r#"
import json, sys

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
        print(json.dumps({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {"sessionId": "sess-1"}
        }), flush=True)
    elif method == "session/prompt":
        print(json.dumps({
            "jsonrpc": "2.0",
            "id": 99,
            "method": "session/request_permission",
            "params": {
                "sessionId": "sess-1",
                "toolCall": {"title": "Edit post.md", "kind": "edit"},
                "options": [
                    {"optionId": "allow_1", "name": "Allow once", "kind": "allow_once"},
                    {"optionId": "deny_1", "name": "Reject", "kind": "reject_once"}
                ]
            }
        }), flush=True)
        # Wait for permission response
        resp = json.loads(sys.stdin.readline())
        assert resp["id"] == 99
        assert resp["result"]["outcome"]["optionId"] == "allow_1"

        print(json.dumps({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "sess-1",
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
            auth_method: "oauth-personal".to_string(),
            auto_approve: false,
            system_prompt: None,
        };

        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let handle = AcpHandle::spawn(PathBuf::from("/tmp"), ai_cfg, ev_tx);
        handle.send(HarnessCommand::Connect);

        // Wait for Ready
        let mut ready = false;
        while let Ok(Some(ev)) = tokio::time::timeout(std::time::Duration::from_secs(5), ev_rx.recv()).await {
            if matches!(ev, HarnessEvent::Status(HarnessStatus::Ready { .. })) {
                ready = true;
                break;
            }
        }
        assert!(ready, "ACP harness should reach Ready status");

        // Send prompt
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
        while let Ok(Some(ev)) = tokio::time::timeout(std::time::Duration::from_secs(5), ev_rx.recv()).await {
            match ev {
                HarnessEvent::PermissionRequest { request_id, options, .. } => {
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
        assert!(saw_perm, "Should have received permission request");
        assert_eq!(received_text, "Polished your intro!");
        assert!(completed, "Turn should complete cleanly");
    }
}
