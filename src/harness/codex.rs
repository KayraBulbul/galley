use std::collections::HashMap;

use serde_json::Value;
use tokio::process::Command;

use super::EventSender;
use super::cli::CliTurn;
use crate::config::ResolvedProvider;

/// Per-turn parser state for `codex exec --json`.
#[derive(Default)]
pub struct CodexTurn {
    /// Tracks emitted byte lengths per item ID so `item.updated` and `item.completed` only emit deltas.
    emitted_bytes: HashMap<String, usize>,
    last_error: Option<String>,
}

impl CliTurn for CodexTurn {
    const LABEL: &str = "Codex";
    const PRODUCT: &str = "Codex";
    const SPAWN_ERROR_DASH: char = '-';
    const SIGN_IN_STEP: &str = "Run `codex login` in your terminal";
    const AUTH_ERROR_MARKERS: &[&str] = &[
        "sign in again",
        "access token",
        "refresh token",
        "authentication",
        "unauthorized",
        "not logged in",
        "codex login",
    ];

    fn add_args(cmd: &mut Command, provider: &ResolvedProvider, session_id: Option<&str>) {
        cmd.arg("exec");
        if session_id.is_some() {
            cmd.arg("resume");
        }
        cmd.args(["--json", "--skip-git-repo-check"]);
        if provider.auto_approve {
            cmd.arg("--dangerously-bypass-approvals-and-sandbox");
        } else if session_id.is_some() {
            // `codex exec resume` has no `--sandbox` flag; keep workspace-write via `-c`.
            cmd.args(["-c", r#"sandbox_mode="workspace-write""#]);
        } else {
            cmd.args(["--sandbox", "workspace-write"]);
        }
        if let Some(model) = &provider.model {
            cmd.args(["-m", model]);
        }
        cmd.args(session_id).arg("-");
    }

    fn handle_event(
        &mut self,
        msg: &Value,
        session_id: &mut Option<String>,
        events: &EventSender,
    ) -> bool {
        match msg["type"].as_str().unwrap_or("") {
            "thread.started" => {
                if let Some(id) = msg["thread_id"].as_str().filter(|id| !id.is_empty()) {
                    *session_id = Some(id.to_string());
                }
            }
            kind @ ("item.started" | "item.updated" | "item.completed") => {
                self.handle_item(&msg["item"], kind == "item.completed", events);
            }
            "error" => {
                if let Some(err) = msg["message"].as_str() {
                    self.last_error = Some(err.to_string());
                }
            }
            "turn.completed" => {
                events.turn_complete(Some("completed".to_string()));
                events.ready();
                return true;
            }
            "turn.failed" => {
                let err_msg = msg["error"]["message"]
                    .as_str()
                    .map(String::from)
                    .or_else(|| self.last_error.take())
                    .unwrap_or_else(|| "Codex turn failed".to_string());
                events.turn_complete(None);
                Self::report_failure(err_msg, events);
                return true;
            }
            _ => {}
        }
        false
    }

    fn into_last_error(self) -> Option<String> {
        self.last_error
    }
}

impl CodexTurn {
    fn handle_item(&mut self, item: &Value, completed: bool, events: &EventSender) {
        let item_type = item["type"].as_str().unwrap_or("");
        let item_id = item["id"].as_str().unwrap_or(item_type);
        match item_type {
            "agent_message" | "reasoning" => {
                let Some(text) = item["text"].as_str() else {
                    return;
                };
                let emitted = self.emitted_bytes.entry(item_id.to_string()).or_default();
                if let Some(delta) = text.get(*emitted..).filter(|delta| !delta.is_empty()) {
                    if item_type == "reasoning" {
                        events.thought_chunk(delta);
                    } else {
                        events.assistant_chunk(delta);
                    }
                    *emitted = text.len();
                }
            }
            "command_execution" | "file_change" | "mcp_tool_call" => {
                let default_status = if completed { "completed" } else { "running" };
                let status = item["status"].as_str().unwrap_or(default_status);
                events.tool_call(item_id, Some(summarize_codex_item(item_type, item)), status);
            }
            _ => {}
        }
    }
}

fn summarize_codex_item(item_type: &str, item: &Value) -> String {
    match item_type {
        "command_execution" => match item["command"].as_str() {
            Some(command) => format!("run {command}"),
            None => "command".to_string(),
        },
        "file_change" => {
            let paths: Vec<&str> = item["changes"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|change| change["path"].as_str())
                .take(2)
                .collect();
            if paths.is_empty() {
                "file_change".to_string()
            } else {
                format!("edit {}", paths.join(", "))
            }
        }
        "mcp_tool_call" => item["tool"].as_str().unwrap_or("mcp_tool").to_string(),
        other => other.to_string(),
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
