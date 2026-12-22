use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::Value;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;

use crate::config::{ResolvedProvider, is_command_on_path};
use crate::harness::{
    HarnessCommand, HarnessEvent, HarnessStatus, MAX_HARNESS_STDERR_LINE, MAX_HARNESS_STDOUT_LINE,
    build_contextual_prompt, read_capped_line,
};
use crate::preview::{process_group_alive, signal_process_group};

enum TurnMsg {
    Line(u64, String),
    Eof(u64),
    Err(u64, String),
}

struct RunningTurn {
    turn_id: u64,
    child: Child,
    pgid: Option<u32>,
    streamed_text: bool,
    seen_tools: HashSet<String>,
    saw_result: bool,
    /// Set once the leader process has exited; lets buffered stdout drain until EOF before timing out.
    exited_at: Option<(Instant, Option<i32>)>,
}

impl RunningTurn {
    async fn kill_async(&mut self) {
        let _ = self.child.try_wait();
        if let Some(pgid) = self.pgid.take() {
            signal_process_group(pgid, false);
            tokio::time::sleep(Duration::from_millis(120)).await;
            if process_group_alive(pgid) {
                signal_process_group(pgid, true);
            }
        }
        let _ = self.child.start_kill();
        let _ = self.child.try_wait();
    }

