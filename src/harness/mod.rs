pub mod acp;
mod claude;
mod cli;
mod codex;
mod process;

use std::path::PathBuf;

use serde_json::Value;
use tokio::io::AsyncBufReadExt;
use tokio::sync::mpsc;

use crate::config::{ProviderProtocol, ResolvedProvider};

pub const MAX_HARNESS_STDOUT_LINE: usize = 8 * 1024 * 1024; // 8 MiB safety cap
pub const MAX_HARNESS_STDERR_LINE: usize = 16 * 1024; // 16 KiB safety cap

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HarnessStatus {
    Disconnected,
    Connecting,
    Ready { agent_name: String },
    Thinking,
    AuthRequired(String),
    Error(String),
}

#[derive(Debug, Clone)]
pub struct PermissionOption {
    pub option_id: String,
    pub name: String,
    pub kind: String,
}

#[derive(Debug, Clone)]
pub struct PostContext {
    pub slug: String,
    pub path: PathBuf,
    pub frontmatter_schema: String,
    pub custom_instructions: Option<String>,
}

#[derive(Debug, Clone)]
pub enum HarnessCommand {
    Connect,
    SendPrompt {
        text: String,
        context: PostContext,
    },
    RespondPermission {
        request_id: Value,
        option_id: Option<String>,
    },
    SetAutoApprove(bool),
    Cancel,
    ResetSession,
    Shutdown,
}

#[derive(Debug, Clone)]
pub enum HarnessEvent {
    Status(HarnessStatus),
    AssistantChunk(String),
    ThoughtChunk(String),
    ToolCall {
        id: String,
        title: Option<String>,
        status: String,
    },
    PermissionRequest {
        request_id: Value,
        title: String,
        kind: String,
        options: Vec<PermissionOption>,
    },
    TurnComplete {
        #[allow(dead_code)]
        stop_reason: Option<String>,
    },
    Error(String),
}

/// Event tagged with the provider instance generation so stale events from a replaced provider are dropped.
pub type TaggedHarnessEvent = (u64, HarnessEvent);

/// A backend's outgoing event channel, with shorthands for the events all backends emit.
/// Sends are best-effort: a closed channel just means the UI has moved on.
struct EventSender {
    tx: mpsc::UnboundedSender<HarnessEvent>,
    /// Shown while the backend is ready.
    agent_name: String,
}

impl EventSender {
    fn new(tx: mpsc::UnboundedSender<HarnessEvent>, provider: &ResolvedProvider) -> Self {
        Self {
            tx,
            agent_name: provider.display_name.clone(),
        }
    }

    fn send(&self, event: HarnessEvent) {
        let _ = self.tx.send(event);
    }

    fn status(&self, status: HarnessStatus) {
        self.send(HarnessEvent::Status(status));
    }

    fn ready(&self) {
        self.status(HarnessStatus::Ready {
            agent_name: self.agent_name.clone(),
        });
    }

    fn error(&self, message: impl Into<String>) {
        self.send(HarnessEvent::Error(message.into()));
    }

    fn turn_complete(&self, stop_reason: Option<String>) {
        self.send(HarnessEvent::TurnComplete { stop_reason });
    }

    fn assistant_chunk(&self, text: &str) {
        self.send(HarnessEvent::AssistantChunk(text.to_string()));
    }

    fn thought_chunk(&self, text: &str) {
        self.send(HarnessEvent::ThoughtChunk(text.to_string()));
    }

    fn tool_call(&self, id: &str, title: Option<String>, status: &str) {
        self.send(HarnessEvent::ToolCall {
            id: id.to_string(),
            title,
            status: status.to_string(),
        });
    }
}

pub struct HarnessHandle {
    tx: mpsc::UnboundedSender<HarnessCommand>,
    pub generation: u64,
    pub provider: ResolvedProvider,
}

impl HarnessHandle {
    pub fn spawn(
        cwd: PathBuf,
        provider: ResolvedProvider,
        generation: u64,
        tagged_tx: mpsc::UnboundedSender<TaggedHarnessEvent>,
    ) -> Self {
        let (raw_tx, mut raw_rx) = mpsc::unbounded_channel::<HarnessEvent>();
        tokio::spawn(async move {
            while let Some(ev) = raw_rx.recv().await {
                if tagged_tx.send((generation, ev)).is_err() {
                    break;
                }
            }
        });

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        match provider.protocol {
            ProviderProtocol::Acp => {
                tokio::spawn(acp::run_acp_actor(cwd, provider.clone(), cmd_rx, raw_tx));
            }
            ProviderProtocol::ClaudeStreamJson => {
                let events = EventSender::new(raw_tx, &provider);
                tokio::spawn(cli::run_cli_actor::<claude::ClaudeTurn>(
                    cwd,
                    provider.clone(),
                    cmd_rx,
                    events,
                ));
            }
            ProviderProtocol::CodexJsonl => {
                let events = EventSender::new(raw_tx, &provider);
                tokio::spawn(cli::run_cli_actor::<codex::CodexTurn>(
                    cwd,
                    provider.clone(),
                    cmd_rx,
                    events,
                ));
            }
        }

        Self {
            tx: cmd_tx,
            generation,
            provider,
        }
    }

    pub fn send(&self, cmd: HarnessCommand) {
        let _ = self.tx.send(cmd);
    }
}

pub fn build_contextual_prompt(user_prompt: &str, ctx: &PostContext) -> String {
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

pub async fn read_capped_line<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<usize> {
    let mut total = 0usize;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(total);
        }
        let newline_pos = available.iter().position(|&b| b == b'\n');
        let consume = match newline_pos {
            Some(pos) => pos + 1,
            None => available.len(),
        };
        if buf.len() < max_bytes {
            let remaining = max_bytes - buf.len();
            let to_copy = consume.min(remaining);
            buf.extend_from_slice(&available[..to_copy]);
        }
        total += consume;
        reader.consume(consume);
        if newline_pos.is_some() {
            return Ok(total);
        }
    }
}
