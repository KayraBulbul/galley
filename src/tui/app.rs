use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use ratatui::widgets::ListState;
use serde_json::Value;
use tokio::sync::mpsc;

use crate::config::{
    BUILTIN_PROVIDERS, FrontmatterFormat, GalleyConfig, LoadedProject, ModelUpdate,
    ProviderProtocol, ResolvedProvider, canonical_provider_id, patch_ai_config_in_toml,
};
use crate::content::{
    Post, TrashedPost, collect_all_tags, empty_trash, list_trashed_posts, load_all_posts,
    load_post_with_slug, load_trashed_preview, permanently_delete_trashed, render_template,
    restore_trashed_post, save_edited_post, save_new_post, sort_posts, trash_post, unique_slug,
    write_file_atomic,
};
use crate::git::{
    self, GitChangedFile, GitEvent, GitFileKind, GitRepoStatus, suggest_commit_message,
};
use crate::harness::acp::{pick_allow_option, pick_reject_option};
use crate::harness::{
    HarnessCommand, HarnessEvent, HarnessHandle, HarnessStatus, PermissionOption, PostContext,
    TaggedHarnessEvent,
};
use crate::preview::{PreviewEvent, PreviewServer, PreviewStatus, open_in_browser};
use crate::tui::editor::{EditorAction, InlineEditor};
use crate::tui::form::{FormMode, PostForm};
use crate::tui::ui::RenderCache;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusPane {
    Posts,
    Preview,
    Chat,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Modal {
    None,
    Form(FormModalState),
    ConfirmDelete {
        path: PathBuf,
        slug: String,
        title: String,
    },
    ConfirmRevert {
        path: PathBuf,
        slug: String,
        edited_after_ai: bool,
    },
    ConfirmDiscardInlineEdit {
        quit_after: bool,
    },
    ConfirmDiscardForm {
        quit_after: bool,
    },
    Diff {
        scroll: u16,
    },
    ServerLogs {
        scroll: u16,
        follow: bool,
    },
    ProviderPicker(ProviderPickerState),
    GitPublish(Box<GitPublishState>),
    Trash(Box<TrashModalState>),
    Help {
        scroll: u16,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrashConfirm {
    None,
    DeleteOne,
    EmptyAll,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashModalState {
    pub items: Vec<TrashedPost>,
    pub selected: usize,
    pub preview_text: String,
    pub preview_scroll: u16,
    pub confirm: TrashConfirm,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitPublishState {
    pub generation: u64,
    pub status: Option<GitRepoStatus>,
    pub selected_idx: usize,
    pub editing_message: bool,
    pub message_input: String,
    pub message_cursor: usize,
    pub message_touched: bool,
    pub busy: Option<String>,
    pub error: Option<String>,
}

impl GitPublishState {
    fn set_message(&mut self, value: String) {
        self.message_cursor = value.chars().count();
        self.message_input = value;
    }

    fn insert_char(&mut self, ch: char) {
        let byte_idx = char_to_byte_idx(&self.message_input, self.message_cursor);
        self.message_input.insert(byte_idx, ch);
        self.message_cursor += 1;
        self.message_touched = true;
    }

    fn backspace(&mut self) {
        if self.message_cursor == 0 {
            return;
        }
        let end = char_to_byte_idx(&self.message_input, self.message_cursor);
        let start = char_to_byte_idx(&self.message_input, self.message_cursor - 1);
        self.message_input.replace_range(start..end, "");
        self.message_cursor -= 1;
        self.message_touched = true;
    }

    fn delete_forward(&mut self) {
        let len = self.message_input.chars().count();
        if self.message_cursor >= len {
            return;
        }
        let start = char_to_byte_idx(&self.message_input, self.message_cursor);
        let end = char_to_byte_idx(&self.message_input, self.message_cursor + 1);
        self.message_input.replace_range(start..end, "");
        self.message_touched = true;
    }

    pub fn checked_count(&self) -> usize {
        self.status
            .as_ref()
            .map(|s| s.files.iter().filter(|f| f.selected).count())
            .unwrap_or(0)
    }

    fn refresh_suggested_message(&mut self) {
        if self.message_touched {
            return;
        }
        if let Some(status) = &self.status {
            let suggested =
                suggest_commit_message(&status.files, status.content_rel_prefix.as_deref());
            self.set_message(suggested);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderPickerState {
    pub providers: Vec<ResolvedProvider>,
    pub selected: usize,
    pub editing_model: bool,
    pub model_input: String,
    pub model_cursor: usize,
    /// Tracks which provider rows had their `auto_approve` toggled during this picker session.
    pub auto_approve_touched: Vec<bool>,
    pub error: Option<String>,
}

impl ProviderPickerState {
    pub fn selected_auto_approve(&self) -> bool {
        self.providers
            .get(self.selected)
            .is_some_and(|p| p.auto_approve)
    }

    pub fn enabled_auto_count(&self) -> usize {
        self.providers.iter().filter(|p| p.auto_approve).count()
    }

    fn toggle_selected_auto(&mut self) {
        if let Some(p) = self.providers.get_mut(self.selected) {
            p.auto_approve = !p.auto_approve;
            if let Some(touched) = self.auto_approve_touched.get_mut(self.selected) {
                *touched = true;
            }
        }
    }

    fn toggle_all_auto(&mut self) {
        if self.providers.is_empty() {
            return;
        }
        let target = !self.providers.iter().all(|p| p.auto_approve);
        for (i, p) in self.providers.iter_mut().enumerate() {
            p.auto_approve = target;
            if let Some(touched) = self.auto_approve_touched.get_mut(i) {
                *touched = true;
            }
        }
    }

    fn touched_auto_updates(&self) -> Vec<(String, bool)> {
        self.providers
            .iter()
            .enumerate()
            .filter_map(|(i, p)| {
                if self.auto_approve_touched.get(i).copied().unwrap_or(false) {
                    let key = if BUILTIN_PROVIDERS.contains(&p.id.as_str()) {
                        p.id.clone()
                    } else {
                        p.display_name.clone()
                    };
                    Some((key, p.auto_approve))
                } else {
                    None
                }
            })
            .collect()
    }

    fn set_model_input(&mut self, value: String) {
        self.model_cursor = value.chars().count();
        self.model_input = value;
    }

    fn insert_char(&mut self, ch: char) {
        let byte_idx = char_to_byte_idx(&self.model_input, self.model_cursor);
        self.model_input.insert(byte_idx, ch);
        self.model_cursor += 1;
    }

    fn backspace(&mut self) {
        if self.model_cursor == 0 {
            return;
        }
        let end = char_to_byte_idx(&self.model_input, self.model_cursor);
        let start = char_to_byte_idx(&self.model_input, self.model_cursor - 1);
        self.model_input.replace_range(start..end, "");
        self.model_cursor -= 1;
    }

    fn delete_forward(&mut self) {
        let len = self.model_input.chars().count();
        if self.model_cursor >= len {
            return;
        }
        let start = char_to_byte_idx(&self.model_input, self.model_cursor);
        let end = char_to_byte_idx(&self.model_input, self.model_cursor + 1);
        self.model_input.replace_range(start..end, "");
    }
}

fn preserve_git_selections(old: Option<&GitRepoStatus>, next: &mut GitRepoStatus) {
    let Some(prev) = old else {
        return;
    };
    let prev_map: HashMap<(&str, Option<&str>, GitFileKind), bool> = prev
        .files
        .iter()
        .map(|f| ((f.path.as_str(), f.orig_path.as_deref(), f.kind), f.selected))
        .collect();
    for f in &mut next.files {
        if f.kind != GitFileKind::Unmerged
            && let Some(&was_selected) =
                prev_map.get(&(f.path.as_str(), f.orig_path.as_deref(), f.kind))
        {
            f.selected = was_selected;
        }
    }
}

fn char_to_byte_idx(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(b, _)| b)
        .unwrap_or(s.len())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormModalState {
    pub open_editor_after: bool,
}

#[derive(Debug, Clone, Hash)]
pub enum ChatRole {
    User,
    Assistant,
    Tool { id: String, status: String },
    System,
}

#[derive(Debug, Clone, Hash)]
pub struct ChatMessage {
    pub role: ChatRole,
    pub content: String,
}

#[derive(Debug, Clone)]
pub struct PendingPermission {
    pub request_id: Value,
    pub title: String,
    pub kind: String,
    pub options: Vec<PermissionOption>,
}

#[derive(Debug, Clone)]
pub struct PostSnapshot {
    pub before_raw: String,
    pub after_raw: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    Info,
    Success,
    Warning,
    Error,
}

#[derive(Debug, Clone)]
pub struct Toast {
    pub text: String,
    pub kind: ToastKind,
    pub expires_at: Instant,
}

pub struct App {
    pub project: LoadedProject,
    /// True when launched with CLI `--auto` (session-only unless explicitly toggled by the user).
    pub session_auto_from_cli: bool,
    /// Canonical provider IDs whose Auto mode the user explicitly toggled in this session.
    pub session_auto_explicit: HashSet<String>,
    pub posts: Vec<Post>,
    pub filtered_indices: Vec<usize>,
    pub selected_idx: usize,
    pub list_state: ListState,
    pub all_tags: Vec<(String, usize)>,

    pub focus: FocusPane,
    pub raw_markdown: bool,
    pub preview_scroll: u16,

    // Layout rects & max scroll offsets updated during draw for pointer-aware mouse & clamped scrolling
    pub posts_area: Cell<Rect>,
    pub preview_area: Cell<Rect>,
    pub chat_area: Cell<Rect>,
    pub max_preview_scroll: Cell<u16>,
    pub max_diff_scroll: Cell<u16>,
    pub max_logs_scroll: Cell<u16>,
    pub max_help_scroll: Cell<u16>,
    pub max_trash_preview_scroll: Cell<u16>,
    pub render_cache: RefCell<RenderCache>,

    // Inline markdown editor (toggled with `i`)
    pub inline_editor: Option<InlineEditor>,

    // Neovim-style bottom `/` search filter
    pub filter_active: bool,
    pub filter_query: String,

    // Modal state
    pub modal: Modal,
    pub form: Option<PostForm>,

    // Preview server
    pub preview: PreviewServer,
    pub preview_tx: mpsc::UnboundedSender<PreviewEvent>,
    pub pending_browser_open: Option<(String, Instant)>,

    // AI Chat (multi-provider harness)
    pub chat_open: bool,
    pub harness: HarnessHandle,
    pub harness_tx: mpsc::UnboundedSender<TaggedHarnessEvent>,
    pub harness_status: HarnessStatus,
    pub last_agent_name: String,
    pub chat_messages: Vec<ChatMessage>,
    pub chat_input: String,
    pub chat_scroll: u16,
    pub chat_auto_scroll: bool,
    pub last_chat_max_scroll: Cell<u16>,
    pub thought_preview: Option<String>,
    pub pending_permissions: VecDeque<PendingPermission>,
    pub active_turn_path: Option<PathBuf>,
    pub active_turn_auto_approve: Option<bool>,
    pub cancel_requested_at: Option<Instant>,

    // Git publish async channel, generation & write lock
    pub git_tx: mpsc::UnboundedSender<(u64, GitEvent)>,
    pub git_generation: u64,
    pub git_action_busy: Option<String>,

    // Pre-AI snapshot stack keyed by unique file path
    pub snapshots: HashMap<PathBuf, Vec<PostSnapshot>>,

    // Pending $EDITOR handoff path
    pub pending_editor: Option<PathBuf>,

    // Status toast & tick counter
    pub toast: Option<Toast>,
    pub tick_count: u64,
    pub should_quit: bool,
}

impl App {
    #[cfg(test)]
    pub fn new(
        project: LoadedProject,
        preview_tx: mpsc::UnboundedSender<PreviewEvent>,
        harness_tx: mpsc::UnboundedSender<TaggedHarnessEvent>,
        git_tx: mpsc::UnboundedSender<(u64, GitEvent)>,
    ) -> Result<Self> {
        Self::new_with_session_auto(project, false, preview_tx, harness_tx, git_tx)
    }

    pub fn new_with_session_auto(
        mut project: LoadedProject,
        session_auto_approve: bool,
        preview_tx: mpsc::UnboundedSender<PreviewEvent>,
        harness_tx: mpsc::UnboundedSender<TaggedHarnessEvent>,
        git_tx: mpsc::UnboundedSender<(u64, GitEvent)>,
    ) -> Result<Self> {
        if session_auto_approve {
            project.config.ai.set_all_auto_approve(true);
        }
        let (posts, warnings) = load_all_posts(&project.content_path(), &project.config)?;
        let all_tags = collect_all_tags(&posts);
        let filtered_indices: Vec<usize> = (0..posts.len()).collect();
        let active_provider = project.config.ai.active_provider();
        let last_agent_name = active_provider.display_name.clone();
        let harness = HarnessHandle::spawn(
            project.root.clone(),
            active_provider,
            1,
            harness_tx.clone(),
        );

        let mut list_state = ListState::default();
        if !filtered_indices.is_empty() {
            list_state.select(Some(0));
        }

        let mut app = Self {
            project,
            session_auto_from_cli: session_auto_approve,
            session_auto_explicit: HashSet::new(),
            posts,
            filtered_indices,
            selected_idx: 0,
            list_state,
            all_tags,
            focus: FocusPane::Posts,
            raw_markdown: false,
            preview_scroll: 0,
            posts_area: Cell::new(Rect::default()),
            preview_area: Cell::new(Rect::default()),
            chat_area: Cell::new(Rect::default()),
            max_preview_scroll: Cell::new(0),
            max_diff_scroll: Cell::new(0),
            max_logs_scroll: Cell::new(0),
            max_help_scroll: Cell::new(0),
            max_trash_preview_scroll: Cell::new(0),
            render_cache: RefCell::default(),
            inline_editor: None,
            filter_active: false,
            filter_query: String::new(),
            modal: Modal::None,
            form: None,
            preview: PreviewServer::new(),
            preview_tx,
            pending_browser_open: None,
            chat_open: false,
            harness,
            harness_tx,
            harness_status: HarnessStatus::Disconnected,
            last_agent_name,
            chat_messages: Vec::new(),
            chat_input: String::new(),
            chat_scroll: 0,
            chat_auto_scroll: true,
            last_chat_max_scroll: Cell::new(0),
            thought_preview: None,
            pending_permissions: VecDeque::new(),
            active_turn_path: None,
            active_turn_auto_approve: None,
            cancel_requested_at: None,
            git_tx,
            git_generation: 0,
            git_action_busy: None,
            snapshots: HashMap::new(),
            pending_editor: None,
            toast: None,
            tick_count: 0,
            should_quit: false,
        };

        if let Some(first_warn) = warnings.first() {
            app.set_toast(first_warn.clone(), ToastKind::Warning);
        }

        Ok(app)
    }

    /// Whether a running non-ACP turn (Claude/Codex) still has bypass active even after the user
    /// toggled Auto off mid-turn.
    pub fn auto_off_pending_next_turn(&self) -> bool {
        !self.harness.provider.auto_approve
            && self.harness.provider.protocol != ProviderProtocol::Acp
            && self.harness_status == HarnessStatus::Thinking
            && self.active_turn_auto_approve == Some(true)
    }

    pub fn selected_post(&self) -> Option<&Post> {
        let idx = *self.filtered_indices.get(self.selected_idx)?;
        self.posts.get(idx)
    }

    pub fn selected_snapshot(&self) -> Option<&PostSnapshot> {
        let post = self.selected_post()?;
        self.snapshots.get(&post.path)?.last()
    }

    pub fn post_has_diff(&self, post: &Post) -> bool {
        self.snapshots
            .get(&post.path)
            .and_then(|stack| stack.last())
            .is_some_and(|snap| post.raw != snap.before_raw)
    }

    pub fn set_toast(&mut self, text: impl Into<String>, kind: ToastKind) {
        self.toast = Some(Toast {
            text: text.into(),
            kind,
            expires_at: Instant::now() + Duration::from_secs(5),
        });
    }

    pub fn reload_posts(&mut self, keep_path: Option<&Path>) {
        let desired_path = keep_path
            .map(|p| p.to_path_buf())
            .or_else(|| self.selected_post().map(|p| p.path.clone()));

        match load_all_posts(&self.project.content_path(), &self.project.config) {
            Ok((posts, warnings)) => {
                self.posts = posts;
                self.all_tags = collect_all_tags(&self.posts);
                self.apply_filter_preserving(desired_path.as_deref());
                if let Some(warn) = warnings.first() {
                    self.set_toast(warn.clone(), ToastKind::Warning);
                }
            }
            Err(err) => {
                self.set_toast(format!("Reload failed: {err}"), ToastKind::Error);
            }
        }
    }

    pub fn reload_post_by_path(&mut self, path: &Path) -> bool {
        let Some(post_idx) = self.posts.iter().position(|p| p.path == path) else {
            return false;
        };
        let slug = self.posts[post_idx].slug.clone();
        let old_raw = self.posts[post_idx].raw.clone();

        if let Ok(reloaded) = load_post_with_slug(path, slug, &self.project.config) {
            let changed = reloaded.raw != old_raw;
            self.posts[post_idx] = reloaded;
            if changed {
                self.all_tags = collect_all_tags(&self.posts);
            }
            return changed;
        }
        false
    }

    pub fn apply_filter(&mut self) {
        let prev_path = self.selected_post().map(|p| p.path.clone());
        self.apply_filter_preserving(prev_path.as_deref());
    }

    fn apply_filter_preserving(&mut self, desired_path: Option<&Path>) {
        let prev_selected = self.selected_post().map(|p| p.path.clone());
        let q = self.filter_query.trim().to_lowercase();
        if q.is_empty() {
            self.filtered_indices = (0..self.posts.len()).collect();
        } else {
            self.filtered_indices = self
                .posts
                .iter()
                .enumerate()
                .filter(|(_, p)| {
                    p.title().to_lowercase().contains(&q)
                        || p.slug.to_lowercase().contains(&q)
                        || p.description().to_lowercase().contains(&q)
                        || p.tags().iter().any(|t| t.to_lowercase().contains(&q))
                })
                .map(|(i, _)| i)
                .collect();
        }

        if let Some(target) = desired_path
            && let Some(pos) = self
                .filtered_indices
                .iter()
                .position(|&i| self.posts[i].path == target)
        {
            self.selected_idx = pos;
        } else if self.selected_idx >= self.filtered_indices.len() {
            self.selected_idx = self.filtered_indices.len().saturating_sub(1);
        }

        if self.filtered_indices.is_empty() {
            self.list_state.select(None);
        } else {
            self.list_state.select(Some(self.selected_idx));
        }

        let new_selected = self.selected_post().map(|p| p.path.clone());
        if new_selected != prev_selected {
            self.preview_scroll = 0;
        }
    }

    pub fn on_tick(&mut self) {
        self.tick_count = self.tick_count.wrapping_add(1);

        if let Some(toast) = &self.toast
            && Instant::now() >= toast.expires_at
        {
            self.toast = None;
        }

        if let Some(code) = self.preview.poll_exit() {
            // Never open the browser after the dev server has already failed/exited!
            self.pending_browser_open = None;
            self.set_toast(
                format!("Preview server exited (code: {:?})", code),
                ToastKind::Warning,
            );
        }

        // If an agent ignores `session/cancel` for > 5 seconds, reset the session so UI & actor stay in sync
        if let Some(cancelled_at) = self.cancel_requested_at
            && self.harness_status == HarnessStatus::Thinking
            && cancelled_at.elapsed() >= Duration::from_secs(5)
        {
            self.cancel_requested_at = None;
            self.active_turn_auto_approve = None;
            self.thought_preview = None;
            self.cancel_pending_permissions();
            self.finalize_active_snapshot(false);
            self.harness.send(HarnessCommand::ResetSession);
            self.harness_status = HarnessStatus::Ready {
                agent_name: self.last_agent_name.clone(),
            };
            self.set_toast(
                "Cancel timed out — reset AI session cleanly",
                ToastKind::Warning,
            );
        }

        // Only fire browser fallback if the server is STILL starting
        if let Some((slug, started)) = self.pending_browser_open.clone()
            && started.elapsed() >= Duration::from_secs(4)
        {
            self.pending_browser_open = None;
            if self.preview.is_active() {
                let port = self
                    .preview
                    .active_port(self.project.config.preview.default_port);
                self.open_post_url(&slug, port);
            }
        }

        // Poll active post mtime every ~1s when not inline-editing
        if self.inline_editor.is_none()
            && self.tick_count.is_multiple_of(4)
            && let Some((path, saved_mtime)) = self
                .selected_post()
                .map(|p| (p.path.clone(), p.modified))
        {
            let disk_mtime = fs::metadata(&path).ok().and_then(|m| m.modified().ok());
            if disk_mtime != saved_mtime {
                self.reload_post_by_path(&path);
            }
        }
    }

    pub fn on_preview_event(&mut self, event: PreviewEvent) {
        match event {
            PreviewEvent::Log(gen_id, line) => {
                if gen_id != self.preview.generation {
                    return;
                }
                self.preview.push_log(line);
            }
            PreviewEvent::PortDetected(gen_id, port) => {
                if gen_id != self.preview.generation || self.preview.status != PreviewStatus::Starting
                {
                    return;
                }
                self.preview.status = PreviewStatus::Running { port };
                self.set_toast(
                    format!("Preview server running on http://localhost:{port}"),
                    ToastKind::Success,
                );
                if let Some((slug, _)) = self.pending_browser_open.take() {
                    self.open_post_url(&slug, port);
                }
            }
        }
    }

    pub fn on_harness_event(&mut self, tagged: TaggedHarnessEvent) {
        let (gen_id, event) = tagged;
        if gen_id != self.harness.generation {
            return;
        }
        match event {
            HarnessEvent::Status(status) => {
                match &status {
                    HarnessStatus::Ready { agent_name } => {
                        self.last_agent_name = agent_name.clone();
                        self.cancel_requested_at = None;
                    }
                    HarnessStatus::AuthRequired(msg) => {
                        self.pending_permissions.clear();
                        self.thought_preview = None;
                        self.finalize_active_snapshot(false);
                        self.active_turn_auto_approve = None;
                        self.cancel_requested_at = None;
                        self.chat_messages.push(ChatMessage {
                            role: ChatRole::System,
                            content: format!("Authentication required:\n{msg}"),
                        });
                        self.chat_auto_scroll = true;
                    }
                    HarnessStatus::Error(msg) => {
                        self.pending_permissions.clear();
                        self.thought_preview = None;
                        self.finalize_active_snapshot(false);
                        self.active_turn_auto_approve = None;
                        self.cancel_requested_at = None;
                        self.chat_messages.push(ChatMessage {
                            role: ChatRole::System,
                            content: format!("ACP error: {msg}"),
                        });
                        self.chat_auto_scroll = true;
                    }
                    _ => {}
                }
                self.harness_status = status;
            }
            HarnessEvent::AssistantChunk(chunk) => {
                self.thought_preview = None;
                let should_append = matches!(
                    self.chat_messages.last(),
                    Some(ChatMessage {
                        role: ChatRole::Assistant,
                        ..
                    })
                );
                if should_append {
                    if let Some(last) = self.chat_messages.last_mut() {
                        last.content.push_str(&chunk);
                    }
                } else {
                    self.chat_messages.push(ChatMessage {
                        role: ChatRole::Assistant,
                        content: chunk,
                    });
                }
                self.chat_auto_scroll = true;
            }
            HarnessEvent::ThoughtChunk(chunk) => {
                let preview = self.thought_preview.get_or_insert_with(String::new);
                preview.push_str(&chunk);
                if preview.chars().count() > 140 {
                    let rev: String = preview.chars().rev().take(120).collect();
                    let raw_tail: String = rev.chars().rev().collect();
                    // Trim to the next whitespace boundary so we don't start mid-word.
                    let clean_tail = raw_tail
                        .find(char::is_whitespace)
                        .map(|idx| raw_tail[idx..].trim_start())
                        .filter(|s| !s.is_empty())
                        .unwrap_or(raw_tail.as_str());
                    *preview = format!("…{clean_tail}");
                }
            }
            HarnessEvent::ToolCall { id, title, status } => {
                let updated = self.chat_messages.iter_mut().rev().find(|m| {
                    matches!(&m.role, ChatRole::Tool { id: mid, .. } if mid == &id)
                });
                if let Some(msg) = updated {
                    msg.role = ChatRole::Tool {
                        id,
                        status: status.clone(),
                    };
                    if let Some(new_title) = title {
                        msg.content = new_title;
                    }
                } else {
                    self.chat_messages.push(ChatMessage {
                        role: ChatRole::Tool { id, status },
                        content: title.unwrap_or_else(|| "Working...".to_string()),
                    });
                }
                self.chat_auto_scroll = true;
                if let Some(path) = self.active_turn_path.clone() {
                    self.reload_post_by_path(&path);
                }
            }
            HarnessEvent::PermissionRequest {
                request_id,
                title,
                kind,
                options,
            } => {
                // Cancel late permission requests arriving after the user pressed Stop.
                if self.cancel_requested_at.is_some() {
                    self.harness.send(HarnessCommand::RespondPermission {
                        request_id,
                        option_id: None,
                    });
                    return;
                }
                // Auto-approve in-flight requests emitted before the actor processed SetAutoApprove(true).
                if self.harness.provider.auto_approve
                    && let Some(chosen) = pick_allow_option(&options, false)
                {
                    self.harness.send(HarnessCommand::RespondPermission {
                        request_id,
                        option_id: Some(chosen),
                    });
                    return;
                }
                self.pending_permissions.push_back(PendingPermission {
                    request_id,
                    title,
                    kind,
                    options,
                });
                self.chat_auto_scroll = true;
                if !self.chat_open {
                    self.set_toast(
                        "AI is waiting for permission — press [a] to review",
                        ToastKind::Warning,
                    );
                }
            }
            HarnessEvent::TurnComplete { .. } => {
                self.thought_preview = None;
                self.active_turn_auto_approve = None;
                self.cancel_requested_at = None;
                self.pending_permissions.clear();
                self.finalize_active_snapshot(true);
            }
            HarnessEvent::Error(err) => {
                self.chat_messages.push(ChatMessage {
                    role: ChatRole::System,
                    content: format!("Error: {err}"),
                });
                self.chat_auto_scroll = true;
            }
        }
    }

    pub fn handle_paste(&mut self, text: &str) {
        // Check active modal FIRST so pastes never leak into the inline editor behind a confirmation modal
        if self.modal != Modal::None {
            if matches!(self.modal, Modal::Form(_))
                && let Some(form) = self.form.as_mut()
            {
                form.push_str(text);
            } else if let Modal::ProviderPicker(ref mut picker) = self.modal
                && picker.editing_model
            {
                let clean: String = text
                    .replace(['\r', '\n'], " ")
                    .chars()
                    .filter(|c| !c.is_control())
                    .collect();
                for c in clean.chars() {
                    picker.insert_char(c);
                }
                picker.error = None;
            } else if let Modal::GitPublish(ref mut git_state) = self.modal
                && git_state.editing_message
                && git_state.busy.is_none()
            {
                let clean: String = text
                    .replace(['\r', '\n'], " ")
                    .chars()
                    .filter(|c| !c.is_control())
                    .collect();
                for c in clean.chars() {
                    git_state.insert_char(c);
                }
                git_state.error = None;
            }
            return;
        }
        if let Some(ed) = self.inline_editor.as_mut() {
            ed.insert_paste(text);
            return;
        }
        if self.filter_active {
            let clean: String = text
                .replace(['\r', '\n'], " ")
                .chars()
                .filter(|c| !c.is_control())
                .collect();
            self.filter_query.push_str(&clean);
            self.apply_filter();
            return;
        }
        if self.focus == FocusPane::Chat && self.chat_open && self.pending_permissions.is_empty() {
            let clean: String = text
                .replace("\r\n", " ")
                .replace(['\r', '\n'], " ")
                .chars()
                .filter(|c| !c.is_control())
                .collect();
            self.chat_input.push_str(&clean);
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) {
        // Global Ctrl-C checks for unsaved inline edits or dirty forms before quitting
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            if self.inline_editor.as_ref().is_some_and(|e| e.dirty) {
                self.modal = Modal::ConfirmDiscardInlineEdit { quit_after: true };
                return;
            }
            if matches!(self.modal, Modal::Form(_))
                && self.form.as_ref().is_some_and(|f| f.any_dirty())
            {
                self.modal = Modal::ConfirmDiscardForm { quit_after: true };
                return;
            }
            self.quit();
            return;
        }

        // Dispatch to active modal first
        match self.modal.clone() {
            Modal::None => {}
            Modal::Form(_) => {
                self.handle_form_key(key);
                return;
            }
            Modal::ConfirmDelete { path, slug, .. } => {
                if !key.modifiers.contains(KeyModifiers::CONTROL) {
                    match key.code {
                        KeyCode::Char('y') => {
                            self.confirm_delete_post(&path, &slug);
                            self.modal = Modal::None;
                        }
                        KeyCode::Char('n') | KeyCode::Esc => {
                            self.modal = Modal::None;
                        }
                        _ => {}
                    }
                }
                return;
            }
            Modal::ConfirmRevert { path, slug, .. } => {
                if !key.modifiers.contains(KeyModifiers::CONTROL) {
                    match key.code {
                        KeyCode::Char('y') => {
                            self.execute_revert_snapshot(&path, &slug);
                            self.modal = Modal::None;
                        }
                        KeyCode::Char('n') | KeyCode::Esc => {
                            self.modal = Modal::None;
                        }
                        _ => {}
                    }
                }
                return;
            }
            Modal::ConfirmDiscardInlineEdit { quit_after } => {
                if !key.modifiers.contains(KeyModifiers::CONTROL) {
                    match key.code {
                        KeyCode::Char('y') => {
                            self.inline_editor = None;
                            self.modal = Modal::None;
                            if quit_after {
                                self.quit();
                            } else {
                                self.set_toast("Discarded inline edits", ToastKind::Info);
                            }
                        }
                        KeyCode::Char('n') | KeyCode::Esc => {
                            self.modal = Modal::None;
                        }
                        _ => {}
                    }
                }
                return;
            }
            Modal::ConfirmDiscardForm { quit_after } => {
                if !key.modifiers.contains(KeyModifiers::CONTROL) {
                    match key.code {
                        KeyCode::Char('y') => {
                            self.form = None;
                            self.modal = Modal::None;
                            if quit_after {
                                self.quit();
                            }
                        }
                        KeyCode::Char('n') | KeyCode::Esc => {
                            self.modal = Modal::Form(FormModalState {
                                open_editor_after: false,
                            });
                        }
                        _ => {}
                    }
                }
                return;
            }
            Modal::Diff { mut scroll } => {
                let max = self.max_diff_scroll.get();
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('v') => {
                        self.modal = Modal::None;
                        return;
                    }
                    KeyCode::Char('u') => {
                        self.modal = Modal::None;
                        self.prompt_revert_selected();
                        return;
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        scroll = scroll.saturating_add(1).min(max);
                    }
                    KeyCode::Up | KeyCode::Char('k') => scroll = scroll.saturating_sub(1),
                    KeyCode::PageDown => scroll = scroll.saturating_add(12).min(max),
                    KeyCode::PageUp => scroll = scroll.saturating_sub(12),
                    KeyCode::Char('g') => scroll = 0,
                    KeyCode::Char('G') => scroll = max,
                    _ => {}
                }
                self.modal = Modal::Diff { scroll };
                return;
            }
            Modal::ServerLogs {
                mut scroll,
                mut follow,
            } => {
                let max = self.max_logs_scroll.get();
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('L') => {
                        self.modal = Modal::None;
                        return;
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        if follow {
                            scroll = max;
                        }
                        scroll = scroll.saturating_add(1).min(max);
                        follow = scroll >= max;
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        if follow {
                            scroll = max;
                        }
                        follow = false;
                        scroll = scroll.saturating_sub(1);
                    }
                    KeyCode::PageDown => {
                        if follow {
                            scroll = max;
                        }
                        scroll = scroll.saturating_add(12).min(max);
                        follow = scroll >= max;
                    }
                    KeyCode::PageUp => {
                        if follow {
                            scroll = max;
                        }
                        follow = false;
                        scroll = scroll.saturating_sub(12);
                    }
                    KeyCode::Char('g') => {
                        follow = false;
                        scroll = 0;
                    }
                    KeyCode::Char('G') => {
                        follow = true;
                        scroll = max;
                    }
                    _ => {}
                }
                self.modal = Modal::ServerLogs { scroll, follow };
                return;
            }
            Modal::ProviderPicker(_) => {
                self.handle_provider_picker_key(key);
                return;
            }
            Modal::GitPublish(_) => {
                self.handle_git_publish_key(key);
                return;
            }
            Modal::Trash(_) => {
                self.handle_trash_key(key);
                return;
            }
            Modal::Help { mut scroll } => {
                let max = self.max_help_scroll.get();
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('?') => {
                        self.modal = Modal::None;
                        return;
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        scroll = scroll.saturating_add(1).min(max);
                    }
                    KeyCode::Up | KeyCode::Char('k') => scroll = scroll.saturating_sub(1),
                    KeyCode::PageDown => scroll = scroll.saturating_add(10).min(max),
                    KeyCode::PageUp => scroll = scroll.saturating_sub(10),
                    KeyCode::Char('g') => scroll = 0,
                    KeyCode::Char('G') => scroll = max,
                    _ => {}
                }
                self.modal = Modal::Help { scroll };
                return;
            }
        }

        // Inline markdown editor takes full keyboard focus while active
        if self.inline_editor.is_some() {
            self.handle_inline_editor_key(key);
            return;
        }

        // Neovim-style bottom `/` filter input mode (with live Up/Down selection!)
        if self.filter_active {
            match key.code {
                KeyCode::Esc => {
                    self.filter_active = false;
                    self.filter_query.clear();
                    self.apply_filter();
                }
                KeyCode::Enter => {
                    self.filter_active = false;
                }
                KeyCode::Down => self.select_next_post(),
                KeyCode::Up => self.select_prev_post(),
                KeyCode::Backspace => {
                    self.filter_query.pop();
                    self.apply_filter();
                }
                KeyCode::Char(c)
                    if !key.modifiers.contains(KeyModifiers::CONTROL) && !c.is_control() =>
                {
                    self.filter_query.push(c);
                    self.apply_filter();
                }
                _ => {}
            }
            return;
        }

        // Chat pane focused: handle typing & permission responses directly
        if self.focus == FocusPane::Chat && self.chat_open {
            self.handle_chat_key(key);
            return;
        }

        // Standard workspace keybindings
        let max_prev = self.max_preview_scroll.get();
        match key.code {
            KeyCode::Char('q') => self.quit(),
            KeyCode::Char('?') => self.modal = Modal::Help { scroll: 0 },
            KeyCode::Tab => self.cycle_focus(),
            KeyCode::BackTab => self.cycle_focus_reverse(),
            KeyCode::Esc => {
                // Esc in normal mode clears any active filter!
                if !self.filter_query.is_empty() {
                    self.filter_query.clear();
                    self.apply_filter();
                    self.set_toast("Cleared search filter", ToastKind::Info);
                }
            }

            // Navigation
            KeyCode::Char('j') | KeyCode::Down => match self.focus {
                FocusPane::Posts => self.select_next_post(),
                FocusPane::Preview => {
                    self.preview_scroll = self.preview_scroll.saturating_add(2).min(max_prev);
                }
                FocusPane::Chat => {}
            },
            KeyCode::Char('k') | KeyCode::Up => match self.focus {
                FocusPane::Posts => self.select_prev_post(),
                FocusPane::Preview => self.preview_scroll = self.preview_scroll.saturating_sub(2),
                FocusPane::Chat => {}
            },
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.preview_scroll = self.preview_scroll.saturating_add(12).min(max_prev);
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.preview_scroll = self.preview_scroll.saturating_sub(12);
            }
            KeyCode::PageDown => {
                self.preview_scroll = self.preview_scroll.saturating_add(12).min(max_prev);
            }
            KeyCode::PageUp => {
                self.preview_scroll = self.preview_scroll.saturating_sub(12);
            }
            KeyCode::Char('g') => self.preview_scroll = 0,
            KeyCode::Char('G') => self.preview_scroll = max_prev,

            // Filtering (Neovim-style bottom bar)
            KeyCode::Char('/') => {
                self.focus = FocusPane::Posts;
                self.filter_active = true;
            }

            // Post lifecycle & editing
            KeyCode::Char('n') => {
                self.form = Some(PostForm::new_post(&self.project.config));
                self.modal = Modal::Form(FormModalState {
                    open_editor_after: false,
                });
            }
            KeyCode::Char('m') => {
                if let Some(post) = self.selected_post().cloned() {
                    self.form = Some(PostForm::edit_post(&post, &self.project.config));
                    self.modal = Modal::Form(FormModalState {
                        open_editor_after: false,
                    });
                } else {
                    self.set_toast("No post selected", ToastKind::Warning);
                }
            }
            KeyCode::Char('i') => {
                self.open_inline_editor();
            }
            KeyCode::Char('e') | KeyCode::Enter => {
                if let Some(post) = self.selected_post() {
                    self.pending_editor = Some(post.path.clone());
                } else {
                    self.set_toast("No post selected", ToastKind::Warning);
                }
            }
            KeyCode::Char('d') => {
                if let Some(post) = self.selected_post() {
                    self.modal = Modal::ConfirmDelete {
                        path: post.path.clone(),
                        slug: post.slug.clone(),
                        title: post.title(),
                    };
                } else {
                    self.set_toast("No post selected", ToastKind::Warning);
                }
            }

            // Preview controls
            KeyCode::Char('r') => {
                self.raw_markdown = !self.raw_markdown;
                self.preview_scroll = 0;
            }
            KeyCode::Char('p') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.toggle_preview_server();
            }
            KeyCode::Char('o') => self.open_selected_in_browser(),
            KeyCode::Char('L') => {
                self.modal = Modal::ServerLogs {
                    scroll: self.max_logs_scroll.get(),
                    follow: true,
                };
            }

            // AI drawer, provider picker, git publish, trash & diff/revert
            KeyCode::Char('y') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.toggle_auto_approve();
            }
            KeyCode::Char('a') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.toggle_or_focus_chat_drawer();
            }
            KeyCode::Char('c') => self.open_git_publish(),
            KeyCode::Char('T') => self.open_trash_modal(),
            KeyCode::Char('P') => self.open_provider_picker(),
            KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.open_provider_picker();
            }
            KeyCode::Char('v') => {
                if let Some(post) = self.selected_post() {
                    if self.post_has_diff(post) {
                        self.modal = Modal::Diff { scroll: 0 };
                    } else {
                        self.set_toast("No AI edits to diff for this post yet", ToastKind::Info);
                    }
                } else {
                    self.set_toast("No post selected", ToastKind::Warning);
                }
            }
            KeyCode::Char('u') => self.prompt_revert_selected(),
            KeyCode::Char('R') => {
                self.reload_posts(None);
                self.set_toast("Reloaded posts from disk", ToastKind::Info);
            }
            _ => {}
        }
    }

    pub fn handle_mouse(&mut self, mouse: MouseEvent) {
        if self.modal != Modal::None {
            match &mut self.modal {
                Modal::Diff { scroll } => {
                    let max = self.max_diff_scroll.get();
                    match mouse.kind {
                        MouseEventKind::ScrollDown => *scroll = scroll.saturating_add(3).min(max),
                        MouseEventKind::ScrollUp => *scroll = scroll.saturating_sub(3),
                        _ => {}
                    }
                }
                Modal::ServerLogs { scroll, follow } => {
                    let max = self.max_logs_scroll.get();
                    match mouse.kind {
                        MouseEventKind::ScrollDown => {
                            if *follow {
                                *scroll = max;
                            }
                            *scroll = scroll.saturating_add(3).min(max);
                            *follow = *scroll >= max;
                        }
                        MouseEventKind::ScrollUp => {
                            if *follow {
                                *scroll = max;
                            }
                            *follow = false;
                            *scroll = scroll.saturating_sub(3);
                        }
                        _ => {}
                    }
                }
                Modal::GitPublish(state) => {
                    if !state.editing_message
                        && state.busy.is_none()
                        && let Some(status) = &state.status
                        && !status.files.is_empty()
                    {
                        let max_idx = status.files.len() - 1;
                        match mouse.kind {
                            MouseEventKind::ScrollDown => {
                                state.selected_idx = (state.selected_idx + 1).min(max_idx);
                            }
                            MouseEventKind::ScrollUp => {
                                state.selected_idx = state.selected_idx.saturating_sub(1);
                            }
                            _ => {}
                        }
                    }
                }
                Modal::Trash(state) => {
                    if state.confirm == TrashConfirm::None && !state.items.is_empty() {
                        let max_idx = state.items.len() - 1;
                        let mut changed = false;
                        match mouse.kind {
                            MouseEventKind::ScrollDown => {
                                let next = (state.selected + 1).min(max_idx);
                                if next != state.selected {
                                    state.selected = next;
                                    state.preview_scroll = 0;
                                    changed = true;
                                }
                            }
                            MouseEventKind::ScrollUp => {
                                let prev = state.selected.saturating_sub(1);
                                if prev != state.selected {
                                    state.selected = prev;
                                    state.preview_scroll = 0;
                                    changed = true;
                                }
                            }
                            _ => {}
                        }
                        if changed && let Some(item) = state.items.get(state.selected) {
                            state.preview_text = load_trashed_preview(&self.project.root, item);
                        }
                    }
                }
                Modal::Help { scroll } => {
                    let max = self.max_help_scroll.get();
                    match mouse.kind {
                        MouseEventKind::ScrollDown => *scroll = scroll.saturating_add(3).min(max),
                        MouseEventKind::ScrollUp => *scroll = scroll.saturating_sub(3),
                        _ => {}
                    }
                }
                _ => {}
            }
            return;
        }

        if let Some(ed) = self.inline_editor.as_mut() {
            match mouse.kind {
                MouseEventKind::ScrollDown => {
                    ed.follow_cursor = false;
                    ed.scroll = ed.scroll.saturating_add(3);
                }
                MouseEventKind::ScrollUp => {
                    ed.follow_cursor = false;
                    ed.scroll = ed.scroll.saturating_sub(3);
                }
                _ => {}
            }
            return;
        }

        let col = mouse.column;
        let row = mouse.row;
        let in_rect = |r: Rect| {
            col >= r.x && col < r.x + r.width && row >= r.y && row < r.y + r.height
        };

        let posts_r = self.posts_area.get();
        let preview_r = self.preview_area.get();
        let chat_r = self.chat_area.get();

        // Pointer-based click to focus pane and select devlog rows
        if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
            if in_rect(posts_r) {
                self.focus = FocusPane::Posts;
                // Inner rows start at posts_r.y + 1; each ListItem is 2 lines tall
                if row > posts_r.y && row + 1 < posts_r.y + posts_r.height {
                    let rel_y = (row - posts_r.y - 1) as usize;
                    let clicked_idx = self.list_state.offset() + rel_y / 2;
                    if clicked_idx < self.filtered_indices.len() && clicked_idx != self.selected_idx
                    {
                        self.selected_idx = clicked_idx;
                        self.list_state.select(Some(clicked_idx));
                        self.preview_scroll = 0;
                    }
                }
            } else if in_rect(preview_r) {
                self.focus = FocusPane::Preview;
            } else if self.chat_open && in_rect(chat_r) {
                self.focus = FocusPane::Chat;
            }
            return;
        }

        // Pointer-based mouse wheel scrolling (scrolls pane under cursor, not just focused pane)
        let target_pane = if in_rect(posts_r) {
            FocusPane::Posts
        } else if in_rect(preview_r) {
            FocusPane::Preview
        } else if self.chat_open && in_rect(chat_r) {
            FocusPane::Chat
        } else {
            self.focus
        };

        let max_prev = self.max_preview_scroll.get();
        match mouse.kind {
            MouseEventKind::ScrollDown => match target_pane {
                FocusPane::Posts => self.select_next_post(),
                FocusPane::Preview => {
                    self.preview_scroll = self.preview_scroll.saturating_add(3).min(max_prev);
                }
                FocusPane::Chat => {
                    if self.chat_auto_scroll {
                        self.chat_scroll = self.last_chat_max_scroll.get();
                        self.chat_auto_scroll = false;
                    }
                    let max = self.last_chat_max_scroll.get();
                    self.chat_scroll = self.chat_scroll.saturating_add(3).min(max);
                    if self.chat_scroll >= max {
                        self.chat_auto_scroll = true;
                    }
                }
            },
            MouseEventKind::ScrollUp => match target_pane {
                FocusPane::Posts => self.select_prev_post(),
                FocusPane::Preview => self.preview_scroll = self.preview_scroll.saturating_sub(3),
                FocusPane::Chat => {
                    if self.chat_auto_scroll {
                        self.chat_scroll = self.last_chat_max_scroll.get();
                        self.chat_auto_scroll = false;
                    }
                    self.chat_scroll = self.chat_scroll.saturating_sub(3);
                }
            },
            _ => {}
        }
    }

    fn open_inline_editor(&mut self) {
        let Some(post) = self.selected_post().cloned() else {
            self.set_toast("No post selected", ToastKind::Warning);
            return;
        };
        let raw = fs::read_to_string(&post.path).unwrap_or_else(|_| post.raw.clone());
        let mtime = fs::metadata(&post.path).ok().and_then(|m| m.modified().ok());
        self.inline_editor = Some(InlineEditor::open(post.slug, post.path, mtime, &raw));
        self.focus = FocusPane::Preview;
    }

    fn handle_inline_editor_key(&mut self, key: KeyEvent) {
        let Some(ed) = self.inline_editor.as_mut() else {
            return;
        };
        match ed.handle_key(key) {
            EditorAction::None => {}
            EditorAction::Cancel => {
                if ed.dirty {
                    self.modal = Modal::ConfirmDiscardInlineEdit { quit_after: false };
                } else {
                    self.inline_editor = None;
                }
            }
            EditorAction::Save | EditorAction::ForceSave => {
                let force = matches!(
                    key.code,
                    KeyCode::Char('f') if key.modifiers.contains(KeyModifiers::CONTROL)
                );
                if !ed.dirty {
                    self.inline_editor = None;
                    self.set_toast("No changes to save", ToastKind::Info);
                    return;
                }
                let target_path = ed.target_path.clone();
                let target_slug = ed.target_slug.clone();
                let expected_mtime = ed.loaded_mtime;
                let text = ed.text();

                let current_mtime = fs::metadata(&target_path)
                    .ok()
                    .and_then(|m| m.modified().ok());
                if !force && expected_mtime.is_some() && current_mtime != expected_mtime {
                    ed.save_conflict = true;
                    self.set_toast(
                        "File changed on disk! Press Ctrl+F to overwrite or Esc to discard.",
                        ToastKind::Error,
                    );
                    return;
                }

                match write_file_atomic(&target_path, &text) {
                    Ok(()) => {
                        self.inline_editor = None;
                        self.reload_posts(Some(&target_path));
                        self.set_toast(format!("Saved {target_slug}"), ToastKind::Success);
                    }
                    Err(err) => {
                        self.set_toast(format!("Save failed: {err}"), ToastKind::Error);
                    }
                }
            }
        }
    }

    fn handle_form_key(&mut self, key: KeyEvent) {
        let Some(form) = self.form.as_mut() else {
            self.modal = Modal::None;
            return;
        };

        match key.code {
            KeyCode::Esc => {
                self.form = None;
                self.modal = Modal::None;
            }
            KeyCode::Right if form.is_on_list_field() => {
                form.apply_tag_suggestion(&self.all_tags);
            }
            KeyCode::Char(' ')
                if key.modifiers.contains(KeyModifiers::CONTROL) && form.is_on_list_field() =>
            {
                form.apply_tag_suggestion(&self.all_tags);
            }
            // Tab ALWAYS moves to the next field (use Right or Ctrl+Space for tag autocomplete)
            KeyCode::Tab => form.next_field(),
            KeyCode::BackTab => form.prev_field(),
            KeyCode::Down => form.next_field(),
            KeyCode::Up => form.prev_field(),
            KeyCode::Backspace => form.backspace(),
            KeyCode::Char('s') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.submit_form(false);
            }
            KeyCode::Char('e') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.submit_form(true);
            }
            KeyCode::Enter => {
                if form.focused + 1 < form.total_inputs() {
                    form.next_field();
                } else {
                    let open_after = form.mode == FormMode::NewPost;
                    self.submit_form(open_after);
                }
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                form.push_char(c);
            }
            _ => {}
        }
    }

    fn submit_form(&mut self, open_editor_after: bool) {
        let Some(mut form) = self.form.take() else {
            return;
        };
        if form.validate().is_err() {
            self.form = Some(form);
            return;
        }

        let field_values = form.to_field_values();
        let dirty_keys = form.dirty_key_set();

        match form.mode {
            FormMode::NewPost => {
                let desired = form.desired_slug();
                let slug = match unique_slug(
                    &self.project.content_path(),
                    &desired,
                    &self.project.config.site.extension,
                ) {
                    Ok(s) => s,
                    Err(err) => {
                        form.error = Some(err.to_string());
                        self.form = Some(form);
                        return;
                    }
                };

                let title = field_values
                    .iter()
                    .find(|(k, _)| k == "title")
                    .map(|(_, v)| v.as_display_string())
                    .unwrap_or_else(|| slug.clone());
                let date = field_values
                    .iter()
                    .find(|(k, _)| k == "date")
                    .map(|(_, v)| v.as_display_string())
                    .unwrap_or_default();

                let body = render_template(&self.project.config, &title, &slug, &date);
                let ext = self
                    .project
                    .config
                    .site
                    .extension
                    .trim_start_matches('.')
                    .to_string();
                let path = self.project.content_path().join(format!("{slug}.{ext}"));

                let post = Post {
                    slug: slug.clone(),
                    path: path.clone(),
                    fields: field_values,
                    present_keys: HashSet::new(),
                    raw_frontmatter: None,
                    detected_format: Some(self.project.config.frontmatter.format),
                    use_crlf: false,
                    body,
                    raw: String::new(),
                    modified: None,
                };

                match save_new_post(&post, &self.project.config) {
                    Ok(_) => {
                        self.modal = Modal::None;
                        self.filter_query.clear();
                        self.reload_posts(Some(&path));
                        self.preview_scroll = 0;
                        self.set_toast(format!("Created {slug}.{ext}"), ToastKind::Success);
                        if open_editor_after {
                            self.pending_editor = Some(path);
                        }
                    }
                    Err(err) => {
                        form.error = Some(err.to_string());
                        self.form = Some(form);
                    }
                }
            }
            FormMode::EditMetadata => {
                let Some(target_path) = form.target_path.clone() else {
                    self.modal = Modal::None;
                    return;
                };

                if dirty_keys.is_empty() {
                    self.modal = Modal::None;
                    self.set_toast("No metadata changes", ToastKind::Info);
                    if open_editor_after {
                        self.pending_editor = Some(target_path);
                    }
                    return;
                }

                let current_mtime = fs::metadata(&target_path)
                    .ok()
                    .and_then(|m| m.modified().ok());
                if form.loaded_mtime.is_some() && current_mtime != form.loaded_mtime {
                    form.error = Some(
                        "File changed on disk while editing — press Esc and reopen [m]".to_string(),
                    );
                    self.form = Some(form);
                    return;
                }

                let Some(post_idx) = self.posts.iter().position(|p| p.path == target_path) else {
                    self.modal = Modal::None;
                    return;
                };

                let original = self.posts[post_idx].clone();
                let mut updated = original.clone();
                updated.fields = field_values;

                match save_edited_post(&original, &updated, &dirty_keys, &self.project.config) {
                    Ok(_) => {
                        let slug = updated.slug.clone();
                        if let Ok(reloaded) = load_post_with_slug(
                            &target_path,
                            slug,
                            &self.project.config,
                        ) {
                            self.posts[post_idx] = reloaded;
                        }
                        sort_posts(&mut self.posts, &self.project.config);
                        self.all_tags = collect_all_tags(&self.posts);
                        self.apply_filter_preserving(Some(&target_path));
                        self.modal = Modal::None;
                        self.set_toast("Saved frontmatter metadata", ToastKind::Success);
                        if open_editor_after {
                            self.pending_editor = Some(target_path);
                        }
                    }
                    Err(err) => {
                        form.error = Some(err.to_string());
                        self.form = Some(form);
                    }
                }
            }
        }
    }

    fn handle_chat_key(&mut self, key: KeyEvent) {
        // Allow cycling panes even when a permission is pending so user can inspect the post first
        if key.code == KeyCode::Tab {
            self.cycle_focus();
            return;
        }
        if key.code == KeyCode::BackTab {
            self.cycle_focus_reverse();
            return;
        }

        if let Some(perm) = self.pending_permissions.front().cloned() {
            match key.code {
                KeyCode::Char('y') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.toggle_auto_approve();
                    return;
                }
                KeyCode::Char('y') => {
                    if let Some(chosen) = pick_allow_option(&perm.options, false) {
                        self.pending_permissions.pop_front();
                        self.harness.send(HarnessCommand::RespondPermission {
                            request_id: perm.request_id,
                            option_id: Some(chosen),
                        });
                    } else {
                        self.set_toast("Agent offered no allow option", ToastKind::Warning);
                    }
                    return;
                }
                KeyCode::Char('A') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.enable_auto_from_permission_prompt();
                    return;
                }
                KeyCode::Char('a') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    if let Some(chosen) = pick_allow_option(&perm.options, true) {
                        self.pending_permissions.pop_front();
                        self.harness.send(HarnessCommand::RespondPermission {
                            request_id: perm.request_id,
                            option_id: Some(chosen),
                        });
                    } else {
                        self.set_toast("Agent offered no allow-always option", ToastKind::Warning);
                    }
                    return;
                }
                KeyCode::Char('n') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.pending_permissions.pop_front();
                    let reject = pick_reject_option(&perm.options);
                    self.harness.send(HarnessCommand::RespondPermission {
                        request_id: perm.request_id,
                        option_id: reject,
                    });
                    return;
                }
                KeyCode::Char('x') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    if matches!(
                        self.harness_status,
                        HarnessStatus::Thinking | HarnessStatus::Connecting
                    ) {
                        if self.harness_status == HarnessStatus::Thinking {
                            self.cancel_requested_at = Some(Instant::now());
                        }
                        self.cancel_pending_permissions();
                        self.harness.send(HarnessCommand::Cancel);
                        self.set_toast("Stopping AI request...", ToastKind::Info);
                    }
                    return;
                }
                KeyCode::Esc => {
                    self.chat_open = false;
                    self.focus = FocusPane::Preview;
                    return;
                }
                _ => return,
            }
        }

        match key.code {
            KeyCode::Esc => {
                self.chat_open = false;
                self.focus = FocusPane::Preview;
            }
            KeyCode::Char('y') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.toggle_auto_approve();
            }
            KeyCode::Char('x') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if matches!(
                    self.harness_status,
                    HarnessStatus::Thinking | HarnessStatus::Connecting
                ) {
                    if self.harness_status == HarnessStatus::Thinking {
                        self.cancel_requested_at = Some(Instant::now());
                    }
                    self.cancel_pending_permissions();
                    self.harness.send(HarnessCommand::Cancel);
                    self.set_toast("Stopping AI request...", ToastKind::Info);
                } else {
                    self.set_toast("No active AI request to stop", ToastKind::Info);
                }
            }
            KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.open_provider_picker();
            }
            KeyCode::Char('r') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.chat_messages.clear();
                self.thought_preview = None;
                self.cancel_pending_permissions();
                self.finalize_active_snapshot(false);
                self.active_turn_auto_approve = None;
                self.cancel_requested_at = None;
                self.harness.send(HarnessCommand::ResetSession);
                self.set_toast("Started a fresh AI session", ToastKind::Info);
            }
            KeyCode::F(5) => {
                self.cancel_pending_permissions();
                self.finalize_active_snapshot(false);
                self.active_turn_auto_approve = None;
                self.cancel_requested_at = None;
                self.harness.send(HarnessCommand::Connect);
                self.set_toast(
                    format!("Reconnecting {}...", self.harness.provider.display_name),
                    ToastKind::Info,
                );
            }
            KeyCode::PageUp => {
                if self.chat_auto_scroll {
                    self.chat_scroll = self.last_chat_max_scroll.get();
                    self.chat_auto_scroll = false;
                }
                self.chat_scroll = self.chat_scroll.saturating_sub(8);
            }
            KeyCode::PageDown => {
                if self.chat_auto_scroll {
                    self.chat_scroll = self.last_chat_max_scroll.get();
                    self.chat_auto_scroll = false;
                }
                let max = self.last_chat_max_scroll.get();
                self.chat_scroll = self.chat_scroll.saturating_add(8).min(max);
                if self.chat_scroll >= max {
                    self.chat_auto_scroll = true;
                }
            }
            KeyCode::Backspace => {
                self.chat_input.pop();
            }
            KeyCode::Enter => {
                self.send_chat_prompt();
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) && !c.is_control() => {
                self.chat_input.push(c);
            }
            _ => {}
        }
    }

    fn cancel_pending_permissions(&mut self) {
        while let Some(perm) = self.pending_permissions.pop_front() {
            self.harness.send(HarnessCommand::RespondPermission {
                request_id: perm.request_id,
                option_id: None,
            });
        }
    }

    fn approve_pending_permissions(&mut self) -> usize {
        let mut remaining = VecDeque::new();
        while let Some(perm) = self.pending_permissions.pop_front() {
            if let Some(chosen) = pick_allow_option(&perm.options, false) {
                self.harness.send(HarnessCommand::RespondPermission {
                    request_id: perm.request_id,
                    option_id: Some(chosen),
                });
            } else {
                remaining.push_back(perm);
            }
        }
        let left = remaining.len();
        self.pending_permissions = remaining;
        left
    }

    fn active_provider_key(&self) -> String {
        if BUILTIN_PROVIDERS.contains(&self.harness.provider.id.as_str()) {
            self.harness.provider.id.clone()
        } else {
            self.harness.provider.display_name.clone()
        }
    }

    pub fn toggle_auto_approve(&mut self) {
        let next = !self.harness.provider.auto_approve;
        self.set_active_auto_approve(next);
    }

    fn enable_auto_from_permission_prompt(&mut self) {
        self.set_active_auto_approve(true);
        if !self.pending_permissions.is_empty() {
            self.set_toast("Auto ON · prompt needs [n]", ToastKind::Warning);
        }
    }

    pub fn set_active_auto_approve(&mut self, enabled: bool) {
        let active_key = self.active_provider_key();
        self.session_auto_explicit
            .insert(canonical_provider_id(&active_key));
        self.project
            .config
            .ai
            .set_provider_auto_approve(&active_key, enabled);
        self.harness.provider.auto_approve = enabled;
        self.harness.send(HarnessCommand::SetAutoApprove(enabled));
        let unapprovable_left = if enabled {
            self.approve_pending_permissions()
        } else {
            0
        };
        let next_turn = self.harness.provider.protocol != ProviderProtocol::Acp
            && self.harness_status == HarnessStatus::Thinking;
        let is_codex = self.harness.provider.protocol == ProviderProtocol::CodexJsonl;

        if enabled {
            if unapprovable_left > 0 {
                self.set_toast("Auto ON · prompt needs [n]", ToastKind::Warning);
            } else if is_codex {
                let msg = if next_turn {
                    "Auto ON next turn (no sandbox)"
                } else {
                    "Auto ON (no sandbox) · ^P ^S saves"
                };
                self.set_toast(msg, ToastKind::Warning);
            } else {
                let msg = if next_turn {
                    "Auto ON (next turn) · ^P ^S saves"
                } else {
                    "Auto ON · ^P ^S saves"
                };
                self.set_toast(msg, ToastKind::Success);
            }
        } else {
            let msg = if next_turn {
                "Auto OFF (next turn)"
            } else {
                "Auto OFF"
            };
            self.set_toast(msg, ToastKind::Info);
        }
    }

    fn send_chat_prompt(&mut self) {
        let prompt = self.chat_input.trim().to_string();
        if prompt.is_empty() {
            return;
        }
        match &self.harness_status {
            HarnessStatus::Thinking => {
                self.set_toast(
                    "Wait for the current response or press Ctrl+X to stop",
                    ToastKind::Warning,
                );
                return;
            }
            HarnessStatus::Connecting => {
                self.set_toast(
                    "Still connecting to ACP harness — try again in a moment",
                    ToastKind::Warning,
                );
                return;
            }
            HarnessStatus::AuthRequired(_) => {
                self.set_toast(
                    "Authenticate in a terminal first, then press F5 to reconnect",
                    ToastKind::Warning,
                );
                return;
            }
            _ => {}
        }

        let Some(post) = self.selected_post().cloned() else {
            self.set_toast("Create or select a post first", ToastKind::Warning);
            return;
        };

        let disk_raw = fs::read_to_string(&post.path).unwrap_or_else(|_| post.raw.clone());
        self.snapshots
            .entry(post.path.clone())
            .or_default()
            .push(PostSnapshot {
                before_raw: disk_raw,
                after_raw: None,
            });
        self.active_turn_path = Some(post.path.clone());
        self.active_turn_auto_approve = Some(self.harness.provider.auto_approve);

        self.chat_input.clear();
        self.chat_messages.push(ChatMessage {
            role: ChatRole::User,
            content: prompt.clone(),
        });
        self.chat_auto_scroll = true;

        let schema = self.describe_frontmatter_schema();
        let context = PostContext {
            slug: post.slug,
            path: post.path,
            frontmatter_schema: schema,
            custom_instructions: self.project.config.ai.system_prompt.clone(),
        };

        self.harness.send(HarnessCommand::SendPrompt {
            text: prompt,
            context,
        });
    }

    fn describe_frontmatter_schema(&self) -> String {
        let fmt = match self.project.config.frontmatter.format {
            FrontmatterFormat::Yaml => "YAML delimited by ---",
            FrontmatterFormat::Toml => "TOML delimited by +++",
        };
        let mut lines = vec![format!(
            "Format: {fmt} (quote_strings: {:?})",
            self.project.config.frontmatter.quote_strings
        )];
        for f in &self.project.config.frontmatter.fields {
            lines.push(format!(
                "  - {}: {:?} (required={}, list_style={:?})",
                f.name, f.kind, f.required, f.style
            ));
        }
        lines.join("\n")
    }

    pub fn open_git_publish(&mut self) {
        self.git_generation = self.git_generation.wrapping_add(1);
        let gen_id = self.git_generation;
        if let Some(in_flight) = self.git_action_busy.clone() {
            // A previous commit/push is still running in the background; show busy state
            // and wait for its ActionFinished event instead of racing a concurrent write.
            self.modal = Modal::GitPublish(Box::new(GitPublishState {
                generation: gen_id,
                status: None,
                selected_idx: 0,
                editing_message: false,
                message_input: String::new(),
                message_cursor: 0,
                message_touched: false,
                busy: Some(in_flight),
                error: None,
            }));
            return;
        }
        self.modal = Modal::GitPublish(Box::new(GitPublishState {
            generation: gen_id,
            status: None,
            selected_idx: 0,
            editing_message: false,
            message_input: String::new(),
            message_cursor: 0,
            message_touched: false,
            busy: Some("Loading git status...".to_string()),
            error: None,
        }));
        self.spawn_git_status_load(gen_id);
    }

    fn spawn_git_status_load(&self, gen_id: u64) {
        let root = self.project.root.clone();
        let content_path = self.project.content_path();
        let tx = self.git_tx.clone();
        tokio::spawn(async move {
            let res = git::load_status(&root, &content_path)
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send((gen_id, GitEvent::StatusLoaded(res)));
        });
    }

    pub fn on_git_event(&mut self, gen_id: u64, event: GitEvent) {
        match event {
            GitEvent::StatusLoaded(res) => {
                let Modal::GitPublish(mut state) = self.modal.clone() else {
                    return;
                };
                if state.generation != gen_id || self.git_action_busy.is_some() {
                    return;
                }
                state.busy = None;
                match res {
                    Ok(mut status) => {
                        preserve_git_selections(state.status.as_ref(), &mut status);
                        let suggested = suggest_commit_message(
                            &status.files,
                            status.content_rel_prefix.as_deref(),
                        );
                        state.selected_idx = state
                            .selected_idx
                            .min(status.files.len().saturating_sub(1));
                        if !state.message_touched {
                            state.set_message(suggested);
                        }
                        if status.files.is_empty() {
                            state.editing_message = false;
                        }
                        state.status = Some(status);
                        state.error = None;
                    }
                    Err(err) => {
                        state.error = Some(err);
                    }
                }
                self.modal = Modal::GitPublish(state);
            }
            GitEvent::ActionFinished {
                committed,
                pushed,
                summary,
                refreshed,
                error,
            } => {
                self.git_action_busy = None;
                let has_open_modal = matches!(&self.modal, Modal::GitPublish(_));

                if let Some(err) = error {
                    let full_err = if committed {
                        format!("{summary}: {err}")
                    } else {
                        err
                    };
                    if has_open_modal {
                        if let Modal::GitPublish(mut state) = self.modal.clone() {
                            state.busy = None;
                            if let Some(mut st) = refreshed {
                                if !committed {
                                    preserve_git_selections(state.status.as_ref(), &mut st);
                                }
                                state.selected_idx =
                                    state.selected_idx.min(st.files.len().saturating_sub(1));
                                if committed {
                                    state.message_touched = false;
                                }
                                if committed || !state.message_touched {
                                    let suggested = suggest_commit_message(
                                        &st.files,
                                        st.content_rel_prefix.as_deref(),
                                    );
                                    state.set_message(suggested);
                                }
                                if st.files.is_empty() {
                                    state.editing_message = false;
                                }
                                state.status = Some(st);
                            }
                            state.error = Some(full_err);
                            self.modal = Modal::GitPublish(state);
                        }
                    } else {
                        self.set_toast(format!("Git failed: {full_err}"), ToastKind::Error);
                    }
                    return;
                }

                if pushed {
                    if has_open_modal {
                        self.modal = Modal::None;
                    }
                    self.set_toast(summary, ToastKind::Success);
                } else {
                    if has_open_modal
                        && let Modal::GitPublish(mut state) = self.modal.clone()
                    {
                        state.busy = None;
                        state.error = None;
                        state.message_touched = false;
                        if let Some(st) = refreshed {
                            state.selected_idx =
                                state.selected_idx.min(st.files.len().saturating_sub(1));
                            let suggested = suggest_commit_message(
                                &st.files,
                                st.content_rel_prefix.as_deref(),
                            );
                            state.set_message(suggested);
                            if st.files.is_empty() {
                                state.editing_message = false;
                            }
                            state.status = Some(st);
                        }
                        self.modal = Modal::GitPublish(state);
                    }
                    self.set_toast(summary, ToastKind::Success);
                }
            }
        }
    }

    fn handle_git_publish_key(&mut self, key: KeyEvent) {
        let Modal::GitPublish(mut state) = self.modal.clone() else {
            return;
        };

        if key.code == KeyCode::Esc {
            self.modal = Modal::None;
            return;
        }

        if state.busy.is_some() || self.git_action_busy.is_some() {
            return;
        }

        let has_files = state
            .status
            .as_ref()
            .is_some_and(|s| !s.files.is_empty());

        match key.code {
            KeyCode::Tab | KeyCode::BackTab if has_files => {
                state.editing_message = !state.editing_message;
                state.error = None;
            }
            KeyCode::Down if !state.editing_message && has_files => {
                let len = state.status.as_ref().map(|s| s.files.len()).unwrap_or(0);
                if len > 0 {
                    state.selected_idx = (state.selected_idx + 1) % len;
                }
            }
            KeyCode::Up if !state.editing_message && has_files => {
                let len = state.status.as_ref().map(|s| s.files.len()).unwrap_or(0);
                if len > 0 {
                    state.selected_idx = (state.selected_idx + len - 1) % len;
                }
            }
            KeyCode::PageDown if !state.editing_message && has_files => {
                let len = state.status.as_ref().map(|s| s.files.len()).unwrap_or(0);
                if len > 0 {
                    state.selected_idx = (state.selected_idx + 8).min(len - 1);
                }
            }
            KeyCode::PageUp if !state.editing_message && has_files => {
                state.selected_idx = state.selected_idx.saturating_sub(8);
            }
            KeyCode::Char('g') if !state.editing_message && has_files => {
                state.selected_idx = 0;
            }
            KeyCode::Char('G') if !state.editing_message && has_files => {
                let len = state.status.as_ref().map(|s| s.files.len()).unwrap_or(0);
                state.selected_idx = len.saturating_sub(1);
            }
            KeyCode::Char('j') if !state.editing_message && has_files => {
                let len = state.status.as_ref().map(|s| s.files.len()).unwrap_or(0);
                if len > 0 {
                    state.selected_idx = (state.selected_idx + 1) % len;
                }
            }
            KeyCode::Char('k') if !state.editing_message && has_files => {
                let len = state.status.as_ref().map(|s| s.files.len()).unwrap_or(0);
                if len > 0 {
                    state.selected_idx = (state.selected_idx + len - 1) % len;
                }
            }
            KeyCode::Char(' ') if !state.editing_message && has_files => {
                let mut err_msg = None;
                if let Some(status) = state.status.as_mut()
                    && let Some(file) = status.files.get_mut(state.selected_idx)
                {
                    if file.kind == GitFileKind::Unmerged {
                        err_msg = Some("Resolve merge conflicts before committing.".to_string());
                    } else {
                        file.selected = !file.selected;
                    }
                }
                state.error = err_msg;
                state.refresh_suggested_message();
            }
            KeyCode::Char('a') if !state.editing_message && has_files => {
                if let Some(status) = state.status.as_mut() {
                    let all_non_internal_selected = status
                        .files
                        .iter()
                        .filter(|f| !f.is_galley_internal && f.kind != GitFileKind::Unmerged)
                        .all(|f| f.selected);
                    for f in &mut status.files {
                        if f.kind == GitFileKind::Unmerged || f.is_galley_internal {
                            continue;
                        }
                        f.selected = !all_non_internal_selected;
                    }
                }
                state.error = None;
                state.refresh_suggested_message();
            }
            KeyCode::Char('r')
                if !state.editing_message && !key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                state.busy = Some("Refreshing git status...".to_string());
                state.error = None;
                let gen_id = state.generation;
                self.modal = Modal::GitPublish(state);
                self.spawn_git_status_load(gen_id);
                return;
            }
            KeyCode::Left if state.editing_message => {
                state.message_cursor = state.message_cursor.saturating_sub(1);
            }
            KeyCode::Right if state.editing_message => {
                let len = state.message_input.chars().count();
                state.message_cursor = (state.message_cursor + 1).min(len);
            }
            KeyCode::Home if state.editing_message => {
                state.message_cursor = 0;
            }
            KeyCode::End if state.editing_message => {
                state.message_cursor = state.message_input.chars().count();
            }
            KeyCode::Char('u')
                if state.editing_message && key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                state.set_message(String::new());
                state.message_touched = true;
                state.error = None;
            }
            KeyCode::Backspace if state.editing_message => {
                state.backspace();
                state.error = None;
            }
            KeyCode::Delete if state.editing_message => {
                state.delete_forward();
                state.error = None;
            }
            KeyCode::Char('s') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.trigger_git_publish(&mut state, false);
            }
            KeyCode::Enter => {
                self.trigger_git_publish(&mut state, true);
            }
            KeyCode::Char(c)
                if state.editing_message
                    && !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !c.is_control() =>
            {
                state.insert_char(c);
                state.error = None;
            }
            _ => {}
        }

        self.modal = Modal::GitPublish(state);
    }

    fn trigger_git_publish(&mut self, state: &mut GitPublishState, push_after: bool) {
        if let Some(in_flight) = &self.git_action_busy {
            state.busy = Some(in_flight.clone());
            return;
        }
        let Some(status) = state.status.clone() else {
            state.error = Some("Git status is not available.".to_string());
            return;
        };

        if status.is_detached {
            state.error =
                Some("Cannot commit or push from a detached HEAD. Check out a branch first.".into());
            return;
        }
        if status.has_unmerged || status.in_merge_or_rebase {
            state.error = Some(
                "Repository has an unfinished merge or rebase. Finish it in your terminal first."
                    .into(),
            );
            return;
        }

        let selected_files: Vec<GitChangedFile> = status
            .files
            .iter()
            .filter(|f| f.selected)
            .cloned()
            .collect();

        if push_after && status.upstream.is_none() && status.default_remote.is_none() {
            state.error = Some(
                "No git remote configured. Use Ctrl+S to commit locally or add an origin remote."
                    .into(),
            );
            return;
        }

        // Push-only path: no files checked, but local branch has commits ready to push.
        if selected_files.is_empty() {
            if push_after && status.can_push_existing_commits() {
                state.error = None;
                let target = status
                    .upstream
                    .clone()
                    .or_else(|| {
                        status
                            .default_remote
                            .as_ref()
                            .map(|r| format!("{r}/{}", status.branch))
                    })
                    .unwrap_or_else(|| "remote".to_string());
                let busy_msg = format!("Pushing to {target}...");
                state.busy = Some(busy_msg.clone());
                self.git_action_busy = Some(busy_msg);
                let gen_id = state.generation;
                let tx = self.git_tx.clone();
                let root = self.project.root.clone();
                let content_path = self.project.content_path();
                tokio::spawn(async move {
                    match git::push_branch(&status).await {
                        Ok(dest) => {
                            let refreshed = git::load_status(&root, &content_path).await.ok();
                            let summary = if status.ahead > 0 {
                                let plural = if status.ahead == 1 { "" } else { "s" };
                                format!("Pushed {} commit{plural} to {dest}", status.ahead)
                            } else {
                                format!("Pushed branch '{}' to {dest}", status.branch)
                            };
                            let _ = tx.send((
                                gen_id,
                                GitEvent::ActionFinished {
                                    committed: false,
                                    pushed: true,
                                    summary,
                                    refreshed,
                                    error: None,
                                },
                            ));
                        }
                        Err(err) => {
                            let refreshed = git::load_status(&root, &content_path).await.ok();
                            let _ = tx.send((
                                gen_id,
                                GitEvent::ActionFinished {
                                    committed: false,
                                    pushed: false,
                                    summary: String::new(),
                                    refreshed,
                                    error: Some(err.to_string()),
                                },
                            ));
                        }
                    }
                });
                return;
            }
            if status.files.is_empty() {
                if status.can_push_existing_commits() {
                    state.error = Some(
                        "Working tree is clean. Press Enter to push existing commits.".to_string(),
                    );
                } else {
                    state.error = Some("Nothing to commit or push.".to_string());
                }
            } else {
                state.error = Some("Select at least one file with Space to commit.".to_string());
            }
            return;
        }

        let commit_msg = state.message_input.trim().to_string();
        if commit_msg.is_empty() {
            state.editing_message = true;
            state.error = Some("Enter a commit message before committing.".to_string());
            return;
        }

        state.error = None;
        let busy_msg = if push_after {
            "Committing and pushing...".to_string()
        } else {
            "Committing...".to_string()
        };
        state.busy = Some(busy_msg.clone());
        self.git_action_busy = Some(busy_msg);

        let gen_id = state.generation;
        let tx = self.git_tx.clone();
        let root = self.project.root.clone();
        let content_path = self.project.content_path();

        tokio::spawn(async move {
            let sha = match git::commit_files(
                &status.repo_root,
                &status.files,
                &selected_files,
                &commit_msg,
            )
            .await
            {
                Ok(sha) => sha,
                Err(err) => {
                    let refreshed = git::load_status(&root, &content_path).await.ok();
                    let _ = tx.send((
                        gen_id,
                        GitEvent::ActionFinished {
                            committed: false,
                            pushed: false,
                            summary: String::new(),
                            refreshed,
                            error: Some(err.to_string()),
                        },
                    ));
                    return;
                }
            };

            if !push_after {
                let refreshed = git::load_status(&root, &content_path).await.ok();
                let _ = tx.send((
                    gen_id,
                    GitEvent::ActionFinished {
                        committed: true,
                        pushed: false,
                        summary: format!("Committed {sha} locally (press Enter to push)"),
                        refreshed,
                        error: None,
                    },
                ));
                return;
            }

            let push_status = git::load_status(&root, &content_path)
                .await
                .unwrap_or(status);
            match git::push_branch(&push_status).await {
                Ok(dest) => {
                    let refreshed = git::load_status(&root, &content_path).await.ok();
                    let _ = tx.send((
                        gen_id,
                        GitEvent::ActionFinished {
                            committed: true,
                            pushed: true,
                            summary: format!("Committed {sha} and pushed to {dest}"),
                            refreshed,
                            error: None,
                        },
                    ));
                }
                Err(err) => {
                    let refreshed = git::load_status(&root, &content_path).await.ok();
                    let _ = tx.send((
                        gen_id,
                        GitEvent::ActionFinished {
                            committed: true,
                            pushed: false,
                            summary: format!("Committed {sha}, but push failed"),
                            refreshed,
                            error: Some(err.to_string()),
                        },
                    ));
                }
            }
        });
    }

    pub fn open_trash_modal(&mut self) {
        match list_trashed_posts(&self.project.root, &self.project.config) {
            Ok(items) => {
                let preview_text = items
                    .first()
                    .map(|item| load_trashed_preview(&self.project.root, item))
                    .unwrap_or_default();
                self.modal = Modal::Trash(Box::new(TrashModalState {
                    items,
                    selected: 0,
                    preview_text,
                    preview_scroll: 0,
                    confirm: TrashConfirm::None,
                    error: None,
                }));
            }
            Err(err) => {
                self.set_toast(format!("Failed to read trash: {err}"), ToastKind::Error);
            }
        }
    }

    fn reload_trash_preview(&self, state: &mut TrashModalState) {
        state.preview_scroll = 0;
        state.preview_text = state
            .items
            .get(state.selected)
            .map(|item| load_trashed_preview(&self.project.root, item))
            .unwrap_or_default();
    }

    fn refresh_trash_items(&self, state: &mut TrashModalState) {
        if let Ok(fresh) = list_trashed_posts(&self.project.root, &self.project.config) {
            state.items = fresh;
            if state.selected >= state.items.len() {
                state.selected = state.items.len().saturating_sub(1);
            }
            self.reload_trash_preview(state);
        }
    }

    fn handle_trash_key(&mut self, key: KeyEvent) {
        let Modal::Trash(mut state) = self.modal.clone() else {
            return;
        };

        if state.confirm != TrashConfirm::None {
            if key.modifiers.contains(KeyModifiers::CONTROL) {
                return;
            }
            match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    match state.confirm {
                        TrashConfirm::DeleteOne => {
                            if let Some(item) = state.items.get(state.selected).cloned() {
                                match permanently_delete_trashed(&self.project.root, &item) {
                                    Ok(()) => {
                                        state.items.remove(state.selected);
                                        if state.selected >= state.items.len() {
                                            state.selected = state.items.len().saturating_sub(1);
                                        }
                                        self.reload_trash_preview(&mut state);
                                        state.confirm = TrashConfirm::None;
                                        state.error = None;
                                        self.set_toast(
                                            format!("Permanently deleted '{}'", item.slug),
                                            ToastKind::Info,
                                        );
                                    }
                                    Err(err) => {
                                        state.confirm = TrashConfirm::None;
                                        self.refresh_trash_items(&mut state);
                                        state.error = Some(err.to_string());
                                    }
                                }
                            } else {
                                state.confirm = TrashConfirm::None;
                            }
                        }
                        TrashConfirm::EmptyAll => match empty_trash(&self.project.root) {
                            Ok(count) => {
                                let plural = if count == 1 { "" } else { "s" };
                                self.modal = Modal::None;
                                self.set_toast(
                                    format!(
                                        "Emptied trash ({count} post{plural} permanently deleted)"
                                    ),
                                    ToastKind::Info,
                                );
                                return;
                            }
                            Err(err) => {
                                state.confirm = TrashConfirm::None;
                                self.refresh_trash_items(&mut state);
                                state.error = Some(err.to_string());
                            }
                        },
                        TrashConfirm::None => {}
                    }
                    self.modal = Modal::Trash(state);
                    return;
                }
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                    state.confirm = TrashConfirm::None;
                    state.error = None;
                    self.modal = Modal::Trash(state);
                    return;
                }
                _ => return,
            }
        }

        let max_preview = self.max_trash_preview_scroll.get();
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('T') => {
                self.modal = Modal::None;
                return;
            }
            KeyCode::Down | KeyCode::Char('j') if !state.items.is_empty() => {
                let next = (state.selected + 1).min(state.items.len() - 1);
                if next != state.selected {
                    state.selected = next;
                    self.reload_trash_preview(&mut state);
                    state.error = None;
                }
            }
            KeyCode::Up | KeyCode::Char('k') if !state.items.is_empty() => {
                let prev = state.selected.saturating_sub(1);
                if prev != state.selected {
                    state.selected = prev;
                    self.reload_trash_preview(&mut state);
                    state.error = None;
                }
            }
            KeyCode::Char('g') if !state.items.is_empty() => {
                if state.selected != 0 {
                    state.selected = 0;
                    self.reload_trash_preview(&mut state);
                }
                state.error = None;
            }
            KeyCode::Char('G') if !state.items.is_empty() => {
                let last = state.items.len() - 1;
                if state.selected != last {
                    state.selected = last;
                    self.reload_trash_preview(&mut state);
                }
                state.error = None;
            }
            KeyCode::PageDown if !state.items.is_empty() => {
                state.preview_scroll = state.preview_scroll.saturating_add(10).min(max_preview);
            }
            KeyCode::PageUp if !state.items.is_empty() => {
                state.preview_scroll = state.preview_scroll.saturating_sub(10);
            }
            KeyCode::Char('d')
                if key.modifiers.contains(KeyModifiers::CONTROL) && !state.items.is_empty() =>
            {
                state.preview_scroll = state.preview_scroll.saturating_add(10).min(max_preview);
            }
            KeyCode::Char('u')
                if key.modifiers.contains(KeyModifiers::CONTROL) && !state.items.is_empty() =>
            {
                state.preview_scroll = state.preview_scroll.saturating_sub(10);
            }
            KeyCode::Enter | KeyCode::Char('r') if !state.items.is_empty() => {
                if let Some(item) = state.items.get(state.selected).cloned() {
                    let content_dir = self.project.content_path();
                    match restore_trashed_post(&self.project.root, &content_dir, &item) {
                        Ok(restored_path) => {
                            self.reload_posts(Some(&restored_path));
                            self.preview_scroll = 0;
                            state.items.remove(state.selected);
                            if state.selected >= state.items.len() {
                                state.selected = state.items.len().saturating_sub(1);
                            }
                            self.reload_trash_preview(&mut state);
                            state.error = None;
                            let rel = restored_path
                                .strip_prefix(&self.project.root)
                                .unwrap_or(&restored_path)
                                .display()
                                .to_string();
                            let hidden_note = if !self.filter_query.is_empty()
                                && self.selected_post().is_none_or(|p| p.path != restored_path)
                            {
                                " (hidden by '/' filter)"
                            } else {
                                ""
                            };
                            self.set_toast(
                                format!("Restored to {rel}{hidden_note}"),
                                ToastKind::Success,
                            );
                            if state.items.is_empty() {
                                self.modal = Modal::None;
                                return;
                            }
                        }
                        Err(err) => {
                            self.refresh_trash_items(&mut state);
                            state.error = Some(err.to_string());
                        }
                    }
                }
            }
            KeyCode::Char('d') | KeyCode::Delete
                if !key.modifiers.contains(KeyModifiers::CONTROL) && !state.items.is_empty() =>
            {
                state.confirm = TrashConfirm::DeleteOne;
                state.error = None;
            }
            KeyCode::Char('X') if !state.items.is_empty() => {
                self.refresh_trash_items(&mut state);
                if !state.items.is_empty() {
                    state.confirm = TrashConfirm::EmptyAll;
                    state.error = None;
                }
            }
            _ => {}
        }

        self.modal = Modal::Trash(state);
    }

    pub fn open_provider_picker(&mut self) {
        let providers = self.project.config.ai.list_providers();
        let active_id = self.harness.provider.id.clone();
        let selected = providers
            .iter()
            .position(|p| p.id == active_id)
            .unwrap_or(0);
        let model_input = providers
            .get(selected)
            .and_then(|p| p.model.clone())
            .unwrap_or_default();
        let model_cursor = model_input.chars().count();
        let auto_approve_touched = vec![false; providers.len()];
        self.modal = Modal::ProviderPicker(ProviderPickerState {
            providers,
            selected,
            editing_model: false,
            model_input,
            model_cursor,
            auto_approve_touched,
            error: None,
        });
    }

    fn handle_provider_picker_key(&mut self, key: KeyEvent) {
        let Modal::ProviderPicker(mut picker) = self.modal.clone() else {
            return;
        };

        match key.code {
            KeyCode::Esc => {
                self.modal = Modal::None;
                return;
            }
            KeyCode::Tab | KeyCode::BackTab => {
                picker.editing_model = !picker.editing_model;
                picker.error = None;
            }
            KeyCode::Char('y') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                picker.toggle_selected_auto();
                picker.error = None;
            }
            KeyCode::Char(' ') if !picker.editing_model => {
                picker.toggle_selected_auto();
                picker.error = None;
            }
            KeyCode::Char('a')
                if !picker.editing_model && !key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                picker.toggle_all_auto();
                picker.error = None;
            }
            KeyCode::Down if !picker.editing_model => {
                if !picker.providers.is_empty() {
                    picker.selected = (picker.selected + 1) % picker.providers.len();
                    let next_model = picker.providers[picker.selected]
                        .model
                        .clone()
                        .unwrap_or_default();
                    picker.set_model_input(next_model);
                    picker.error = None;
                }
            }
            KeyCode::Up if !picker.editing_model => {
                if !picker.providers.is_empty() {
                    picker.selected =
                        (picker.selected + picker.providers.len() - 1) % picker.providers.len();
                    let next_model = picker.providers[picker.selected]
                        .model
                        .clone()
                        .unwrap_or_default();
                    picker.set_model_input(next_model);
                    picker.error = None;
                }
            }
            KeyCode::Char('j') if !picker.editing_model => {
                if !picker.providers.is_empty() {
                    picker.selected = (picker.selected + 1) % picker.providers.len();
                    let next_model = picker.providers[picker.selected]
                        .model
                        .clone()
                        .unwrap_or_default();
                    picker.set_model_input(next_model);
                    picker.error = None;
                }
            }
            KeyCode::Char('k') if !picker.editing_model => {
                if !picker.providers.is_empty() {
                    picker.selected =
                        (picker.selected + picker.providers.len() - 1) % picker.providers.len();
                    let next_model = picker.providers[picker.selected]
                        .model
                        .clone()
                        .unwrap_or_default();
                    picker.set_model_input(next_model);
                    picker.error = None;
                }
            }
            KeyCode::Left if picker.editing_model => {
                picker.model_cursor = picker.model_cursor.saturating_sub(1);
            }
            KeyCode::Right if picker.editing_model => {
                let len = picker.model_input.chars().count();
                picker.model_cursor = (picker.model_cursor + 1).min(len);
            }
            KeyCode::Home if picker.editing_model => {
                picker.model_cursor = 0;
            }
            KeyCode::End if picker.editing_model => {
                picker.model_cursor = picker.model_input.chars().count();
            }
            KeyCode::Char('u')
                if picker.editing_model && key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                picker.set_model_input(String::new());
                picker.error = None;
            }
            KeyCode::Backspace if picker.editing_model => {
                picker.backspace();
                picker.error = None;
            }
            KeyCode::Delete if picker.editing_model => {
                picker.delete_forward();
                picker.error = None;
            }
            KeyCode::Char('s') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(chosen) = picker.providers.get(picker.selected).cloned() {
                    if !chosen.installed {
                        picker.error = Some(format!(
                            "'{}' was not found on PATH. Install it or pick another provider.",
                            chosen.command
                        ));
                        self.modal = Modal::ProviderPicker(picker);
                        return;
                    }
                    let model = Some(picker.model_input.trim().to_string())
                        .filter(|m| !m.is_empty());
                    let target_key = if BUILTIN_PROVIDERS.contains(&chosen.id.as_str()) {
                        chosen.id.as_str()
                    } else {
                        chosen.display_name.as_str()
                    };
                    let auto_updates = picker.touched_auto_updates();
                    if let Err(err) = self.switch_provider_inner(
                        target_key,
                        model,
                        chosen.auto_approve,
                        &auto_updates,
                        true,
                    ) {
                        picker.error = Some(err.to_string());
                        self.modal = Modal::ProviderPicker(picker);
                        return;
                    }
                    self.modal = Modal::None;
                    return;
                }
            }
            KeyCode::Enter => {
                if let Some(chosen) = picker.providers.get(picker.selected).cloned() {
                    if !chosen.installed {
                        picker.error = Some(format!(
                            "'{}' was not found on PATH. Install it or pick another provider.",
                            chosen.command
                        ));
                        self.modal = Modal::ProviderPicker(picker);
                        return;
                    }
                    let model = Some(picker.model_input.trim().to_string())
                        .filter(|m| !m.is_empty());
                    let target_key = if BUILTIN_PROVIDERS.contains(&chosen.id.as_str()) {
                        chosen.id.as_str()
                    } else {
                        chosen.display_name.as_str()
                    };
                    let auto_updates = picker.touched_auto_updates();
                    let _ = self.switch_provider_inner(
                        target_key,
                        model,
                        chosen.auto_approve,
                        &auto_updates,
                        false,
                    );
                    self.modal = Modal::None;
                    return;
                }
            }
            KeyCode::Char(c)
                if picker.editing_model
                    && !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !c.is_control() =>
            {
                picker.insert_char(c);
                picker.error = None;
            }
            _ => {}
        }

        self.modal = Modal::ProviderPicker(picker);
    }

    #[cfg(test)]
    pub fn switch_provider(
        &mut self,
        provider_id: &str,
        model: Option<String>,
        auto_approve: bool,
        persist_to_config: bool,
    ) -> Result<()> {
        let updates = [(provider_id.to_string(), auto_approve)];
        self.switch_provider_inner(provider_id, model, auto_approve, &updates, persist_to_config)
    }

    fn switch_provider_inner(
        &mut self,
        provider_id: &str,
        model: Option<String>,
        chosen_auto_approve: bool,
        auto_updates: &[(String, bool)],
        persist_to_config: bool,
    ) -> Result<()> {
        let target_canon = canonical_provider_id(provider_id);
        let target_key = if BUILTIN_PROVIDERS.contains(&target_canon.as_str()) {
            target_canon.as_str()
        } else {
            provider_id.trim()
        };
        let normalized_model = model
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty());

        // Prepare candidate session config and persist BEFORE shutting down the active
        // harness so a failed disk write never kills the running backend or mutates in-memory state.
        let mut next_session_ai = self.project.config.ai.clone();
        for (key, enabled) in auto_updates {
            next_session_ai.set_provider_auto_approve(key, *enabled);
        }
        next_session_ai.set_active_provider(target_key, ModelUpdate::Set(normalized_model.clone()));
        let next_resolved = next_session_ai.active_provider();

        let target_in_updates = auto_updates
            .iter()
            .any(|(k, _)| canonical_provider_id(k) == target_canon);

        if persist_to_config {
            // Re-read on-disk `[ai]` so external edits, CLI overrides, and session-only `--auto`
            // are never clobbered or leaked onto disk.
            let disk_raw = fs::read_to_string(&self.project.config_path)
                .with_context(|| format!("Failed to read {}", self.project.config_path.display()))?;
            let disk_cfg: GalleyConfig = toml::from_str(&disk_raw)
                .with_context(|| format!("Failed to parse {}", self.project.config_path.display()))?;
            let mut next_persisted_ai = disk_cfg.ai;
            next_persisted_ai.set_active_provider(target_key, ModelUpdate::Set(normalized_model));
            for (key, enabled) in auto_updates {
                next_persisted_ai.set_provider_auto_approve(key, *enabled);
            }
            // If the user previously toggled the active provider via Ctrl+Y (without `--auto`) and
            // opened Ctrl+P -> Ctrl+S without re-toggling it, persist that explicit toggle too.
            if !target_in_updates
                && (!self.session_auto_from_cli
                    || self.session_auto_explicit.contains(&target_canon))
            {
                next_persisted_ai.set_provider_auto_approve(target_key, chosen_auto_approve);
            }
            patch_ai_config_in_toml(&self.project.config_path, &next_persisted_ai)?;
        }

        for (key, _) in auto_updates {
            self.session_auto_explicit
                .insert(canonical_provider_id(key));
        }

        let model_label = next_resolved
            .model
            .as_deref()
            .map(|m| format!(" ({m})"))
            .unwrap_or_default();
        let auto_label = if next_resolved.auto_approve {
            " · auto"
        } else {
            ""
        };
        let is_codex = next_resolved.protocol == ProviderProtocol::CodexJsonl;
        let codex_enabled_in_batch = auto_updates
            .iter()
            .any(|(k, enabled)| *enabled && canonical_provider_id(k) == "codex");

        // If the active provider and effective model are unchanged, keep the live session and chat intact
        // and apply any auto_approve change live without restarting the harness.
        let same_backend = self.harness.provider.id == next_resolved.id
            && self.harness.provider.model == next_resolved.model
            && self.harness.provider.command == next_resolved.command
            && self.harness.provider.args == next_resolved.args;
        if same_backend {
            let auto_changed = self.harness.provider.auto_approve != next_resolved.auto_approve;
            self.project.config.ai = next_session_ai;
            if auto_changed {
                self.harness.provider.auto_approve = next_resolved.auto_approve;
                self.harness
                    .send(HarnessCommand::SetAutoApprove(next_resolved.auto_approve));
                if next_resolved.auto_approve {
                    self.approve_pending_permissions();
                }
            }
            let next_turn = self.harness.provider.protocol != ProviderProtocol::Acp
                && self.harness_status == HarnessStatus::Thinking;
            let batch_count = auto_updates.len();
            let (msg, kind) = if batch_count > 1 {
                if codex_enabled_in_batch {
                    let m = if persist_to_config {
                        format!("Saved {batch_count} auto (Codex no sandbox)")
                    } else {
                        format!("Updated {batch_count} auto (Codex no sandbox)")
                    };
                    (m, ToastKind::Warning)
                } else {
                    let m = if persist_to_config {
                        format!("Saved auto for {batch_count} providers")
                    } else {
                        format!("Updated auto for {batch_count} providers")
                    };
                    (m, ToastKind::Success)
                }
            } else if auto_changed {
                if next_resolved.auto_approve {
                    if is_codex {
                        let m = match (next_turn, persist_to_config) {
                            (true, true) => "Auto ON next turn (no sandbox, saved)".to_string(),
                            (true, false) => "Auto ON next turn (no sandbox)".to_string(),
                            (false, true) => "Auto ON (no sandbox, saved)".to_string(),
                            (false, false) => "Auto ON (no sandbox)".to_string(),
                        };
                        (m, ToastKind::Warning)
                    } else {
                        let m = match (next_turn, persist_to_config) {
                            (true, true) => "Auto ON next turn (saved)".to_string(),
                            (true, false) => "Auto ON (next turn)".to_string(),
                            (false, true) => "Auto ON (saved)".to_string(),
                            (false, false) => "Auto ON".to_string(),
                        };
                        (m, ToastKind::Success)
                    }
                } else {
                    let m = match (next_turn, persist_to_config) {
                        (true, true) => "Auto OFF next turn (saved)".to_string(),
                        (true, false) => "Auto OFF (next turn)".to_string(),
                        (false, true) => "Auto OFF (saved)".to_string(),
                        (false, false) => "Auto OFF".to_string(),
                    };
                    (m, ToastKind::Info)
                }
            } else if batch_count == 1 && !target_in_updates {
                if codex_enabled_in_batch {
                    let m = if persist_to_config {
                        "Saved Codex auto (no sandbox)".to_string()
                    } else {
                        "Codex auto ON (no sandbox)".to_string()
                    };
                    (m, ToastKind::Warning)
                } else {
                    let m = if persist_to_config {
                        "Saved provider auto setting".to_string()
                    } else {
                        "Updated provider auto setting".to_string()
                    };
                    (m, ToastKind::Success)
                }
            } else if persist_to_config {
                (
                    format!("Saved {}{model_label}{auto_label}", next_resolved.id),
                    ToastKind::Info,
                )
            } else {
                (
                    format!("Using {}{model_label}{auto_label}", next_resolved.id),
                    ToastKind::Info,
                )
            };
            self.set_toast(msg, kind);
            return Ok(());
        }

        // Shut down previous harness cleanly and finalize any in-flight snapshot
        self.cancel_pending_permissions();
        self.finalize_active_snapshot(false);
        self.active_turn_auto_approve = None;
        self.cancel_requested_at = None;
        self.thought_preview = None;
        self.harness.send(HarnessCommand::Shutdown);

        self.project.config.ai = next_session_ai;

        let next_gen = self.harness.generation.wrapping_add(1);
        self.last_agent_name = next_resolved.display_name.clone();
        self.harness = HarnessHandle::spawn(
            self.project.root.clone(),
            next_resolved.clone(),
            next_gen,
            self.harness_tx.clone(),
        );
        self.harness_status = HarnessStatus::Disconnected;
        self.chat_messages.clear();

        if self.chat_open {
            self.harness.send(HarnessCommand::Connect);
        }

        let saved_note = if persist_to_config { " (saved)" } else { "" };
        let (msg, kind) = if (is_codex && next_resolved.auto_approve) || codex_enabled_in_batch {
            (
                format!(
                    "Switched to {}{model_label} · auto (no sandbox){saved_note}",
                    next_resolved.id
                ),
                ToastKind::Warning,
            )
        } else {
            (
                format!(
                    "Switched to {}{model_label}{auto_label}{saved_note}",
                    next_resolved.display_name
                ),
                ToastKind::Success,
            )
        };
        self.set_toast(msg, kind);
        Ok(())
    }

    fn toggle_or_focus_chat_drawer(&mut self) {
        if self.chat_open && !self.pending_permissions.is_empty() && self.focus != FocusPane::Chat {
            // Focus the drawer first if an approval prompt is waiting so the user sees it.
            self.focus = FocusPane::Chat;
            return;
        }
        self.chat_open = !self.chat_open;
        if self.chat_open {
            self.focus = FocusPane::Chat;
            if matches!(
                self.harness_status,
                HarnessStatus::Disconnected
                    | HarnessStatus::Error(_)
                    | HarnessStatus::AuthRequired(_)
            ) {
                self.harness.send(HarnessCommand::Connect);
            }
        } else if self.focus == FocusPane::Chat {
            self.focus = FocusPane::Preview;
        }
    }

    fn toggle_preview_server(&mut self) {
        if self.preview.is_active() {
            self.preview.stop();
            self.pending_browser_open = None;
            self.set_toast("Stopped preview server", ToastKind::Info);
        } else {
            match self.preview.start(
                self.project.root.clone(),
                &self.project.config.preview,
                self.preview_tx.clone(),
            ) {
                Ok(()) => self.set_toast(
                    format!("Starting '{}'...", self.project.config.preview.command),
                    ToastKind::Info,
                ),
                Err(err) => self.set_toast(err.to_string(), ToastKind::Error),
            }
        }
    }

    fn open_selected_in_browser(&mut self) {
        let Some(post) = self.selected_post() else {
            self.set_toast("No post selected", ToastKind::Warning);
            return;
        };
        let slug = post.slug.clone();

        match self.preview.status {
            PreviewStatus::Running { port } => {
                self.open_post_url(&slug, port);
            }
            PreviewStatus::Starting => {
                self.pending_browser_open = Some((slug, Instant::now()));
                self.set_toast(
                    "Waiting for dev server port, will open browser...",
                    ToastKind::Info,
                );
            }
            PreviewStatus::Stopped | PreviewStatus::Failed(_) => {
                match self.preview.start(
                    self.project.root.clone(),
                    &self.project.config.preview,
                    self.preview_tx.clone(),
                ) {
                    Ok(()) => {
                        self.pending_browser_open = Some((slug, Instant::now()));
                        self.set_toast(
                            "Starting dev server — browser will open once ready...",
                            ToastKind::Info,
                        );
                    }
                    Err(err) => self.set_toast(err.to_string(), ToastKind::Error),
                }
            }
        }
    }

    fn open_post_url(&mut self, slug: &str, port: u16) {
        let url = self.project.preview_url_for(slug, port);
        match open_in_browser(&url) {
            Ok(()) => self.set_toast(format!("Opened {url}"), ToastKind::Success),
            Err(err) => self.set_toast(err.to_string(), ToastKind::Error),
        }
    }

    fn finalize_active_snapshot(&mut self, notify_on_change: bool) {
        let Some(path) = self.active_turn_path.take() else {
            return;
        };
        self.reload_post_by_path(&path);
        if let Some(post) = self.posts.iter().find(|p| p.path == path) {
            let slug = post.slug.clone();
            let current_raw = post.raw.clone();
            if let Some(stack) = self.snapshots.get_mut(&path)
                && let Some(top) = stack.last_mut()
            {
                if current_raw != top.before_raw {
                    top.after_raw = Some(current_raw);
                    if notify_on_change {
                        self.set_toast(
                            format!("AI updated {slug} — press [v] for diff or [u] to revert"),
                            ToastKind::Success,
                        );
                    }
                } else {
                    stack.pop();
                }
            }
        }
    }

    fn prompt_revert_selected(&mut self) {
        let Some(post) = self.selected_post().cloned() else {
            self.set_toast("No post selected", ToastKind::Warning);
            return;
        };
        if self.harness_status == HarnessStatus::Thinking
            && self.active_turn_path.as_deref() == Some(post.path.as_path())
        {
            self.set_toast(
                "Wait for AI turn to finish (or press Ctrl+X in chat) before reverting",
                ToastKind::Warning,
            );
            return;
        }
        let Some(snap) = self.snapshots.get(&post.path).and_then(|s| s.last()) else {
            self.set_toast("No AI snapshot to revert for this post", ToastKind::Info);
            return;
        };
        let disk_raw = fs::read_to_string(&post.path).unwrap_or_else(|_| post.raw.clone());
        let edited_after_ai = match snap.after_raw.as_deref() {
            Some(after) => disk_raw != after,
            None => disk_raw != snap.before_raw,
        };
        self.modal = Modal::ConfirmRevert {
            path: post.path,
            slug: post.slug,
            edited_after_ai,
        };
    }

    fn execute_revert_snapshot(&mut self, path: &Path, slug: &str) {
        let Some(stack) = self.snapshots.get_mut(path) else {
            return;
        };
        let Some(snap) = stack.pop() else {
            return;
        };

        match write_file_atomic(path, &snap.before_raw) {
            Ok(()) => {
                self.reload_post_by_path(path);
                let remaining = self.snapshots.get(path).map(|s| s.len()).unwrap_or(0);
                let msg = if remaining > 0 {
                    format!("Reverted last AI turn on {slug} ({remaining} older snapshot(s) left)")
                } else {
                    format!("Reverted last AI turn on {slug}")
                };
                self.set_toast(msg, ToastKind::Success);
            }
            Err(err) => {
                self.snapshots.entry(path.to_path_buf()).or_default().push(snap);
                self.set_toast(format!("Failed to revert: {err}"), ToastKind::Error);
            }
        }
    }

    fn confirm_delete_post(&mut self, path: &Path, slug: &str) {
        let title = self
            .posts
            .iter()
            .find(|p| p.path == path)
            .map(|p| p.title())
            .unwrap_or_else(|| slug.to_string());
        let content_dir = self.project.content_path();
        match trash_post(&self.project.root, &content_dir, path, slug, &title) {
            Ok(_) => {
                self.snapshots.remove(path);
                self.reload_posts(None);
                self.preview_scroll = 0;
                self.set_toast(
                    format!("Moved '{slug}' to trash (press T to view or restore)"),
                    ToastKind::Info,
                );
            }
            Err(err) => self.set_toast(err.to_string(), ToastKind::Error),
        }
    }

    fn select_next_post(&mut self) {
        if self.filtered_indices.is_empty() {
            return;
        }
        let next = (self.selected_idx + 1).min(self.filtered_indices.len() - 1);
        if next != self.selected_idx {
            self.selected_idx = next;
            self.list_state.select(Some(next));
            self.preview_scroll = 0;
        }
    }

    fn select_prev_post(&mut self) {
        if self.filtered_indices.is_empty() {
            return;
        }
        let prev = self.selected_idx.saturating_sub(1);
        if prev != self.selected_idx {
            self.selected_idx = prev;
            self.list_state.select(Some(prev));
            self.preview_scroll = 0;
        }
    }

    fn cycle_focus(&mut self) {
        self.focus = match self.focus {
            FocusPane::Posts => FocusPane::Preview,
            FocusPane::Preview => {
                if self.chat_open {
                    FocusPane::Chat
                } else {
                    FocusPane::Posts
                }
            }
            FocusPane::Chat => FocusPane::Posts,
        };
    }

    fn cycle_focus_reverse(&mut self) {
        self.focus = match self.focus {
            FocusPane::Posts => {
                if self.chat_open {
                    FocusPane::Chat
                } else {
                    FocusPane::Preview
                }
            }
            FocusPane::Preview => FocusPane::Posts,
            FocusPane::Chat => FocusPane::Preview,
        };
    }

    pub fn quit(&mut self) {
        self.preview.stop_sync();
        self.harness.send(HarnessCommand::Shutdown);
        self.should_quit = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::detect_config;

    #[tokio::test]
    async fn failed_persist_keeps_active_harness_and_noop_switch_keeps_chat() {
        let cfg = detect_config(&PathBuf::from("/tmp/galley-app-test-nonexistent"));
        let project = LoadedProject {
            root: PathBuf::from("/tmp/galley-app-test-nonexistent"),
            // Nonexistent file causes patch_ai_config_in_toml to fail cleanly.
            config_path: PathBuf::from("/tmp/galley-app-test-nonexistent/galley.toml"),
            config: cfg,
        };
        let (ptx, _prx) = mpsc::unbounded_channel();
        let (htx, _hrx) = mpsc::unbounded_channel();
        let (gtx, _grx) = mpsc::unbounded_channel();
        let mut app = App::new(project, ptx, htx, gtx).unwrap();
        app.chat_messages.push(ChatMessage {
            role: ChatRole::User,
            content: "Keep me".into(),
        });
        let initial_gen = app.harness.generation;

        // M3: failed Ctrl+S persist must leave active provider, generation, and chat untouched
        let err = app.switch_provider("claude", Some("sonnet".into()), true, true);
        assert!(err.is_err());
        assert_eq!(app.harness.provider.id, "agy");
        assert_eq!(app.project.config.ai.harness, "agy");
        assert!(!app.harness.provider.auto_approve);
        assert_eq!(app.harness.generation, initial_gen);
        assert_eq!(app.chat_messages.len(), 1);

        // L8: selecting the already-active provider & model must not reset chat or bump generation
        app.switch_provider("agy", None, false, false).unwrap();
        assert_eq!(app.harness.generation, initial_gen);
        assert_eq!(app.chat_messages.len(), 1);

        // Opening AI drawer with `a`, then `Esc` closes it in one keypress;
        // `Tab` switches panes while keeping it open, and `a` toggles it closed.
        assert!(!app.chat_open);
        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        assert!(app.chat_open);
        assert_eq!(app.focus, FocusPane::Chat);
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!app.chat_open);
        assert_eq!(app.focus, FocusPane::Preview);

        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        assert!(app.chat_open);
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert!(app.chat_open);
        assert_ne!(app.focus, FocusPane::Chat);
        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        assert!(!app.chat_open);

        // Esc closes the drawer even while Thinking without cancelling the active turn;
        // Ctrl+X stops the running turn.
        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        app.harness_status = HarnessStatus::Thinking;
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!app.chat_open);
        assert_eq!(app.focus, FocusPane::Preview);
        assert!(app.cancel_requested_at.is_none());

        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        assert!(app.chat_open);
        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
        assert!(app.cancel_requested_at.is_some());

        app.quit();
    }

    #[tokio::test]
    async fn git_modal_locks_concurrent_writes_preserves_toggles_and_resets_message_focus() {
        let cfg = detect_config(&PathBuf::from("/tmp/galley-app-git-test-nonexistent"));
        let project = LoadedProject {
            root: PathBuf::from("/tmp/galley-app-git-test-nonexistent"),
            config_path: PathBuf::from("/tmp/galley-app-git-test-nonexistent/galley.toml"),
            config: cfg,
        };
        let (ptx, _prx) = mpsc::unbounded_channel();
        let (htx, _hrx) = mpsc::unbounded_channel();
        let (gtx, _grx) = mpsc::unbounded_channel();
        let mut app = App::new(project, ptx, htx, gtx).unwrap();

        let make_status = |files: Vec<GitChangedFile>, ahead: usize| GitRepoStatus {
            repo_root: PathBuf::from("/tmp/demo"),
            content_rel_prefix: Some("posts".into()),
            branch: "main".into(),
            is_detached: false,
            is_unborn: false,
            upstream: Some("origin/main".into()),
            upstream_remote: Some("origin".into()),
            upstream_merge: Some("refs/heads/main".into()),
            default_remote: Some("origin".into()),
            ahead,
            behind: 0,
            files,
            has_unmerged: false,
            in_merge_or_rebase: false,
        };

        let sample_files = || {
            vec![
                GitChangedFile {
                    path: "posts/a.md".into(),
                    orig_path: None,
                    kind: GitFileKind::Modified,
                    is_content: true,
                    is_galley_internal: false,
                    selected: true,
                },
                GitChangedFile {
                    path: "src/app.ts".into(),
                    orig_path: None,
                    kind: GitFileKind::Modified,
                    is_content: false,
                    is_galley_internal: false,
                    selected: false,
                },
            ]
        };

        // Load initial status, manually toggle src/app.ts ON, then simulate `r` refresh -> must preserve toggle!
        app.open_git_publish();
        let gen1 = app.git_generation;
        app.on_git_event(gen1, GitEvent::StatusLoaded(Ok(make_status(sample_files(), 0))));
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
        app.on_git_event(gen1, GitEvent::StatusLoaded(Ok(make_status(sample_files(), 0))));
        if let Modal::GitPublish(ref st) = app.modal {
            let ts = st.status.as_ref().unwrap().files.iter().find(|f| f.path == "src/app.ts").unwrap();
            assert!(ts.selected, "Manual checkbox toggle must survive refresh");
        } else {
            panic!("Expected GitPublish modal");
        }

        // H2 + M6: simulate in-flight commit/push -> Esc -> reopen shows busy -> ActionFinished with
        // committed=true, empty files, push error resets editing_message=false and clears lock.
        app.git_action_busy = Some("Committing and pushing...".into());
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app.open_git_publish();
        if let Modal::GitPublish(ref mut st) = app.modal {
            assert!(st.busy.is_some());
            st.editing_message = true;
        }
        app.on_git_event(
            gen1,
            GitEvent::ActionFinished {
                committed: true,
                pushed: false,
                summary: "Committed abc123, but push failed".into(),
                refreshed: Some(make_status(Vec::new(), 1)),
                error: Some("rejected".into()),
            },
        );
        assert!(app.git_action_busy.is_none());
        if let Modal::GitPublish(ref st) = app.modal {
            assert!(st.busy.is_none());
            assert!(!st.editing_message, "editing_message must reset when files become empty");
            assert!(st.error.as_deref().unwrap_or("").contains("abc123"));
        } else {
            panic!("Expected GitPublish modal");
        }

        app.quit();
    }

    #[tokio::test]
    async fn trash_modal_lists_restores_permanently_deletes_and_empties() {
        let base = std::env::temp_dir().join(format!(
            "galley-app-trash-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let posts_dir = base.join("posts");
        fs::create_dir_all(&posts_dir).unwrap();
        let mut cfg = detect_config(&base);
        cfg.site.content_dir = "posts".into();
        fs::write(posts_dir.join("one.md"), "---\ntitle: One\n---\n\nFirst\n").unwrap();
        fs::write(posts_dir.join("two.md"), "---\ntitle: Two\n---\n\nSecond\n").unwrap();
        fs::write(posts_dir.join("three.md"), "---\ntitle: Three\n---\n\nThird\n").unwrap();

        let project = LoadedProject {
            root: base.clone(),
            config_path: base.join("galley.toml"),
            config: cfg,
        };
        let (ptx, _prx) = mpsc::unbounded_channel();
        let (htx, _hrx) = mpsc::unbounded_channel();
        let (gtx, _grx) = mpsc::unbounded_channel();
        let mut app = App::new(project, ptx, htx, gtx).unwrap();
        assert_eq!(app.posts.len(), 3);

        // Delete all 3 posts into trash
        let paths: Vec<(PathBuf, String)> = app
            .posts
            .iter()
            .map(|p| (p.path.clone(), p.slug.clone()))
            .collect();
        for (p, s) in paths {
            app.confirm_delete_post(&p, &s);
        }
        assert_eq!(app.posts.len(), 0);

        // Open Trash with `T` -> sees 3 items
        app.handle_key(KeyEvent::new(KeyCode::Char('T'), KeyModifiers::SHIFT));
        if let Modal::Trash(ref st) = app.modal {
            assert_eq!(st.items.len(), 3);
        } else {
            panic!("Expected Trash modal");
        }

        // Restore top item with `r` -> 1 post restored, 2 left in trash
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
        assert_eq!(app.posts.len(), 1);
        if let Modal::Trash(ref st) = app.modal {
            assert_eq!(st.items.len(), 2);
        } else {
            panic!("Expected Trash modal still open with 2 items");
        }

        // Permanently delete one item with `d` then `y` -> 1 left in trash
        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        if let Modal::Trash(ref st) = app.modal {
            assert_eq!(st.items.len(), 1);
        } else {
            panic!("Expected Trash modal still open with 1 item");
        }

        // Empty remaining trash with `X` then `y` -> modal closes, trash empty
        app.handle_key(KeyEvent::new(KeyCode::Char('X'), KeyModifiers::SHIFT));
        app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        assert_eq!(app.modal, Modal::None);
        assert!(
            list_trashed_posts(&base, &app.project.config)
                .unwrap()
                .is_empty()
        );

        app.quit();
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn auto_mode_toggles_live_approves_pending_permissions_and_persists_via_picker() {
        let base = std::env::temp_dir().join(format!(
            "galley-app-auto-mode-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let posts_dir = base.join("posts");
        fs::create_dir_all(&posts_dir).unwrap();
        let config_path = base.join("galley.toml");
        let initial_toml = r#"[site]
name = "Demo"
content_dir = "posts"

[frontmatter]
format = "yaml"

[[frontmatter.fields]]
name = "title"
kind = "string"

[preview]
command = "npm run dev"
url = "http://localhost:{port}/{slug}"
default_port = 5173

[ai]
harness = "My-Mock"
auto_approve = false

[ai.providers.My-Mock]
protocol = "acp"
command = "python3"
args = ["-u", "-c", "import sys; sys.stdin.read()"]

[ai.providers.codex]
# Keep codex sandboxed
auto_approve = false
"#;
        fs::write(&config_path, initial_toml).unwrap();
        let cfg: crate::config::GalleyConfig = toml::from_str(initial_toml).unwrap();

        // H1: Launch with session `--auto` ON, untick Auto for My-Mock, and save with real Ctrl+S.
        // Disk must keep global auto_approve = false and codex auto_approve = false!
        let project_h1 = LoadedProject {
            root: base.clone(),
            config_path: config_path.clone(),
            config: cfg.clone(),
        };
        let (ptx, _prx) = mpsc::unbounded_channel();
        let (htx, _hrx) = mpsc::unbounded_channel();
        let (gtx, _grx) = mpsc::unbounded_channel();
        let mut app = App::new_with_session_auto(project_h1, true, ptx, htx, gtx).unwrap();
        assert!(app.harness.provider.auto_approve);
        assert!(app.project.config.ai.resolve_provider("codex").auto_approve);

        app.chat_messages.push(ChatMessage {
            role: ChatRole::User,
            content: "Keep me".into(),
        });

        // M-B: Under `--auto`, editing ONLY a model and pressing Ctrl+S (without touching Auto)
        // must NOT leak `auto_approve = true` onto disk for that provider!
        app.open_provider_picker();
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        for ch in "fast-model".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        assert_eq!(app.modal, Modal::None);
        let disk_after_mb = fs::read_to_string(&config_path).unwrap();
        let parsed_mb: crate::config::GalleyConfig = toml::from_str(&disk_after_mb).unwrap();
        assert!(!parsed_mb.ai.auto_approve, "--auto leaked to top-level");
        assert!(
            !parsed_mb.ai.resolve_provider("My-Mock").auto_approve,
            "--auto leaked to chosen provider when user only changed model"
        );
        assert_eq!(
            parsed_mb.ai.resolve_provider("My-Mock").model.as_deref(),
            Some("fast-model")
        );
        assert_eq!(
            parsed_mb.ai.providers.get("codex").and_then(|o| o.auto_approve),
            Some(false)
        );
        // Session itself still keeps Auto ON under `--auto`!
        assert!(app.harness.provider.auto_approve);
        let gen_after_model = app.harness.generation;

        // M-A: External edit to galley.toml (adding a custom provider table) must survive Ctrl+S!
        let externally_edited = format!(
            "{disk_after_mb}\n[ai.providers.hand-added]\ncommand = \"hand-cli\"\nauto_approve = false\n"
        );
        fs::write(&config_path, externally_edited).unwrap();

        // Open picker, untick Auto via Space, save via real Ctrl+S -> preserves hand-added table & codex opt-out
        app.open_provider_picker();
        if let Modal::ProviderPicker(ref picker) = app.modal {
            assert!(picker.selected_auto_approve());
        } else {
            panic!("Expected ProviderPicker");
        }
        app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        assert_eq!(app.modal, Modal::None);
        assert!(!app.harness.provider.auto_approve);
        // Same backend -> did not restart harness
        assert_eq!(app.harness.generation, gen_after_model);

        let disk_after_h1 = fs::read_to_string(&config_path).unwrap();
        let parsed_h1: crate::config::GalleyConfig = toml::from_str(&disk_after_h1).unwrap();
        assert!(!parsed_h1.ai.auto_approve, "--auto leaked to top-level config");
        assert_eq!(
            parsed_h1.ai.providers.get("codex").and_then(|o| o.auto_approve),
            Some(false),
            "codex explicit opt-out was deleted"
        );
        assert!(
            parsed_h1.ai.providers.contains_key("hand-added"),
            "Ctrl+S deleted an externally hand-added provider table!"
        );
        assert!(disk_after_h1.contains("# Keep codex sandboxed"));

        // Low #2: A custom provider whose only setting is `auto_approve = false` stays listed under `--auto`
        let mut custom_only_cfg = parsed_h1.clone();
        custom_only_cfg.ai.providers.insert(
            "OnlyAuto".into(),
            crate::config::ProviderOverride {
                auto_approve: Some(false),
                ..Default::default()
            },
        );
        custom_only_cfg.ai.set_all_auto_approve(true);
        assert!(
            custom_only_cfg
                .ai
                .list_providers()
                .iter()
                .any(|p| p.display_name == "OnlyAuto"),
            "Custom provider with only auto_approve disappeared under --auto"
        );

        // M-D: Ctrl+Y must NEVER confirm a destructive dialog (ConfirmDelete)
        fs::write(posts_dir.join("keep.md"), "---\ntitle: Keep\n---\n\nBody\n").unwrap();
        app.reload_posts(None);
        assert_eq!(app.posts.len(), 1);
        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
        assert!(matches!(app.modal, Modal::ConfirmDelete { .. }));
        app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL));
        assert!(
            matches!(app.modal, Modal::ConfirmDelete { .. }),
            "Ctrl+Y must not confirm delete modal!"
        );
        assert_eq!(app.posts.len(), 1, "Ctrl+Y deleted the post!");
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.modal, Modal::None);

        // Ctrl+Y toggles Auto ON in normal mode without opening chat; Ctrl+A does not toggle Auto
        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        assert!(!app.harness.provider.auto_approve);
        app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL));
        assert!(!app.chat_open);
        assert!(app.harness.provider.auto_approve);
        assert_eq!(app.harness.generation, gen_after_model);

        // M1: Late PermissionRequest arriving while auto_approve is ON must NOT queue
        app.on_harness_event((
            app.harness.generation,
            HarnessEvent::PermissionRequest {
                request_id: serde_json::json!(42),
                title: "Late edit".into(),
                kind: "edit".into(),
                options: vec![PermissionOption {
                    option_id: "allow_late".into(),
                    name: "Allow".into(),
                    kind: "allow_once".into(),
                }],
            },
        ));
        assert!(
            app.pending_permissions.is_empty(),
            "Late permission request should auto-approve instead of queueing"
        );

        // Toggle Auto OFF with Ctrl+Y, then test Enter in Provider Picker (real key)
        app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL));
        assert!(!app.harness.provider.auto_approve);
        app.open_provider_picker();
        app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.modal, Modal::None);
        assert!(app.harness.provider.auto_approve);
        assert_eq!(app.harness.generation, gen_after_model);

        // Multi-provider batch toggle in Provider Picker: mark multiple rows with Space and save once,
        // then toggle all with `a` and save once!
        app.open_provider_picker();
        // Currently on My-Mock (index 4, auto=true); toggle My-Mock OFF, move to agy (0) and toggle ON,
        // move to claude (1) and toggle ON, move back to My-Mock (4) and press Ctrl+S once.
        let (len, mock_idx, agy_idx, claude_idx) = if let Modal::ProviderPicker(ref picker) = app.modal {
            let m = picker.providers.iter().position(|p| p.id == "my-mock").unwrap();
            let a = picker.providers.iter().position(|p| p.id == "agy").unwrap();
            let c = picker.providers.iter().position(|p| p.id == "claude").unwrap();
            assert_eq!(picker.selected, m);
            (picker.providers.len(), m, a, c)
        } else {
            panic!("Expected ProviderPicker");
        };
        app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE)); // My-Mock -> OFF
        // Step to agy
        let steps_to_agy = (agy_idx + len - mock_idx) % len;
        for _ in 0..steps_to_agy {
            app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE)); // agy -> OFF (was ON from --auto)
        app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE)); // agy -> ON (touched!)
        // Step to claude
        let steps_to_claude = (claude_idx + len - agy_idx) % len;
        for _ in 0..steps_to_claude {
            app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE)); // claude -> OFF
        app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE)); // claude -> ON (touched!)
        // Return to My-Mock so we stay on the installed mock provider and save all 3 in one Ctrl+S
        let steps_back = (mock_idx + len - claude_idx) % len;
        for _ in 0..steps_back {
            app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        assert_eq!(app.modal, Modal::None);
        let batch_disk: crate::config::GalleyConfig =
            toml::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
        assert!(!batch_disk.ai.resolve_provider("My-Mock").auto_approve);
        assert!(batch_disk.ai.resolve_provider("agy").auto_approve);
        assert!(batch_disk.ai.resolve_provider("claude").auto_approve);
        assert!(!batch_disk.ai.resolve_provider("codex").auto_approve);

        // Toggle all with `a` -> enables every provider (including My-Mock and codex), then Ctrl+S saves all at once
        app.open_provider_picker();
        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        if let Modal::ProviderPicker(ref picker) = app.modal {
            assert_eq!(picker.enabled_auto_count(), picker.providers.len());
        }
        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        assert_eq!(app.modal, Modal::None);
        let all_on_disk: crate::config::GalleyConfig =
            toml::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
        assert!(all_on_disk.ai.resolve_provider("My-Mock").auto_approve);
        assert!(all_on_disk.ai.resolve_provider("agy").auto_approve);
        assert!(all_on_disk.ai.resolve_provider("claude").auto_approve);
        assert!(all_on_disk.ai.resolve_provider("codex").auto_approve);
        assert!(all_on_disk.ai.resolve_provider("opencode").auto_approve);

        // Toggle all again with `a` -> disables every provider in one shot
        app.open_provider_picker();
        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        if let Modal::ProviderPicker(ref picker) = app.modal {
            assert_eq!(picker.enabled_auto_count(), 0);
        }
        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        assert_eq!(app.modal, Modal::None);
        let all_off_disk: crate::config::GalleyConfig =
            toml::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
        assert!(!all_off_disk.ai.resolve_provider("My-Mock").auto_approve);
        assert!(!all_off_disk.ai.resolve_provider("agy").auto_approve);
        assert!(!all_off_disk.ai.resolve_provider("claude").auto_approve);
        assert!(!all_off_disk.ai.resolve_provider("codex").auto_approve);
        assert!(!all_off_disk.ai.resolve_provider("opencode").auto_approve);

        app.quit();

        // End-to-end test: pressing `[A]` on a real mock ACP permission prompt actually sends
        // RespondPermission so the agent finishes the turn!
        let mock_script = r#"
import json, sys
for raw in sys.stdin:
    msg = json.loads(raw)
    mid = msg.get("id")
    m = msg.get("method")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"protocolVersion":1,"agentInfo":{"name":"MockAgy"}}}), flush=True)
    elif m == "session/new":
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"sessionId":"s1"}}), flush=True)
    elif m == "session/prompt":
        print(json.dumps({
            "jsonrpc":"2.0",
            "id":9,
            "method":"session/request_permission",
            "params":{
                "sessionId":"s1",
                "toolCall":{"title":"Edit post.md","kind":"edit"},
                "options":[
                    {"optionId":"allow_real","name":"Allow","kind":"allow_once"},
                    {"optionId":"reject_real","name":"Reject","kind":"reject_once"}
                ]
            }
        }), flush=True)
        resp = json.loads(sys.stdin.readline())
        assert resp["id"] == 9
        assert resp["result"]["outcome"]["optionId"] == "allow_real"
        print(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"approved-ok"}}}}), flush=True)
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"stopReason":"end_turn"}}), flush=True)
"#;
        let mut cfg2 = detect_config(&base);
        cfg2.site.content_dir = "posts".into();
        cfg2.ai.harness = "mock-acp".into();
        cfg2.ai.command = Some("python3".into());
        cfg2.ai.args = Some(vec!["-u".into(), "-c".into(), mock_script.into()]);
        fs::write(posts_dir.join("demo.md"), "---\ntitle: Demo\n---\n\nHi\n").unwrap();
        let project2 = LoadedProject {
            root: base.clone(),
            config_path: config_path.clone(),
            config: cfg2,
        };
        let (ptx2, _prx2) = mpsc::unbounded_channel();
        let (htx2, mut hrx2) = mpsc::unbounded_channel();
        let (gtx2, _grx2) = mpsc::unbounded_channel();
        let mut app2 = App::new(project2, ptx2, htx2, gtx2).unwrap();

        // Open chat & send prompt
        app2.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(4), hrx2.recv()).await {
            app2.on_harness_event(ev);
            if matches!(app2.harness_status, HarnessStatus::Ready { .. }) {
                break;
            }
        }
        app2.chat_input = "Polish".into();
        app2.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        // Wait for PermissionRequest, then press `A` to auto-approve & turn Auto ON
        while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(4), hrx2.recv()).await {
            app2.on_harness_event(ev);
            if !app2.pending_permissions.is_empty() {
                app2.handle_key(KeyEvent::new(KeyCode::Char('A'), KeyModifiers::SHIFT));
                assert!(app2.harness.provider.auto_approve);
                assert!(app2.pending_permissions.is_empty());
            }
            if app2.chat_messages.iter().any(|m| m.content.contains("approved-ok")) {
                break;
            }
        }
        assert!(
            app2.chat_messages
                .iter()
                .any(|m| m.content.contains("approved-ok")),
            "[A] must send RespondPermission so the agent completes the turn"
        );

        app2.quit();
        let _ = fs::remove_dir_all(&base);
    }
}
