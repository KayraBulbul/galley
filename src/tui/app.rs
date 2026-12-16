use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use serde_json::Value;
use tokio::sync::mpsc;

use crate::config::{FrontmatterFormat, LoadedProject};
use crate::content::{
    Post, collect_all_tags, delete_post, load_all_posts, load_post, render_template, save_post,
    sort_posts, unique_slug, write_post_atomic,
};
use crate::harness::acp::{AcpHandle, pick_allow_option};
use crate::harness::{
    HarnessCommand, HarnessEvent, HarnessStatus, PermissionOption, PostContext,
};
use crate::preview::{PreviewEvent, PreviewServer, PreviewStatus, open_in_browser};
use crate::tui::form::{FormMode, PostForm};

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
    ConfirmDelete { slug: String, title: String },
    Diff { scroll: u16 },
    ServerLogs { scroll: u16 },
    Help,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormModalState {
    pub open_editor_after: bool,
}

#[derive(Debug, Clone)]
pub enum ChatRole {
    User,
    Assistant,
    Tool { id: String, status: String },
    System,
}

#[derive(Debug, Clone)]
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
    pub posts: Vec<Post>,
    pub filtered_indices: Vec<usize>,
    pub selected_idx: usize,
    pub all_tags: Vec<(String, usize)>,

    pub focus: FocusPane,
    pub raw_markdown: bool,
    pub preview_scroll: u16,

    // Sidebar filter
    pub filter_active: bool,
    pub filter_query: String,

    // Modal state
    pub modal: Modal,
    pub form: Option<PostForm>,

    // Preview server
    pub preview: PreviewServer,
    pub preview_tx: mpsc::UnboundedSender<PreviewEvent>,
    pub pending_browser_open: Option<(String, Instant)>,

    // AI Chat (ACP)
    pub chat_open: bool,
    pub harness: AcpHandle,
    pub harness_status: HarnessStatus,
    pub chat_messages: Vec<ChatMessage>,
    pub chat_input: String,
    pub chat_scroll: u16,
    pub chat_auto_scroll: bool,
    pub thought_preview: Option<String>,
    pub pending_permission: Option<PendingPermission>,

    // Pre-AI snapshots keyed by slug
    pub snapshots: HashMap<String, String>,

    // Pending $EDITOR handoff path
    pub pending_editor: Option<PathBuf>,

    // Status toast & tick counter
    pub toast: Option<Toast>,
    pub tick_count: u64,
    pub should_quit: bool,
}

impl App {
    pub fn new(
        project: LoadedProject,
        preview_tx: mpsc::UnboundedSender<PreviewEvent>,
        harness_tx: mpsc::UnboundedSender<HarnessEvent>,
    ) -> Result<Self> {
        let posts = load_all_posts(&project.content_path(), &project.config)?;
        let all_tags = collect_all_tags(&posts);
        let filtered_indices: Vec<usize> = (0..posts.len()).collect();
        let harness = AcpHandle::spawn(
            project.root.clone(),
            project.config.ai.clone(),
            harness_tx,
        );

        Ok(Self {
            project,
            posts,
            filtered_indices,
            selected_idx: 0,
            all_tags,
            focus: FocusPane::Posts,
            raw_markdown: false,
            preview_scroll: 0,
            filter_active: false,
            filter_query: String::new(),
            modal: Modal::None,
            form: None,
            preview: PreviewServer::new(),
            preview_tx,
            pending_browser_open: None,
            chat_open: false,
            harness,
            harness_status: HarnessStatus::Disconnected,
            chat_messages: Vec::new(),
            chat_input: String::new(),
            chat_scroll: 0,
            chat_auto_scroll: true,
            thought_preview: None,
            pending_permission: None,
            snapshots: HashMap::new(),
            pending_editor: None,
            toast: None,
            tick_count: 0,
            should_quit: false,
        })
    }

    pub fn selected_post(&self) -> Option<&Post> {
        let idx = *self.filtered_indices.get(self.selected_idx)?;
        self.posts.get(idx)
    }

    pub fn selected_snapshot(&self) -> Option<&str> {
        let post = self.selected_post()?;
        self.snapshots.get(&post.slug).map(|s| s.as_str())
    }

    pub fn post_has_diff(&self, slug: &str) -> bool {
        let Some(before) = self.snapshots.get(slug) else {
            return false;
        };
        self.posts
            .iter()
            .find(|p| p.slug == slug)
            .is_some_and(|p| p.raw != *before)
    }

    pub fn set_toast(&mut self, text: impl Into<String>, kind: ToastKind) {
        self.toast = Some(Toast {
            text: text.into(),
            kind,
            expires_at: Instant::now() + Duration::from_secs(5),
        });
    }