    fn kill_sync(&mut self) {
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

impl Drop for RunningTurn {
    fn drop(&mut self) {
        self.kill_sync();
    }
}

pub async fn run_claude_actor(
    cwd: PathBuf,
    mut provider: ResolvedProvider,
    mut cmd_rx: mpsc::UnboundedReceiver<HarnessCommand>,
    event_tx: mpsc::UnboundedSender<HarnessEvent>,
) {
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<TurnMsg>();
    let (err_tx, mut err_rx) = mpsc::unbounded_channel::<(u64, String)>();

    let mut session_id: Option<String> = None;
    let mut active_slug: Option<String> = None;
    let mut running: Option<RunningTurn> = None;
    let mut next_turn_id: u64 = 1;
    let mut stderr_tail: Vec<String> = Vec::new();
    let mut watchdog = tokio::time::interval(Duration::from_millis(250));

    loop {
        tokio::select! {
            _ = watchdog.tick() => {
                let mut timed_out_code: Option<Option<i32>> = None;
                if let Some(turn) = running.as_mut() {
                    if turn.exited_at.is_none()
                        && let Ok(Some(status)) = turn.child.try_wait()
                    {
                        turn.exited_at = Some((Instant::now(), status.code()));
                    }
                    if let Some((at, code)) = turn.exited_at
                        && at.elapsed() >= Duration::from_millis(1500)
                    {
                        timed_out_code = Some(code);
                    }
                }
                if let Some(code) = timed_out_code {
                    // Drain any buffered stdout/stderr lines before tearing down a stuck grandchild.
                    let active_tid = running.as_ref().map(|t| t.turn_id);
                    if let Some(tid) = active_tid {
                        drain_stderr_for_turn(&mut err_rx, tid, &mut stderr_tail);
                    }
                    while let Ok(msg) = out_rx.try_recv() {
                        match msg {
                            TurnMsg::Line(tid, line) => {
                                let Some(turn) = running.as_mut() else {
                                    break;
                                };
                                if turn.turn_id != tid {
                                    continue;
                                }
                                if handle_claude_line(
                                    &line,
                                    turn,
                                    &mut session_id,
                                    &provider,
                                    &event_tx,
                                ) {
                                    let mut done = running.take().expect("turn present");
                                    done.kill_async().await;
                                    break;
                                }
                            }
                            TurnMsg::Eof(tid) if running.as_ref().is_some_and(|t| t.turn_id == tid) => {
                                let mut done = running.take().expect("turn present");
                                let saw_result = done.saw_result;
                                done.kill_async().await;
                                if !saw_result {
                                    finish_turn_from_exit(code, &stderr_tail, &provider, &event_tx);
                                }
                                break;
                            }
                            _ => {}
                        }
                    }
                    if let Some(mut finished) = running.take() {
                        let saw_result = finished.saw_result;
                        finished.kill_async().await;
                        if !saw_result {
                            finish_turn_from_exit(code, &stderr_tail, &provider, &event_tx);
                        }
                    }
                }
            }

            Some((tid, err_line)) = err_rx.recv() => {
                if running.as_ref().is_some_and(|t| t.turn_id == tid) {
                    push_stderr_line(&mut stderr_tail, err_line);
                }
            }

            maybe_cmd = cmd_rx.recv() => {
                let Some(cmd) = maybe_cmd else {
                    if let Some(mut turn) = running.take() {
                        turn.kill_async().await;
                    }
                    break;
                };

                match cmd {
                    HarnessCommand::Shutdown => {
                        if let Some(mut turn) = running.take() {
                            turn.kill_async().await;
                        }
                        break;
                    }
                    HarnessCommand::Connect => {
                        if let Some(mut turn) = running.take() {
                            turn.kill_async().await;
                        }
                        if is_command_on_path(&provider.command) {
                            let _ = event_tx.send(HarnessEvent::Status(HarnessStatus::Ready {
                                agent_name: provider.display_name.clone(),
                            }));
                        } else {
                            let _ = event_tx.send(HarnessEvent::Status(HarnessStatus::Error(
                                format!(
                                    "Claude CLI '{}' not found on PATH. Install Claude Code or switch providers with Ctrl+P.",
                                    provider.command
                                ),
                            )));
                        }
                    }
                    HarnessCommand::ResetSession => {
                        if let Some(mut turn) = running.take() {
                            turn.kill_async().await;
                            let _ = event_tx.send(HarnessEvent::TurnComplete { stop_reason: None });
                        }
                        session_id = None;
                        active_slug = None;
                        let _ = event_tx.send(HarnessEvent::Status(HarnessStatus::Ready {
                            agent_name: provider.display_name.clone(),
                        }));
                    }
                    HarnessCommand::Cancel => {
                        if let Some(mut turn) = running.take() {
                            turn.kill_async().await;
                            let _ = event_tx.send(HarnessEvent::TurnComplete {
                                stop_reason: Some("cancelled".to_string()),
                            });
                            let _ = event_tx.send(HarnessEvent::Status(HarnessStatus::Ready {
                                agent_name: provider.display_name.clone(),
                            }));
                        }
                    }
                    HarnessCommand::RespondPermission { .. } => {}
                    HarnessCommand::SetAutoApprove(enabled) => {
                        provider.auto_approve = enabled;
                    }
                    HarnessCommand::SendPrompt { text, context } => {
                        if running.is_some() {
                            let _ = event_tx.send(HarnessEvent::Error(
                                "A Claude turn is already running. Wait for completion or press Ctrl+X to stop."
                                    .to_string(),
                            ));
                            continue;
                        }

                        if active_slug.as_deref() != Some(context.slug.as_str()) {
                            session_id = None;
                            active_slug = Some(context.slug.clone());
                        }

                        let prompt_body = if session_id.is_none() {
                            build_contextual_prompt(&text, &context)
                        } else {
                            text
                        };

                        stderr_tail.clear();
                        let turn_id = next_turn_id;
                        next_turn_id += 1;

                        let _ = event_tx.send(HarnessEvent::Status(HarnessStatus::Thinking));
                        match spawn_claude_turn(
                            &cwd,
                            &provider,
                            session_id.as_deref(),
                            &prompt_body,
                            turn_id,
                            out_tx.clone(),
                            err_tx.clone(),
                        )
                        .await
                        {
                            Ok(turn) => {
                                running = Some(turn);
                            }
                            Err(err) => {
                                let _ = event_tx.send(HarnessEvent::Error(err.to_string()));
                                let _ = event_tx.send(HarnessEvent::TurnComplete { stop_reason: None });
                                let _ = event_tx.send(HarnessEvent::Status(HarnessStatus::Error(
                                    err.to_string(),
                                )));
                            }
                        }
                    }
                }
            }

            Some(msg) = out_rx.recv() => {
                match msg {
                    TurnMsg::Line(tid, line) => {
                        let Some(turn) = running.as_mut() else {
                            continue;
                        };
                        if turn.turn_id != tid {
                            continue;
                        }
                        if handle_claude_line(
                            &line,
                            turn,
                            &mut session_id,
                            &provider,
                            &event_tx,
                        ) {
                            let mut done = running.take().expect("turn present");
                            // Wait briefly for graceful exit, then clean up process group
                            let _ = tokio::time::timeout(
                                Duration::from_millis(300),
                                done.child.wait(),
                            )
                            .await;
                            done.kill_async().await;
                        }
                    }
                    TurnMsg::Eof(tid) => {
                        if running.as_ref().is_some_and(|t| t.turn_id == tid) {
                            let mut turn = running.take().expect("turn present");
                            let code = match turn.exited_at {
                                Some((_, c)) => c,
                                None => tokio::time::timeout(
                                    Duration::from_millis(300),
                                    turn.child.wait(),
                                )
                                .await
                                .ok()
                                .and_then(|r| r.ok())
                                .and_then(|s| s.code()),
                            };
                            drain_stderr_for_turn(&mut err_rx, tid, &mut stderr_tail);
                            let saw_result = turn.saw_result;
                            turn.kill_async().await;
                            if !saw_result {
                                finish_turn_from_exit(code, &stderr_tail, &provider, &event_tx);
                            }
                        }
                    }
                    TurnMsg::Err(tid, err) => {
                        if running.as_ref().is_some_and(|t| t.turn_id == tid) {
                            let mut turn = running.take().expect("turn present");
                            turn.kill_async().await;
                            let _ = event_tx.send(HarnessEvent::Error(format!(
                                "Claude stdout read error: {err}"
                            )));
                            let _ = event_tx.send(HarnessEvent::TurnComplete { stop_reason: None });
                            let _ = event_tx.send(HarnessEvent::Status(HarnessStatus::Ready {
                                agent_name: provider.display_name.clone(),
                            }));
                        }
                    }
                }
            }
        }
    }
}

async fn spawn_claude_turn(
    cwd: &Path,
    provider: &ResolvedProvider,
    resume_session_id: Option<&str>,
    prompt: &str,
    turn_id: u64,
    out_tx: mpsc::UnboundedSender<TurnMsg>,
    err_tx: mpsc::UnboundedSender<(u64, String)>,
) -> Result<RunningTurn> {
    let mut cmd = Command::new(&provider.command);
    cmd.args(&provider.args)
        .arg("-p")
        .args(["--output-format", "stream-json"])
        .arg("--verbose")
        .arg("--include-partial-messages")
        .args([
            "--permission-mode",
            if provider.auto_approve {
                "bypassPermissions"
            } else {
                "acceptEdits"
            },
        ]);

    if let Some(model) = &provider.model {
        cmd.args(["--model", model]);
    }
    if let Some(sid) = resume_session_id {
        cmd.args(["--resume", sid]);
    }

    cmd.current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = cmd.spawn().with_context(|| {
        format!(
            "Failed to spawn Claude CLI '{}' — is Claude Code installed and on PATH?",
            provider.command
        )
    })?;

    let pgid = child.id();
    let mut stdin_opt = child.stdin.take();
    let stdout_opt = child.stdout.take();
    let stderr_opt = child.stderr.take();

    // Wrap the child before writing stdin so any early failure kills the full process group.
    let mut turn = RunningTurn {
        turn_id,
        child,
        pgid,
        streamed_text: false,
        seen_tools: HashSet::new(),
        saw_result: false,
        exited_at: None,
    };

    if let Some(mut stdin) = stdin_opt.take() {
        if let Err(err) = stdin.write_all(prompt.as_bytes()).await {
            turn.kill_async().await;
            return Err(err).context("Failed to write prompt to Claude stdin");
        }
        stdin.shutdown().await.ok();
    }

    let Some(stdout) = stdout_opt else {
        turn.kill_async().await;
        anyhow::bail!("Claude child missing stdout");
    };
    tokio::spawn(async move {
        let mut reader = BufReader::new(stdout);
        let mut buf = Vec::with_capacity(4096);
        loop {
            buf.clear();
            match read_capped_line(&mut reader, &mut buf, MAX_HARNESS_STDOUT_LINE).await {
                Ok(0) => {
                    let _ = out_tx.send(TurnMsg::Eof(turn_id));
                    break;
                }
                Ok(_) => {
                    let line = String::from_utf8_lossy(&buf).into_owned();
                    if out_tx.send(TurnMsg::Line(turn_id, line)).is_err() {
                        break;
                    }
                }
                Err(err) => {
                    let _ = out_tx.send(TurnMsg::Err(turn_id, err.to_string()));
                    break;
                }
            }
        }
    });

    if let Some(stderr) = stderr_opt {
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
                        let _ = err_tx.send((turn_id, line));
                    }
                }
            }
        });
    }

    Ok(turn)
}

