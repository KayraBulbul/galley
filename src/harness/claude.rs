use serde_json::Value;
use tokio::process::Command;

use super::cli::CliTurn;
use super::{EventSender, array_items};
use crate::config::ResolvedProvider;

/// Per-turn parser state for `claude -p --output-format stream-json`.
#[derive(Default)]
pub struct ClaudeTurn {
    streamed_text: bool,
}

impl CliTurn for ClaudeTurn {
    const LABEL: &str = "Claude";
    const PRODUCT: &str = "Claude Code";
    const SPAWN_ERROR_DASH: char = '—';
    const SIGN_IN_STEP: &str = "Run `claude` in your terminal to sign in";
    const AUTH_ERROR_MARKERS: &[&str] = &[
        "not logged in",
        "authentication",
        "unauthorized",
        "invalid api key",
        "please run /login",
        "oauth",
    ];

    fn add_args(cmd: &mut Command, provider: &ResolvedProvider, session_id: Option<&str>) {
        cmd.args(["-p", "--output-format", "stream-json", "--verbose"])
            .args(["--include-partial-messages", "--permission-mode"])
            .arg(if provider.auto_approve {
                "bypassPermissions"
            } else {
                "acceptEdits"
            });
        if let Some(model) = &provider.model {
            cmd.args(["--model", model]);
        }
        if let Some(session_id) = session_id {
            cmd.args(["--resume", session_id]);
        }
    }

    fn handle_event(
        &mut self,
        msg: &Value,
        session_id: &mut Option<String>,
        events: &EventSender,
    ) -> bool {
        // Every event repeats the session ID, so only store it when it changes.
        if let Some(id) = msg["session_id"].as_str()
            && !id.is_empty()
            && session_id.as_deref() != Some(id)
        {
            *session_id = Some(id.to_string());
        }

        match msg["type"].as_str() {
            Some("stream_event") => self.handle_stream_event(&msg["event"], events),
            Some("assistant") => {
                for block in array_items(&msg["message"]["content"]) {
                    match block["type"].as_str() {
                        Some("text") if !self.streamed_text => {
                            if let Some(text) = block["text"].as_str() {
                                self.streamed_text = true;
                                events.assistant_chunk(text);
                            }
                        }
                        Some("tool_use") => {
                            let name = block["name"].as_str().unwrap_or("tool");
                            let title = summarize_claude_tool(name, &block["input"]);
                            let id = block["id"].as_str().unwrap_or("tool");
                            events.tool_call(id, Some(title), "running");
                        }
                        _ => {}
                    }
                }
            }
            Some("user") => {
                for block in array_items(&msg["message"]["content"]) {
                    if block["type"] == "tool_result"
                        && let Some(id) = block["tool_use_id"].as_str()
                    {
                        let failed = block["is_error"].as_bool().unwrap_or(false);
                        events.tool_call(id, None, if failed { "failed" } else { "completed" });
                    }
                }
            }
            Some("result") => {
                self.handle_result(msg, events);
                return true;
            }
            _ => {}
        }
        false
    }
}

impl ClaudeTurn {
    fn handle_stream_event(&mut self, event: &Value, events: &EventSender) {
        match event["type"].as_str() {
            Some("content_block_delta") => {
                let delta = &event["delta"];
                match delta["type"].as_str() {
                    Some("text_delta") => {
                        if let Some(text) = delta["text"].as_str() {
                            self.streamed_text = true;
                            events.assistant_chunk(text);
                        }
                    }
                    Some("thinking_delta") => {
                        if let Some(thinking) = delta["thinking"].as_str() {
                            events.thought_chunk(thinking);
                        }
                    }
                    _ => {}
                }
            }
            Some("content_block_start") if event["content_block"]["type"] == "tool_use" => {
                let block = &event["content_block"];
                let name = block["name"].as_str().unwrap_or("tool").to_string();
                events.tool_call(
                    block["id"].as_str().unwrap_or("tool"),
                    Some(name),
                    "running",
                );
            }
            _ => {}
        }
    }

    fn handle_result(&self, msg: &Value, events: &EventSender) {
        let result_text = msg["result"].as_str().unwrap_or("");
        let stop_reason = msg["stop_reason"].as_str().map(String::from);

        if msg["is_error"].as_bool().unwrap_or(false) {
            let err_msg = if result_text.is_empty() {
                "Claude returned an error"
            } else {
                result_text
            };
            if let Some(status) = Self::auth_required(err_msg) {
                events.turn_complete(stop_reason);
                events.status(status);
                return;
            }
            events.error(err_msg);
        } else if !self.streamed_text && !result_text.is_empty() {
            events.assistant_chunk(result_text);
        }
        events.turn_complete(stop_reason);
        events.ready();
    }
}

fn summarize_claude_tool(name: &str, input: &Value) -> String {
    let target = ["file_path", "path", "command"]
        .iter()
        .find_map(|key| input.get(key))
        .and_then(Value::as_str);
    match target {
        Some(target) if !target.is_empty() => format!("{name} {target}"),
        _ => name.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use tokio::sync::mpsc;

    use super::*;
    use crate::config::ProviderProtocol;
    use crate::harness::{HarnessCommand, HarnessEvent, HarnessHandle, HarnessStatus, PostContext};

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

        // Turn 2 must pass --resume claude-sess-42. Turn 3 is about another file with the same slug
        // (e.g. a project named like a devlog), so it must start a new session.
        let other = PostContext {
            path: PathBuf::from("/tmp/projects/demo.md"),
            ..ctx.clone()
        };
        for (context, expected) in [(ctx, "Second turn ok"), (other, "First turn ok")] {
            handle.send(HarnessCommand::SendPrompt {
                text: "Now fix conclusion".into(),
                context,
            });
            let mut reply = String::new();
            while let Ok(Some((_, ev))) =
                tokio::time::timeout(Duration::from_secs(4), rx.recv()).await
            {
                match ev {
                    HarnessEvent::AssistantChunk(c) => reply.push_str(&c),
                    HarnessEvent::TurnComplete { .. } => break,
                    _ => {}
                }
            }
            assert_eq!(reply, expected);
        }
        handle.send(HarnessCommand::Shutdown);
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