    pub fn reload_posts(&mut self, keep_slug: Option<&str>) {
        let desired_slug = keep_slug
            .map(|s| s.to_string())
            .or_else(|| self.selected_post().map(|p| p.slug.clone()));

        match load_all_posts(&self.project.content_path(), &self.project.config) {
            Ok(posts) => {
                self.posts = posts;
                self.all_tags = collect_all_tags(&self.posts);
                self.apply_filter();

                if let Some(slug) = desired_slug
                    && let Some(pos) = self
                        .filtered_indices
                        .iter()
                        .position(|&i| self.posts[i].slug == slug)
                {
                    self.selected_idx = pos;
                }
                if self.selected_idx >= self.filtered_indices.len() {
                    self.selected_idx = self.filtered_indices.len().saturating_sub(1);
                }
            }
            Err(err) => {
                self.set_toast(format!("Reload failed: {err}"), ToastKind::Error);
            }
        }
    }

    pub fn reload_selected_from_disk(&mut self) -> bool {
        let Some(&post_idx) = self.filtered_indices.get(self.selected_idx) else {
            return false;
        };
        let path = self.posts[post_idx].path.clone();
        let old_raw = self.posts[post_idx].raw.clone();

        if let Ok(reloaded) = load_post(&path, &self.project.config)
            && reloaded.raw != old_raw
        {
            self.posts[post_idx] = reloaded;
            self.all_tags = collect_all_tags(&self.posts);
            return true;
        }
        false
    }

    pub fn apply_filter(&mut self) {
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
        if self.selected_idx >= self.filtered_indices.len() {
            self.selected_idx = self.filtered_indices.len().saturating_sub(1);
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
            self.set_toast(
                format!("Preview server exited (code: {:?})", code),
                ToastKind::Warning,
            );
        }

        // If browser open was waiting for server startup, fall back to default_port after 4s
        if let Some((slug, started)) = self.pending_browser_open.clone()
            && started.elapsed() >= Duration::from_secs(4)
        {
            self.pending_browser_open = None;
            let port = self.preview.active_port(self.project.config.preview.default_port);
            self.open_post_url(&slug, port);
        }

        // Poll active post mtime every ~1s (4 ticks at 250ms)
        if self.tick_count.is_multiple_of(4)
            && let Some(&post_idx) = self.filtered_indices.get(self.selected_idx)
        {
            let path = &self.posts[post_idx].path;
            let disk_mtime = fs::metadata(path).ok().and_then(|m| m.modified().ok());
            if disk_mtime != self.posts[post_idx].modified {
                self.reload_selected_from_disk();
            }
        }
    }