/// Parse one NDJSON event line from `claude -p --output-format stream-json`.
/// Returns `true` when the terminal `result` event has been handled.
fn handle_claude_line(
    line: &str,
    turn: &mut RunningTurn,
    session_id: &mut Option<String>,
    provider: &ResolvedProvider,
    event_tx: &mpsc::UnboundedSender<HarnessEvent>,
) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
        return false;
    };

    if let Some(sid) = msg
        .get("session_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        *session_id = Some(sid.to_string());
    }

    let kind = msg.get("type").and_then(|v| v.as_str()).unwrap_or("");
    match kind {
        "stream_event" => {
            let Some(ev) = msg.get("event") else {
                return false;
            };
            let ev_type = ev.get("type").and_then(|v| v.as_str()).unwrap_or("");
            match ev_type {
                "content_block_delta" => {
                    let delta_type = ev
                        .pointer("/delta/type")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    if delta_type == "text_delta"
                        && let Some(text) = ev.pointer("/delta/text").and_then(|v| v.as_str())
                    {
                        turn.streamed_text = true;
                        let _ = event_tx.send(HarnessEvent::AssistantChunk(text.to_string()));
                    } else if delta_type == "thinking_delta"
                        && let Some(thinking) =
                            ev.pointer("/delta/thinking").and_then(|v| v.as_str())
                    {
                        let _ = event_tx.send(HarnessEvent::ThoughtChunk(thinking.to_string()));
                    }
                }
                "content_block_start"
                    if ev.pointer("/content_block/type").and_then(|v| v.as_str())
                        == Some("tool_use") =>
                {
                    let id = ev
                        .pointer("/content_block/id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("tool")
                        .to_string();
                    let name = ev
                        .pointer("/content_block/name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("tool")
                        .to_string();
                    turn.seen_tools.insert(id.clone());
                    let _ = event_tx.send(HarnessEvent::ToolCall {
                        id,
                        title: Some(name),
                        status: "running".to_string(),
                    });
                }
                _ => {}
            }
            false
        }
        "assistant" => {
            if let Some(blocks) = msg.pointer("/message/content").and_then(|v| v.as_array()) {
                for block in blocks {
                    let btype = block.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    if btype == "text"
                        && !turn.streamed_text
                        && let Some(text) = block.get("text").and_then(|v| v.as_str())
                    {
                        turn.streamed_text = true;
                        let _ = event_tx.send(HarnessEvent::AssistantChunk(text.to_string()));
                    } else if btype == "tool_use" {
                        let id = block
                            .get("id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("tool")
                            .to_string();
                        let name = block
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("tool")
                            .to_string();
                        let detail = summarize_claude_tool(&name, block.get("input"));
                        turn.seen_tools.insert(id.clone());
                        let _ = event_tx.send(HarnessEvent::ToolCall {
                            id,
                            title: Some(detail),
                            status: "running".to_string(),
                        });
                    }
                }
            }
            false
        }
        "user" => {
            if let Some(blocks) = msg.pointer("/message/content").and_then(|v| v.as_array()) {
                for block in blocks {
                    if block.get("type").and_then(|v| v.as_str()) == Some("tool_result")
                        && let Some(id) = block.get("tool_use_id").and_then(|v| v.as_str())
                    {
                        let is_err = block
                            .get("is_error")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        let _ = event_tx.send(HarnessEvent::ToolCall {
                            id: id.to_string(),
                            title: None,
                            status: if is_err {
                                "failed".to_string()
                            } else {
                                "completed".to_string()
                            },
                        });
                    }
                }
            }
            false
        }
        "result" => {
            turn.saw_result = true;
            let is_error = msg
                .get("is_error")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let result_text = msg.get("result").and_then(|v| v.as_str()).unwrap_or("");
            let stop_reason = msg
                .get("stop_reason")
                .and_then(|v| v.as_str())
                .map(String::from);

            if is_error {
                let err_msg = if result_text.is_empty() {
                    "Claude returned an error".to_string()
                } else {
                    result_text.to_string()
                };
                if looks_like_auth_error(&err_msg) {
                    let _ = event_tx.send(HarnessEvent::TurnComplete { stop_reason });
                    let _ = event_tx.send(HarnessEvent::Status(HarnessStatus::AuthRequired(
                        format!(
                            "{err_msg}\nRun `claude` in your terminal to sign in, then press F5 to reconnect."
                        ),
                    )));
                    return true;
                }
                let _ = event_tx.send(HarnessEvent::Error(err_msg));
            } else if !turn.streamed_text && !result_text.is_empty() {
                let _ = event_tx.send(HarnessEvent::AssistantChunk(result_text.to_string()));
            }

            let _ = event_tx.send(HarnessEvent::TurnComplete { stop_reason });
            let _ = event_tx.send(HarnessEvent::Status(HarnessStatus::Ready {
                agent_name: provider.display_name.clone(),
            }));
            true
        }
        _ => false,
    }
}

fn summarize_claude_tool(name: &str, input: Option<&Value>) -> String {
    let target = input.and_then(|v| {
        v.get("file_path")
            .or_else(|| v.get("path"))
            .or_else(|| v.get("command"))
            .and_then(|s| s.as_str())
    });
    match target {
        Some(t) if !t.is_empty() => format!("{name} {t}"),
        _ => name.to_string(),
    }
}

fn push_stderr_line(stderr_tail: &mut Vec<String>, line: String) {
    if stderr_tail.len() >= 20 {
        stderr_tail.remove(0);
    }
    stderr_tail.push(line);
}

fn drain_stderr_for_turn(
    err_rx: &mut mpsc::UnboundedReceiver<(u64, String)>,
    turn_id: u64,
    stderr_tail: &mut Vec<String>,
) {
    while let Ok((tid, line)) = err_rx.try_recv() {
        if tid == turn_id {
            push_stderr_line(stderr_tail, line);
        }
    }
}

fn finish_turn_from_exit(
    code: Option<i32>,
    stderr_tail: &[String],
    provider: &ResolvedProvider,
    event_tx: &mpsc::UnboundedSender<HarnessEvent>,
) {
    let detail = stderr_tail
        .iter()
        .rev()
        .find(|l| !l.trim().is_empty())
        .cloned()
        .unwrap_or_else(|| format!("Claude exited unexpectedly (code: {code:?})"));

    let _ = event_tx.send(HarnessEvent::TurnComplete { stop_reason: None });
    if code != Some(0) && looks_like_auth_error(&detail) {
        let _ = event_tx.send(HarnessEvent::Status(HarnessStatus::AuthRequired(format!(
            "{detail}\nRun `claude` in your terminal to sign in, then press F5 to reconnect."
        ))));
    } else if code != Some(0) {
        let _ = event_tx.send(HarnessEvent::Error(detail));
        let _ = event_tx.send(HarnessEvent::Status(HarnessStatus::Ready {
            agent_name: provider.display_name.clone(),
        }));
    } else {
        let _ = event_tx.send(HarnessEvent::Status(HarnessStatus::Ready {
            agent_name: provider.display_name.clone(),
        }));
    }
}

fn looks_like_auth_error(msg: &str) -> bool {
    let lower = msg.to_lowercase();
    lower.contains("not logged in")
        || lower.contains("authentication")
        || lower.contains("unauthorized")
        || lower.contains("invalid api key")
        || lower.contains("please run /login")
        || lower.contains("oauth")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProviderProtocol;
    use crate::harness::{HarnessHandle, PostContext};

    #[tokio::test]
    async fn streams_chunks_tool_calls_and_resumes_session_on_second_turn() {
        let script = r#"
import json, sys

args = sys.argv[1:]
prompt = sys.stdin.read()
assert "--output-format" in args and "stream-json" in args
if "--resume" in args:
    idx = args.index("--resume")
    assert args[idx + 1] == "claude-sess-42"
    reply = "Second turn ok"
else:
    assert "Galley Publishing Studio Context" in prompt
    reply = "First turn ok"

print(json.dumps({"type":"system","subtype":"init","session_id":"claude-sess-42"}), flush=True)
print(json.dumps({"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"thinking_delta","thinking":"Checking intro"}}}), flush=True)
print(json.dumps({"type":"stream_event","event":{"type":"content_block_start","content_block":{"type":"tool_use","id":"tu_1","name":"Edit"}}}), flush=True)
print(json.dumps({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"tu_1","is_error":False}]}}), flush=True)
print(json.dumps({"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":reply}}}), flush=True)
print(json.dumps({"type":"assistant","message":{"content":[{"type":"text","text":reply}]}}), flush=True)
print(json.dumps({"type":"result","is_error":False,"stop_reason":"end_turn","session_id":"claude-sess-42","result":reply}), flush=True)
"#;

        let provider = ResolvedProvider {
            id: "claude".into(),
            display_name: "Claude Code".into(),
            protocol: ProviderProtocol::ClaudeStreamJson,
            command: "python3".into(),
            args: vec!["-u".into(), "-c".into(), script.into()],
            model: Some("sonnet".into()),
            auth_method: None,
            auto_approve: false,
            installed: true,
        };

        let (tx, mut rx) = mpsc::unbounded_channel();
        let handle = HarnessHandle::spawn(PathBuf::from("/tmp"), provider, 1, tx);
        handle.send(HarnessCommand::Connect);

        let mut ready = false;
        while let Ok(Some((_, ev))) = tokio::time::timeout(Duration::from_secs(4), rx.recv()).await {
            if matches!(ev, HarnessEvent::Status(HarnessStatus::Ready { .. })) {
                ready = true;
                break;
            }
        }
        assert!(ready);

        let ctx = PostContext {
            slug: "demo".into(),
            path: PathBuf::from("/tmp/demo.md"),
            frontmatter_schema: "title: string".into(),
            custom_instructions: None,
        };

        // Turn 1
        handle.send(HarnessCommand::SendPrompt {
            text: "Tighten intro".into(),
            context: ctx.clone(),
        });
        let mut t1_text = String::new();
        let mut saw_tool_done = false;
        while let Ok(Some((_, ev))) = tokio::time::timeout(Duration::from_secs(4), rx.recv()).await {
            match ev {
                HarnessEvent::AssistantChunk(c) => t1_text.push_str(&c),
                HarnessEvent::ToolCall { status, .. } if status == "completed" => {
                    saw_tool_done = true;
                }
                HarnessEvent::TurnComplete { .. } => break,
                _ => {}
            }
        }
        assert_eq!(t1_text, "First turn ok");
        assert!(saw_tool_done);

        // Turn 2 (must pass --resume claude-sess-42)
        handle.send(HarnessCommand::SendPrompt {
            text: "Now fix conclusion".into(),
            context: ctx,
        });
        let mut t2_text = String::new();
        while let Ok(Some((_, ev))) = tokio::time::timeout(Duration::from_secs(4), rx.recv()).await {
            match ev {
                HarnessEvent::AssistantChunk(c) => t2_text.push_str(&c),
                HarnessEvent::TurnComplete { .. } => break,
                _ => {}
            }
        }
        handle.send(HarnessCommand::Shutdown);
        assert_eq!(t2_text, "Second turn ok");
    }

    #[tokio::test]
    async fn output_streaming_after_leader_exit_is_not_truncated_by_watchdog() {
        // Leader exits immediately while a background writer emits 8 deltas over ~640ms
        // (well past the 250ms watchdog tick, within the 1500ms EOF drain grace window).
        let script = r#"
import os, sys, time
_ = sys.stdin.read()
sys.stderr.write("oauth token refreshed\n")
sys.stderr.flush()
pid = os.fork()
if pid > 0:
    os._exit(0)
for i in range(8):
    sys.stdout.write('{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"x"}}}\n')
    sys.stdout.flush()
    time.sleep(0.08)
sys.stdout.write('{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"END"}}}\n')
sys.stdout.write('{"type":"result","is_error":false,"stop_reason":"end_turn","session_id":"s1","result":"ok"}\n')
sys.stdout.flush()
"#;
        let provider = ResolvedProvider {
            id: "claude".into(),
            display_name: "Claude Code".into(),
            protocol: ProviderProtocol::ClaudeStreamJson,
            command: "python3".into(),
            args: vec!["-u".into(), "-c".into(), script.into()],
            model: None,
            auth_method: None,
            auto_approve: false,
            installed: true,
        };

        let (tx, mut rx) = mpsc::unbounded_channel();
        let handle = HarnessHandle::spawn(PathBuf::from("/tmp"), provider, 1, tx);
        handle.send(HarnessCommand::SendPrompt {
            text: "Stream past exit".into(),
            context: PostContext {
                slug: "drain".into(),
                path: PathBuf::from("/tmp/drain.md"),
                frontmatter_schema: "title: string".into(),
                custom_instructions: None,
            },
        });

        let mut text = String::new();
        let mut saw_auth_required = false;
        while let Ok(Some((_, ev))) = tokio::time::timeout(Duration::from_secs(10), rx.recv()).await
        {
            match ev {
                HarnessEvent::AssistantChunk(c) => text.push_str(&c),
                HarnessEvent::Status(HarnessStatus::AuthRequired(_)) => saw_auth_required = true,
                HarnessEvent::TurnComplete { .. } => break,
                _ => {}
            }
        }
        handle.send(HarnessCommand::Shutdown);
        assert_eq!(text, "xxxxxxxxEND");
        assert!(!saw_auth_required);
    }

    #[tokio::test]
    async fn set_auto_approve_switches_permission_mode_on_next_resumed_turn() {
        let script = r#"
import json, sys

args = sys.argv[1:]
_ = sys.stdin.read()
mode = args[args.index("--permission-mode") + 1]
resumed = "--resume" in args
reply = f"mode={mode};resumed={resumed}"
print(json.dumps({"type":"system","subtype":"init","session_id":"claude-live-1"}), flush=True)
print(json.dumps({"type":"result","is_error":False,"stop_reason":"end_turn","session_id":"claude-live-1","result":reply}), flush=True)
"#;
        let provider = ResolvedProvider {
            id: "claude".into(),
            display_name: "Claude Code".into(),
            protocol: ProviderProtocol::ClaudeStreamJson,
            command: "python3".into(),
            args: vec!["-u".into(), "-c".into(), script.into()],
            model: None,
            auth_method: None,
            auto_approve: false,
            installed: true,
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        let handle = HarnessHandle::spawn(PathBuf::from("/tmp"), provider, 1, tx);
        let ctx = PostContext {
            slug: "demo".into(),
            path: PathBuf::from("/tmp/demo.md"),
            frontmatter_schema: "title: string".into(),
            custom_instructions: None,
        };

        handle.send(HarnessCommand::SendPrompt {
            text: "t1".into(),
            context: ctx.clone(),
        });
        let mut t1 = String::new();
        while let Ok(Some((_, ev))) = tokio::time::timeout(Duration::from_secs(4), rx.recv()).await {
            match ev {
                HarnessEvent::AssistantChunk(c) => t1.push_str(&c),
                HarnessEvent::TurnComplete { .. } => break,
                _ => {}
            }
        }
        assert_eq!(t1, "mode=acceptEdits;resumed=False");

        handle.send(HarnessCommand::SetAutoApprove(true));
        handle.send(HarnessCommand::SendPrompt {
            text: "t2".into(),
            context: ctx,
        });
        let mut t2 = String::new();
        while let Ok(Some((_, ev))) = tokio::time::timeout(Duration::from_secs(4), rx.recv()).await {
            match ev {
                HarnessEvent::AssistantChunk(c) => t2.push_str(&c),
                HarnessEvent::TurnComplete { .. } => break,
                _ => {}
            }
        }
        handle.send(HarnessCommand::Shutdown);
        assert_eq!(t2, "mode=bypassPermissions;resumed=True");
    }
}
