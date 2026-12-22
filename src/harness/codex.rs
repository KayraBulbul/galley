use std::collections::HashMap;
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
    /// Tracks emitted byte lengths per item ID so `item.updated` and `item.completed` only emit deltas.
    emitted_bytes: HashMap<String, usize>,
    last_error: Option<String>,
    saw_terminal: bool,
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

pub async fn run_codex_actor(
    cwd: PathBuf,
    mut provider: ResolvedProvider,
    mut cmd_rx: mpsc::UnboundedReceiver<HarnessCommand>,
    event_tx: mpsc::UnboundedSender<HarnessEvent>,
) {
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<TurnMsg>();
    let (err_tx, mut err_rx) = mpsc::unbounded_channel::<(u64, String)>();

    let mut thread_id: Option<String> = None;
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
                                if handle_codex_line(
                                    &line,
                                    turn,
                                    &mut thread_id,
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
                                let saw_terminal = done.saw_terminal;
                                let last_err = done.last_error.clone();
                                done.kill_async().await;
                                if !saw_terminal {
                                    finish_turn_from_exit(
                                        code,
                                        last_err.as_deref(),
                                        &stderr_tail,
                                        &provider,
                                        &event_tx,
                                    );
                                }
                                break;
                            }
                            _ => {}
                        }
                    }
                    if let Some(mut finished) = running.take() {
                        let saw_terminal = finished.saw_terminal;
                        let last_err = finished.last_error.clone();
                        finished.kill_async().await;
                        if !saw_terminal {
                            finish_turn_from_exit(
                                code,
                                last_err.as_deref(),
                                &stderr_tail,
                                &provider,
                                &event_tx,
                            );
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
                                    "Codex CLI '{}' not found on PATH. Install Codex or switch providers with Ctrl+P.",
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
                        thread_id = None;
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
                                "A Codex turn is already running. Wait for completion or press Ctrl+X to stop."
                                    .to_string(),
                            ));
                            continue;
                        }

                        if active_slug.as_deref() != Some(context.slug.as_str()) {
                            thread_id = None;
                            active_slug = Some(context.slug.clone());
                        }

                        let prompt_body = if thread_id.is_none() {
                            build_contextual_prompt(&text, &context)
                        } else {
                            text
                        };

                        stderr_tail.clear();
                        let turn_id = next_turn_id;
                        next_turn_id += 1;

                        let _ = event_tx.send(HarnessEvent::Status(HarnessStatus::Thinking));
                        match spawn_codex_turn(
                            &cwd,
                            &provider,
                            thread_id.as_deref(),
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
                        if handle_codex_line(
                            &line,
                            turn,
                            &mut thread_id,
                            &provider,
                            &event_tx,
                        ) {
                            let mut done = running.take().expect("turn present");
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
                            let saw_terminal = turn.saw_terminal;
                            let last_err = turn.last_error.clone();
                            turn.kill_async().await;
                            if !saw_terminal {
                                finish_turn_from_exit(
                                    code,
                                    last_err.as_deref(),
                                    &stderr_tail,
                                    &provider,
                                    &event_tx,
                                );
                            }
                        }
                    }
                    TurnMsg::Err(tid, err) => {
                        if running.as_ref().is_some_and(|t| t.turn_id == tid) {
                            let mut turn = running.take().expect("turn present");
                            turn.kill_async().await;
                            let _ = event_tx.send(HarnessEvent::Error(format!(
                                "Codex stdout read error: {err}"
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

async fn spawn_codex_turn(
    cwd: &Path,
    provider: &ResolvedProvider,
    resume_thread_id: Option<&str>,
    prompt: &str,
    turn_id: u64,
    out_tx: mpsc::UnboundedSender<TurnMsg>,
    err_tx: mpsc::UnboundedSender<(u64, String)>,
) -> Result<RunningTurn> {
    let mut cmd = Command::new(&provider.command);
    cmd.args(&provider.args).arg("exec");

    if let Some(tid) = resume_thread_id {
        cmd.arg("resume")
            .arg("--json")
            .arg("--skip-git-repo-check");
        if provider.auto_approve {
            cmd.arg("--dangerously-bypass-approvals-and-sandbox");
        } else {
            // `codex exec resume` has no `--sandbox` flag; keep workspace-write via `-c`.
            cmd.args(["-c", r#"sandbox_mode="workspace-write""#]);
        }
        if let Some(model) = &provider.model {
            cmd.args(["-m", model]);
        }
        cmd.arg(tid).arg("-");
    } else {
        cmd.arg("--json").arg("--skip-git-repo-check");
        if provider.auto_approve {
            cmd.arg("--dangerously-bypass-approvals-and-sandbox");
        } else {
            cmd.args(["--sandbox", "workspace-write"]);
        }
        if let Some(model) = &provider.model {
            cmd.args(["-m", model]);
        }
        cmd.arg("-");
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
            "Failed to spawn Codex CLI '{}' - is Codex installed and on PATH?",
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
        emitted_bytes: HashMap::new(),
        last_error: None,
        saw_terminal: false,
        exited_at: None,
    };

    if let Some(mut stdin) = stdin_opt.take() {
        if let Err(err) = stdin.write_all(prompt.as_bytes()).await {
            turn.kill_async().await;
            return Err(err).context("Failed to write prompt to Codex stdin");
        }
        stdin.shutdown().await.ok();
    }

    let Some(stdout) = stdout_opt else {
        turn.kill_async().await;
        anyhow::bail!("Codex child missing stdout");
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

/// Parse one JSONL event from `codex exec --json`.
/// Returns `true` when the terminal `turn.completed` / `turn.failed` event has been handled.
fn handle_codex_line(
    line: &str,
    turn: &mut RunningTurn,
    thread_id: &mut Option<String>,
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

    let kind = msg.get("type").and_then(|v| v.as_str()).unwrap_or("");
    match kind {
        "thread.started" => {
            if let Some(tid) = msg
                .get("thread_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                *thread_id = Some(tid.to_string());
            }
            false
        }
        "item.started" | "item.updated" | "item.completed" => {
            let Some(item) = msg.get("item") else {
                return false;
            };
            let item_type = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
            let item_id = item
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or(item_type)
                .to_string();

            match item_type {
                "agent_message" => {
                    if let Some(text) = item.get("text").and_then(|v| v.as_str()) {
                        let prev = *turn.emitted_bytes.get(&item_id).unwrap_or(&0);
                        if text.len() > prev && text.is_char_boundary(prev) {
                            let delta = &text[prev..];
                            if !delta.is_empty() {
                                let _ = event_tx.send(HarnessEvent::AssistantChunk(delta.to_string()));
                            }
                            turn.emitted_bytes.insert(item_id, text.len());
                        }
                    }
                }
                "reasoning" => {
                    if let Some(text) = item.get("text").and_then(|v| v.as_str()) {
                        let prev = *turn.emitted_bytes.get(&item_id).unwrap_or(&0);
                        if text.len() > prev && text.is_char_boundary(prev) {
                            let delta = &text[prev..];
                            if !delta.is_empty() {
                                let _ = event_tx.send(HarnessEvent::ThoughtChunk(delta.to_string()));
                            }
                            turn.emitted_bytes.insert(item_id, text.len());
                        }
                    }
                }
                "command_execution" | "file_change" | "mcp_tool_call" => {
                    let status = item
                        .get("status")
                        .and_then(|v| v.as_str())
                        .unwrap_or(if kind == "item.completed" {
                            "completed"
                        } else {
                            "running"
                        })
                        .to_string();
                    let title = summarize_codex_item(item_type, item);
                    let _ = event_tx.send(HarnessEvent::ToolCall {
                        id: item_id,
                        title: Some(title),
                        status,
                    });
                }
                _ => {}
            }
            false
        }
        "error" => {
            if let Some(err) = msg.get("message").and_then(|v| v.as_str()) {
                turn.last_error = Some(err.to_string());
            }
            false
        }
        "turn.completed" => {
            turn.saw_terminal = true;
            let _ = event_tx.send(HarnessEvent::TurnComplete {
                stop_reason: Some("completed".to_string()),
            });
            let _ = event_tx.send(HarnessEvent::Status(HarnessStatus::Ready {
                agent_name: provider.display_name.clone(),
            }));
            true
        }
        "turn.failed" => {
            turn.saw_terminal = true;
            let err_msg = msg
                .pointer("/error/message")
                .and_then(|v| v.as_str())
                .map(String::from)
                .or_else(|| turn.last_error.clone())
                .unwrap_or_else(|| "Codex turn failed".to_string());

            let _ = event_tx.send(HarnessEvent::TurnComplete { stop_reason: None });
            if looks_like_auth_error(&err_msg) {
                let _ = event_tx.send(HarnessEvent::Status(HarnessStatus::AuthRequired(format!(
                    "{err_msg}\nRun `codex login` in your terminal, then press F5 to reconnect."
                ))));
            } else {
                let _ = event_tx.send(HarnessEvent::Error(err_msg));
                let _ = event_tx.send(HarnessEvent::Status(HarnessStatus::Ready {
                    agent_name: provider.display_name.clone(),
                }));
            }
            true
        }
        _ => false,
    }
}

fn summarize_codex_item(item_type: &str, item: &Value) -> String {
    match item_type {
        "command_execution" => item
            .get("command")
            .and_then(|v| v.as_str())
            .map(|c| format!("run {c}"))
            .unwrap_or_else(|| "command".to_string()),
        "file_change" => {
            if let Some(changes) = item.get("changes").and_then(|v| v.as_array()) {
                let paths: Vec<&str> = changes
                    .iter()
                    .filter_map(|c| c.get("path").and_then(|v| v.as_str()))
                    .take(2)
                    .collect();
                if !paths.is_empty() {
                    return format!("edit {}", paths.join(", "));
                }
            }
            "file_change".to_string()
        }
        "mcp_tool_call" => item
            .get("tool")
            .and_then(|v| v.as_str())
            .unwrap_or("mcp_tool")
            .to_string(),
        other => other.to_string(),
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
    last_error: Option<&str>,
    stderr_tail: &[String],
    provider: &ResolvedProvider,
    event_tx: &mpsc::UnboundedSender<HarnessEvent>,
) {
    let detail = last_error
        .map(String::from)
        .or_else(|| {
            stderr_tail
                .iter()
                .rev()
                .find(|l| !l.trim().is_empty())
                .cloned()
        })
        .unwrap_or_else(|| format!("Codex exited unexpectedly (code: {code:?})"));

    let _ = event_tx.send(HarnessEvent::TurnComplete { stop_reason: None });
    let failed = code != Some(0) || last_error.is_some();
    if failed && looks_like_auth_error(&detail) {
        let _ = event_tx.send(HarnessEvent::Status(HarnessStatus::AuthRequired(format!(
            "{detail}\nRun `codex login` in your terminal, then press F5 to reconnect."
        ))));
    } else if failed {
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
    lower.contains("sign in again")
        || lower.contains("access token")
        || lower.contains("refresh token")
        || lower.contains("authentication")
        || lower.contains("unauthorized")
        || lower.contains("not logged in")
        || lower.contains("codex login")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProviderProtocol;
    use crate::harness::{HarnessHandle, PostContext};

    #[tokio::test]
    async fn streams_items_and_resumes_codex_thread_on_second_turn() {
        let script = r#"
import json, sys

args = sys.argv[1:]
prompt = sys.stdin.read()
assert args[0] == "exec"
if len(args) > 1 and args[1] == "resume":
    assert args == [
        "exec",
        "resume",
        "--json",
        "--skip-git-repo-check",
        "-c",
        'sandbox_mode="workspace-write"',
        "-m",
        "gpt-5.3-codex",
        "codex-thread-9",
        "-",
    ], f"unexpected resume args: {args}"
    reply = "Second codex turn"
else:
    assert args == [
        "exec",
        "--json",
        "--skip-git-repo-check",
        "--sandbox",
        "workspace-write",
        "-m",
        "gpt-5.3-codex",
        "-",
    ], f"unexpected first-turn args: {args}"
    assert "Galley Publishing Studio Context" in prompt
    reply = "First codex turn"

print(json.dumps({"type":"thread.started","thread_id":"codex-thread-9"}), flush=True)
print(json.dumps({"type":"item.started","item":{"id":"fc_1","type":"file_change","changes":[{"path":"post.md"}],"status":"in_progress"}}), flush=True)
print(json.dumps({"type":"item.completed","item":{"id":"fc_1","type":"file_change","changes":[{"path":"post.md"}],"status":"completed"}}), flush=True)
print(json.dumps({"type":"item.updated","item":{"id":"msg_1","type":"agent_message","text":reply[:5]}}), flush=True)
print(json.dumps({"type":"item.completed","item":{"id":"msg_1","type":"agent_message","text":reply}}), flush=True)
print(json.dumps({"type":"turn.completed"}), flush=True)
"#;

        let provider = ResolvedProvider {
            id: "codex".into(),
            display_name: "Codex".into(),
            protocol: ProviderProtocol::CodexJsonl,
            command: "python3".into(),
            args: vec!["-u".into(), "-c".into(), script.into()],
            model: Some("gpt-5.3-codex".into()),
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

        handle.send(HarnessCommand::SendPrompt {
            text: "Polish post".into(),
            context: ctx.clone(),
        });
        let mut t1 = String::new();
        let mut saw_file_change = false;
        while let Ok(Some((_, ev))) = tokio::time::timeout(Duration::from_secs(4), rx.recv()).await {
            match ev {
                HarnessEvent::AssistantChunk(c) => t1.push_str(&c),
                HarnessEvent::ToolCall { title, status, .. } => {
                    if title.as_deref() == Some("edit post.md") && status == "completed" {
                        saw_file_change = true;
                    }
                }
                HarnessEvent::TurnComplete { .. } => break,
                _ => {}
            }
        }
        assert_eq!(t1, "First codex turn");
        assert!(saw_file_change);

        handle.send(HarnessCommand::SendPrompt {
            text: "Follow up".into(),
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
        assert_eq!(t2, "Second codex turn");
    }

    #[tokio::test]
    async fn surfaces_auth_required_on_codex_token_failure() {
        let script = r#"
import json
print(json.dumps({"type":"thread.started","thread_id":"t1"}), flush=True)
print(json.dumps({"type":"turn.failed","error":{"message":"Your access token could not be refreshed. Please log out and sign in again."}}), flush=True)
"#;
        let provider = ResolvedProvider {
            id: "codex".into(),
            display_name: "Codex".into(),
            protocol: ProviderProtocol::CodexJsonl,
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
            text: "Hi".into(),
            context: PostContext {
                slug: "demo".into(),
                path: PathBuf::from("/tmp/demo.md"),
                frontmatter_schema: "title: string".into(),
                custom_instructions: None,
            },
        });
        let mut saw_auth = false;
        while let Ok(Some((_, ev))) = tokio::time::timeout(Duration::from_secs(4), rx.recv()).await {
            if let HarnessEvent::Status(HarnessStatus::AuthRequired(msg)) = ev {
                assert!(msg.contains("codex login"));
                saw_auth = true;
                break;
            }
        }
        handle.send(HarnessCommand::Shutdown);
        assert!(saw_auth);
    }

    #[tokio::test]
    async fn set_auto_approve_switches_codex_bypass_flag_on_next_resumed_turn() {
        let script = r#"
import json, sys

args = sys.argv[1:]
_ = sys.stdin.read()
bypass = "--dangerously-bypass-approvals-and-sandbox" in args
resumed = len(args) > 1 and args[1] == "resume"
reply = f"bypass={bypass};resumed={resumed}"
print(json.dumps({"type":"thread.started","thread_id":"codex-live-1"}), flush=True)
print(json.dumps({"type":"item.completed","item":{"id":"m1","type":"agent_message","text":reply}}), flush=True)
print(json.dumps({"type":"turn.completed"}), flush=True)
"#;
        let provider = ResolvedProvider {
            id: "codex".into(),
            display_name: "Codex".into(),
            protocol: ProviderProtocol::CodexJsonl,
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
        assert_eq!(t1, "bypass=False;resumed=False");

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
        assert_eq!(t2, "bypass=True;resumed=True");
    }
}