    pub fn on_preview_event(&mut self, event: PreviewEvent) {
        match event {
            PreviewEvent::Log(line) => self.preview.push_log(line),
            PreviewEvent::PortDetected(port) => {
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

    pub fn on_harness_event(&mut self, event: HarnessEvent) {
        match event {
            HarnessEvent::Status(status) => {
                if let HarnessStatus::AuthRequired(ref msg) = status {
                    self.chat_messages.push(ChatMessage {
                        role: ChatRole::System,
                        content: format!("Authentication required:\n{msg}"),
                    });
                    self.chat_auto_scroll = true;
                } else if let HarnessStatus::Error(ref msg) = status {
                    self.chat_messages.push(ChatMessage {
                        role: ChatRole::System,
                        content: format!("ACP error: {msg}"),
                    });
                    self.chat_auto_scroll = true;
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
                if preview.len() > 140 {
                    let tail: String = preview.chars().rev().take(120).collect();
                    *preview = tail.chars().rev().collect();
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
                    if !title.is_empty() && title != "Working..." {
                        msg.content = title;
                    }
                } else {
                    self.chat_messages.push(ChatMessage {
                        role: ChatRole::Tool { id, status },
                        content: title,
                    });
                }
                self.chat_auto_scroll = true;
                self.reload_selected_from_disk();
            }
            HarnessEvent::PermissionRequest {
                request_id,
                title,
                kind,
                options,
            } => {
                self.pending_permission = Some(PendingPermission {
                    request_id,
                    title,
                    kind,
                    options,
                });
                self.chat_auto_scroll = true;
            }
            HarnessEvent::TurnComplete { .. } => {
                self.thought_preview = None;
                self.pending_permission = None;
                let changed = self.reload_selected_from_disk();
                if changed
                    && let Some(post) = self.selected_post()
                {
                    let slug = post.slug.clone();
                    self.set_toast(
                        format!("AI updated {slug} — press [v] for diff or [u] to revert"),
                        ToastKind::Success,
                    );
                }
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

    pub fn handle_key(&mut self, key: KeyEvent) {
        // Global Ctrl-C quits cleanly
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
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
            Modal::ConfirmDelete { slug, .. } => {
                match key.code {
                    KeyCode::Char('y') | KeyCode::Enter => {
                        self.confirm_delete_post(&slug);
                        self.modal = Modal::None;
                    }
                    KeyCode::Char('n') | KeyCode::Esc => {
                        self.modal = Modal::None;
                    }
                    _ => {}
                }
                return;
            }
            Modal::Diff { mut scroll } => {
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('v') => {
                        self.modal = Modal::None;
                        return;
                    }
                    KeyCode::Char('u') => {
                        self.revert_selected_snapshot();
                        self.modal = Modal::None;
                        return;
                    }
                    KeyCode::Down | KeyCode::Char('j') => scroll = scroll.saturating_add(1),
                    KeyCode::Up | KeyCode::Char('k') => scroll = scroll.saturating_sub(1),
                    KeyCode::PageDown => scroll = scroll.saturating_add(12),
                    KeyCode::PageUp => scroll = scroll.saturating_sub(12),
                    _ => {}
                }
                self.modal = Modal::Diff { scroll };
                return;
            }
            Modal::ServerLogs { mut scroll } => {
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('L') => {
                        self.modal = Modal::None;
                        return;
                    }
                    KeyCode::Down | KeyCode::Char('j') => scroll = scroll.saturating_add(1),
                    KeyCode::Up | KeyCode::Char('k') => scroll = scroll.saturating_sub(1),
                    KeyCode::PageDown => scroll = scroll.saturating_add(12),
                    KeyCode::PageUp => scroll = scroll.saturating_sub(12),
                    _ => {}
                }
                self.modal = Modal::ServerLogs { scroll };
                return;
            }
            Modal::Help => {
                if matches!(key.code, KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('?')) {
                    self.modal = Modal::None;
                }
                return;
            }
        }

        // Sidebar filter input mode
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
                KeyCode::Backspace => {
                    self.filter_query.pop();
                    self.apply_filter();
                }
                KeyCode::Char(c) => {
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
        match key.code {
            KeyCode::Char('q') => self.quit(),
            KeyCode::Char('?') => self.modal = Modal::Help,
            KeyCode::Tab => self.cycle_focus(),
            KeyCode::BackTab => self.cycle_focus_reverse(),

            // Navigation
            KeyCode::Char('j') | KeyCode::Down => match self.focus {
                FocusPane::Posts => self.select_next_post(),
                FocusPane::Preview => self.preview_scroll = self.preview_scroll.saturating_add(2),
                FocusPane::Chat => {}
            },
            KeyCode::Char('k') | KeyCode::Up => match self.focus {
                FocusPane::Posts => self.select_prev_post(),
                FocusPane::Preview => self.preview_scroll = self.preview_scroll.saturating_sub(2),
                FocusPane::Chat => {}
            },
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.preview_scroll = self.preview_scroll.saturating_add(12);
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.preview_scroll = self.preview_scroll.saturating_sub(12);
            }
            KeyCode::PageDown => {
                self.preview_scroll = self.preview_scroll.saturating_add(12);
            }
            KeyCode::PageUp => {
                self.preview_scroll = self.preview_scroll.saturating_sub(12);
            }
            KeyCode::Char('g') => self.preview_scroll = 0,

            // Filtering
            KeyCode::Char('/') => {
                self.focus = FocusPane::Posts;
                self.filter_active = true;
            }

            // Post lifecycle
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
                }
            }
            KeyCode::Char('e') | KeyCode::Enter => {
                if let Some(post) = self.selected_post() {
                    self.pending_editor = Some(post.path.clone());
                }
            }
            KeyCode::Char('d') => {
                if let Some(post) = self.selected_post() {
                    self.modal = Modal::ConfirmDelete {
                        slug: post.slug.clone(),
                        title: post.title(),
                    };
                }
            }

            // Preview controls
            KeyCode::Char('r') => {
                self.raw_markdown = !self.raw_markdown;
                self.preview_scroll = 0;
            }
            KeyCode::Char('p') => self.toggle_preview_server(),
            KeyCode::Char('o') => self.open_selected_in_browser(),
            KeyCode::Char('L') => self.modal = Modal::ServerLogs { scroll: 0 },

            // AI drawer & diff/revert
            KeyCode::Char('a') => self.toggle_chat_drawer(),
            KeyCode::Char('v') => {
                if let Some(post) = self.selected_post() {
                    if self.post_has_diff(&post.slug) {
                        self.modal = Modal::Diff { scroll: 0 };
                    } else {
                        self.set_toast("No AI edits to diff for this post yet", ToastKind::Info);
                    }
                }
            }
            KeyCode::Char('u') => self.revert_selected_snapshot(),
            KeyCode::Char('R') => {
                self.reload_posts(None);
                self.set_toast("Reloaded posts from disk", ToastKind::Info);
            }
            _ => {}
        }
    }

    pub fn handle_mouse(&mut self, mouse: MouseEvent) {
        if self.modal != Modal::None {
            if let Modal::Diff { scroll } | Modal::ServerLogs { scroll } = &mut self.modal {
                match mouse.kind {
                    MouseEventKind::ScrollDown => *scroll = scroll.saturating_add(3),
                    MouseEventKind::ScrollUp => *scroll = scroll.saturating_sub(3),
                    _ => {}
                }
            }
            return;
        }

        match mouse.kind {
            MouseEventKind::ScrollDown => match self.focus {
                FocusPane::Posts => self.select_next_post(),
                FocusPane::Preview => self.preview_scroll = self.preview_scroll.saturating_add(3),
                FocusPane::Chat => {
                    self.chat_auto_scroll = false;
                    self.chat_scroll = self.chat_scroll.saturating_add(3);
                }
            },
            MouseEventKind::ScrollUp => match self.focus {
                FocusPane::Posts => self.select_prev_post(),
                FocusPane::Preview => self.preview_scroll = self.preview_scroll.saturating_sub(3),
                FocusPane::Chat => {
                    self.chat_auto_scroll = false;
                    self.chat_scroll = self.chat_scroll.saturating_sub(3);
                }
            },
            _ => {}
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
            KeyCode::Tab => {
                if form.is_on_list_field() && !form.tag_suggestions(&self.all_tags).is_empty() {
                    if key.modifiers.contains(KeyModifiers::SHIFT) {
                        form.prev_field();
                    } else if !form.apply_tag_suggestion(&self.all_tags) {
                        form.next_field();
                    }
                } else {
                    form.next_field();
                }
            }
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
                    extra_fields: Vec::new(),
                    body,
                    raw: String::new(),
                    modified: None,
                };

                match save_post(&post, &self.project.config) {
                    Ok(_) => {
                        self.modal = Modal::None;
                        self.filter_query.clear();
                        self.reload_posts(Some(&slug));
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
                let Some(&post_idx) = self.filtered_indices.get(self.selected_idx) else {
                    self.modal = Modal::None;
                    return;
                };
                let mut updated = self.posts[post_idx].clone();
                updated.fields = field_values;

                match save_post(&updated, &self.project.config) {
                    Ok(serialized) => {
                        updated.raw = serialized;
                        updated.modified = fs::metadata(&updated.path)
                            .ok()
                            .and_then(|m| m.modified().ok());
                        let slug = updated.slug.clone();
                        self.posts[post_idx] = updated;
                        sort_posts(&mut self.posts, &self.project.config);
                        self.all_tags = collect_all_tags(&self.posts);
                        self.apply_filter();
                        if let Some(pos) = self
                            .filtered_indices
                            .iter()
                            .position(|&i| self.posts[i].slug == slug)
                        {
                            self.selected_idx = pos;
                        }
                        self.modal = Modal::None;
                        self.set_toast("Saved frontmatter metadata", ToastKind::Success);
                        if open_editor_after
                            && let Some(p) = self.selected_post()
                        {
                            self.pending_editor = Some(p.path.clone());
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
        // Inline permission approval takes priority
        if let Some(perm) = self.pending_permission.clone() {
            match key.code {
                KeyCode::Char('y') | KeyCode::Enter => {
                    let chosen = pick_allow_option(&perm.options, false)
                        .or_else(|| perm.options.first().map(|o| o.option_id.clone()));
                    self.harness.send(HarnessCommand::RespondPermission {
                        request_id: perm.request_id,
                        option_id: chosen,
                    });
                    self.pending_permission = None;
                    return;
                }
                KeyCode::Char('a') => {
                    let chosen = pick_allow_option(&perm.options, true)
                        .or_else(|| pick_allow_option(&perm.options, false));
                    self.harness.send(HarnessCommand::RespondPermission {
                        request_id: perm.request_id,
                        option_id: chosen,
                    });
                    self.pending_permission = None;
                    return;
                }
                KeyCode::Char('n') | KeyCode::Esc => {
                    self.harness.send(HarnessCommand::RespondPermission {
                        request_id: perm.request_id,
                        option_id: None,
                    });
                    self.pending_permission = None;
                    return;
                }
                _ => return,
            }
        }

        match key.code {
            KeyCode::Esc => {
                if self.harness_status == HarnessStatus::Thinking {
                    self.harness.send(HarnessCommand::Cancel);
                    self.set_toast("Cancelling AI turn...", ToastKind::Info);
                } else {
                    self.focus = FocusPane::Preview;
                }
            }
            KeyCode::Tab => self.cycle_focus(),
            KeyCode::BackTab => self.cycle_focus_reverse(),
            KeyCode::Char('r') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.chat_messages.clear();
                self.thought_preview = None;
                self.harness.send(HarnessCommand::ResetSession);
                self.set_toast("Started a fresh AI session", ToastKind::Info);
            }
            KeyCode::Char('R') if self.chat_input.is_empty() => {
                self.harness.send(HarnessCommand::Connect);
                self.set_toast("Reconnecting to ACP harness...", ToastKind::Info);
            }
            KeyCode::PageUp => {
                self.chat_auto_scroll = false;
                self.chat_scroll = self.chat_scroll.saturating_sub(8);
            }
            KeyCode::PageDown => {
                self.chat_auto_scroll = false;
                self.chat_scroll = self.chat_scroll.saturating_add(8);
            }
            KeyCode::Backspace => {
                self.chat_input.pop();
            }
            KeyCode::Enter => {
                self.send_chat_prompt();
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.chat_input.push(c);
            }
            _ => {}
        }
    }

    fn send_chat_prompt(&mut self) {
        let prompt = self.chat_input.trim().to_string();
        if prompt.is_empty() {
            return;
        }
        if self.harness_status == HarnessStatus::Thinking {
            self.set_toast("Wait for the current response or press Esc to cancel", ToastKind::Warning);
            return;
        }
        let Some(post) = self.selected_post().cloned() else {
            self.set_toast("Create or select a post first", ToastKind::Warning);
            return;
        };

        // Snapshot disk state before every AI turn so [v] diff & [u] revert work cleanly
        self.snapshots.insert(post.slug.clone(), post.raw.clone());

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
        let mut lines = vec![format!("Format: {fmt}")];
        for f in &self.project.config.frontmatter.fields {
            lines.push(format!(
                "  - {}: {:?} (required={}, list_style={:?})",
                f.name, f.kind, f.required, f.style
            ));
        }
        lines.join("\n")
    }

    fn toggle_chat_drawer(&mut self) {
        self.chat_open = !self.chat_open;
        if self.chat_open {
            self.focus = FocusPane::Chat;
            if matches!(
                self.harness_status,
                HarnessStatus::Disconnected | HarnessStatus::Error(_) | HarnessStatus::AuthRequired(_)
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
                self.set_toast("Waiting for dev server port, will open browser...", ToastKind::Info);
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

    fn revert_selected_snapshot(&mut self) {
        let Some(post) = self.selected_post().cloned() else {
            return;
        };
        let Some(before) = self.snapshots.remove(&post.slug) else {
            self.set_toast("No AI snapshot to revert for this post", ToastKind::Info);
            return;
        };
        match write_post_atomic(&post.path, &before) {
            Ok(()) => {
                self.reload_selected_from_disk();
                self.set_toast(format!("Reverted {} to pre-AI snapshot", post.slug), ToastKind::Success);
            }
            Err(err) => {
                self.snapshots.insert(post.slug, before);
                self.set_toast(format!("Failed to revert: {err}"), ToastKind::Error);
            }
        }
    }

    fn confirm_delete_post(&mut self, slug: &str) {
        if let Some(post) = self.posts.iter().find(|p| p.slug == slug) {
            let path = post.path.clone();
            match delete_post(&path) {
                Ok(()) => {
                    self.snapshots.remove(slug);
                    self.reload_posts(None);
                    self.preview_scroll = 0;
                    self.set_toast(format!("Deleted {slug}"), ToastKind::Info);
                }
                Err(err) => self.set_toast(err.to_string(), ToastKind::Error),
            }
        }
    }

    fn select_next_post(&mut self) {
        if self.filtered_indices.is_empty() {
            return;
        }
        self.selected_idx = (self.selected_idx + 1).min(self.filtered_indices.len() - 1);
        self.preview_scroll = 0;
    }

    fn select_prev_post(&mut self) {
        if self.filtered_indices.is_empty() {
            return;
        }
        self.selected_idx = self.selected_idx.saturating_sub(1);
        self.preview_scroll = 0;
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
        self.preview.stop();
        self.harness.send(HarnessCommand::Shutdown);
        self.should_quit = true;
    }
}
