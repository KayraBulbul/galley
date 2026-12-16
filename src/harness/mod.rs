pub mod acp;

use std::path::PathBuf;

use serde_json::Value;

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
    #[allow(dead_code)]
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
        title: String,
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
