use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;

use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, List, ListItem, Padding, Paragraph, Wrap,
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::config::FieldKind;
use crate::content::{DiffTag, compute_diff_hunks};
use crate::git::GitFileKind;
use crate::harness::acp::pick_allow_option;
use crate::harness::HarnessStatus;
use crate::preview::PreviewStatus;
use crate::theme::{self, Mocha};
use crate::tui::app::{
    App, ChatRole, FocusPane, GitPublishState, Modal, ProviderPickerState, ToastKind, TrashConfirm,
    TrashModalState,
};
use crate::tui::form::FormMode;
use crate::tui::markdown::render_markdown;

const SPINNER: &[&str] = &["◐", "◓", "◑", "◒"];

fn spinner(app: &App) -> &'static str {
    SPINNER[(app.tick_count as usize) % SPINNER.len()]
}

/// Wrapped paragraphs that are expensive to rebuild (Markdown parsing, diffing, word wrapping),
/// kept between frames for as long as the text they were built from is unchanged.
#[derive(Default)]
pub struct RenderCache {
    preview: CachedParagraph,
    chat: CachedParagraph,
    diff: CachedParagraph,
}

#[derive(Default)]
struct CachedParagraph {
    /// Hash of everything the paragraph was built from, including the wrap width.
    key: Option<u64>,
    para: Paragraph<'static>,
    wrapped_lines: usize,
    is_empty: bool,
}

impl CachedParagraph {
    /// Rebuild the paragraph with `build` only when `inputs` or `width` changed since last frame.
    fn update(&mut self, inputs: impl Hash, width: u16, build: impl FnOnce() -> Vec<Line<'static>>) {
        let mut hasher = DefaultHasher::new();
        (width, inputs).hash(&mut hasher);
        let key = Some(hasher.finish());
        if self.key != key {
            let lines = build();
            self.is_empty = lines.is_empty();
            self.para = Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false });
            self.wrapped_lines = self.para.line_count(width.max(1));
            self.key = key;
        }
    }

    /// Draw the paragraph scrolled to `pick_scroll(max_scroll)` and return that maximum.
    fn render(&mut self, frame: &mut Frame, area: Rect, pick_scroll: impl FnOnce(u16) -> u16) -> u16 {
        let max = max_scroll(self.wrapped_lines, area.height);
        let para = std::mem::take(&mut self.para).scroll((pick_scroll(max), 0));
        frame.render_widget(&para, area);
        self.para = para;
        max
    }
}

/// Draw wrapped `lines` scrolled to `pick_scroll(max_scroll)` and return that maximum.
fn render_scrolled(
    frame: &mut Frame,
    area: Rect,
    lines: Vec<Line<'static>>,
    pick_scroll: impl FnOnce(u16) -> u16,
) -> u16 {
    let para = Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false });
    let max = max_scroll(para.line_count(area.width.max(1)), area.height);
    frame.render_widget(para.scroll((pick_scroll(max), 0)), area);
    max
}

fn max_scroll(wrapped_lines: usize, view_height: u16) -> u16 {
    wrapped_lines
        .saturating_sub(view_height as usize)
        .min(u16::MAX as usize) as u16
}

/// Rounded, fully bordered block: the frame of every pane and modal.
fn panel<'a>(title: impl Into<Line<'a>>, border: Style, style: Style) -> Block<'a> {
    Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(border)
        .style(style)
}

/// Workspace pane frame, highlighted while the pane has keyboard focus.
fn pane<'a>(title: impl Into<Line<'a>>, focused: bool) -> Block<'a> {
    let border = if focused {
        theme::border_focused()
    } else {
        theme::border_unfocused()
    };
    panel(title, border, theme::base())
}

/// Style of a pane title or field label, emphasised while it is the active one.
fn title_style(active: bool) -> Style {
    if active {
        theme::title_focused()
    } else {
        theme::title_unfocused()
    }
}

fn field_box_style(active: bool) -> Style {
    if active {
        theme::fg(Mocha::TEXT).bg(Mocha::SURFACE1)
    } else {
        theme::fg(Mocha::SUBTEXT1).bg(Mocha::SURFACE0)
    }
}

/// Background of a list row inside a modal; dimmer while another control has the focus.
fn row_bg(selected: bool, list_focused: bool) -> Color {
    match (selected, list_focused) {
        (true, true) => Mocha::SURFACE1,
        (true, false) => Mocha::SURFACE0,
        (false, _) => Mocha::MANTLE,
    }
}

fn row_marker(selected: bool, bg: Color) -> Span<'static> {
    Span::styled(if selected { "▎" } else { " " }, theme::bold(Mocha::MAUVE).bg(bg))
}

/// A line of key badges each followed by its label; an empty label leaves the badge on its own.
fn hints(pairs: &[(&'static str, &'static str)]) -> Line<'static> {
    let mut spans = Vec::with_capacity(pairs.len() * 2);
    for &(key, label) in pairs {
        spans.push(Span::styled(key, theme::key_hint()));
        if !label.is_empty() {
            spans.push(Span::styled(label, theme::subtext()));
        }
    }
    Line::from(spans)
}

pub fn draw(frame: &mut Frame, app: &mut App) {
    let area = frame.area();
    frame.render_widget(Block::default().style(theme::base()), area);

    // Graceful guard on ultra-tiny terminals so header/footer never collapse into garbage
    if area.width < 30 || area.height < 8 {
        let msg = Paragraph::new(format!(
            "galley\nTerminal too small ({}×{})\nNeed ≥ 30×8",
            area.width, area.height
        ))
        .alignment(Alignment::Center)
        .style(theme::muted())
        .wrap(Wrap { trim: true });
        frame.render_widget(msg, area);
        return;
    }

    // Header bar, main workspace, footer / Neovim-style `/` search / toast bar
    let [header, workspace, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .areas(area);

    draw_header(frame, app, header);
    draw_workspace(frame, app, workspace);
    draw_footer(frame, app, footer);

    // Render active modal on top
    let app = &*app;
    match &app.modal {
        Modal::None => {}
        Modal::Form(_) => draw_form_modal(frame, app, area),
        Modal::ConfirmDelete { slug, title, .. } => draw_delete_modal(frame, slug, title, area),
        Modal::ConfirmRevert {
            slug,
            edited_after_ai,
            ..
        } => draw_revert_modal(frame, slug, *edited_after_ai, area),
        Modal::ConfirmDiscardInlineEdit { quit_after } => {
            draw_discard_modal(frame, "Unsaved Inline Edits", "inline edits", *quit_after, area)
        }
        Modal::ConfirmDiscardForm { quit_after } => {
            draw_discard_modal(frame, "Unsaved Form", "metadata form changes", *quit_after, area)
        }
        Modal::Diff { scroll } => draw_diff_modal(frame, app, *scroll, area),
        Modal::ServerLogs { scroll, follow } => draw_logs_modal(frame, app, *scroll, *follow, area),
        Modal::ProviderPicker(picker) => draw_provider_picker_modal(frame, app, picker, area),
        Modal::GitPublish(git_state) => draw_git_publish_modal(frame, app, git_state, area),
        Modal::Trash(trash_state) => draw_trash_modal(frame, app, trash_state, area),
        Modal::Help { scroll } => draw_help_modal(frame, app, *scroll, area),
    }
}

fn draw_header(frame: &mut Frame, app: &App, area: Rect) {
    let provider = &app.harness.provider;
    let idle_pill = theme::fg(Mocha::OVERLAY1).bg(Mocha::SURFACE0);

    // Right-hand pills in display order as (keep_priority, pill): [status] [preview] [auto] [ai].
    // When width is tight the lowest priority goes first: preview (0), status (1), auto (2), ai (3).
    let mut pills: Vec<(u8, Span<'static>)> = Vec::new();

    if !app.pending_permissions.is_empty() && !app.chat_open {
        pills.push((1, Span::styled(" ⚠ approve [a] ", theme::pill(Mocha::PEACH))));
    } else if app.inline_editor.is_some() {
        pills.push((1, Span::styled(" ✎ INLINE ", theme::pill(Mocha::PEACH))));
    } else if app.selected_post().is_some_and(|post| app.post_has_diff(post)) {
        pills.push((1, Span::styled(" Δ AI [v] ", theme::pill(Mocha::TEAL))));
    }

    let preview_pill = match &app.preview.status {
        PreviewStatus::Running { port } => {
            Span::styled(format!(" ● :{port} "), theme::pill(Mocha::GREEN))
        }
        PreviewStatus::Starting => {
            Span::styled(format!(" {} dev ", spinner(app)), theme::pill(Mocha::YELLOW))
        }
        PreviewStatus::Failed(_) => Span::styled(" ✕ dev ", theme::pill(Mocha::RED)),
        PreviewStatus::Stopped => Span::styled(" ○ dev ", idle_pill),
    };
    pills.push((0, preview_pill));

    if provider.auto_approve {
        pills.push((2, Span::styled(" AUTO ", theme::pill(Mocha::PEACH))));
    } else if app.auto_off_pending_next_turn() {
        pills.push((2, Span::styled(" AUTO… ", theme::pill(Mocha::YELLOW))));
    }

    let ai_pill = match &app.harness_status {
        HarnessStatus::Ready { agent_name } => Span::styled(
            format!(" ✦ {} ", short_agent_name(agent_name)),
            theme::pill(Mocha::LAVENDER),
        ),
        HarnessStatus::Thinking => {
            Span::styled(format!(" {} AI ", spinner(app)), theme::pill(Mocha::PEACH))
        }
        HarnessStatus::Connecting => Span::styled(
            format!(" {} {} ", spinner(app), short_agent_name(&provider.id)),
            theme::pill(Mocha::YELLOW),
        ),
        HarnessStatus::AuthRequired(_) => Span::styled(" ⚠ auth ", theme::pill(Mocha::YELLOW)),
        HarnessStatus::Error(_) => Span::styled(" ✕ AI ", theme::pill(Mocha::RED)),
        HarnessStatus::Disconnected => {
            Span::styled(format!(" ✦ {} ", short_agent_name(&provider.id)), idle_pill)
        }
    };
    pills.push((3, ai_pill));

    let max_right = (area.width as usize) / 2;
    let total_width = |pills: &[(u8, Span)]| {
        pills.iter().map(|(_, pill)| pill.width()).sum::<usize>() + pills.len().saturating_sub(1)
    };
    while pills.len() > 1 && total_width(&pills) > max_right {
        let lowest = (0..pills.len()).min_by_key(|&i| (pills[i].0, i)).unwrap_or(0);
        pills.remove(lowest);
    }
    let right_w = total_width(&pills).min(max_right);
    let mut right_spans = Vec::with_capacity(pills.len() * 2);
    for (i, (_, pill)) in pills.into_iter().enumerate() {
        if i > 0 {
            right_spans.push(Span::raw(" "));
        }
        right_spans.push(pill);
    }

    let left_budget = (area.width as usize).saturating_sub(right_w + 1);
    let mut left_spans = vec![Span::styled(" galley ", theme::pill(Mocha::MAUVE))];
    let mut used = 8usize;

    let site_name = sanitize_single_line(&app.project.config.site.name);
    if left_budget > used + 4 {
        let name_budget = (left_budget - used - 1).min(24);
        let name_str = truncate_ellipsis(&site_name, name_budget);
        left_spans.push(Span::raw(" "));
        used += 1 + name_str.width();
        left_spans.push(Span::styled(name_str, theme::bold(Mocha::TEXT)));
    }

    let count_str = format!(" ({})", app.posts.len());
    if used + count_str.width() <= left_budget {
        used += count_str.width();
        left_spans.push(Span::styled(count_str, theme::muted()));
    }

    if let Some(post) = app.selected_post()
        && left_budget > used + 8
    {
        let sep = " │ ";
        let fname = format!("{}.{}", post.slug, app.project.config.site.extension);
        let rem = left_budget.saturating_sub(used + sep.width());
        if rem >= 4 {
            left_spans.push(Span::styled(sep, theme::fg(Mocha::SURFACE2)));
            left_spans.push(Span::styled(
                truncate_ellipsis(&fname, rem),
                theme::fg(Mocha::SAPPHIRE),
            ));
        }
    }

    let [left, right] =
        Layout::horizontal([Constraint::Min(10), Constraint::Length(right_w as u16)]).areas(area);
    frame.render_widget(
        Paragraph::new(Line::from(left_spans)).style(theme::surface()),
        left,
    );
    frame.render_widget(
        Paragraph::new(Line::from(right_spans))
            .alignment(Alignment::Right)
            .style(theme::surface()),
        right,
    );
}

fn draw_workspace(frame: &mut Frame, app: &mut App, area: Rect) {
    let columns = if app.chat_open {
        Layout::horizontal([
            Constraint::Percentage(24),
            Constraint::Percentage(42),
            Constraint::Percentage(34),
        ])
        .split(area)
    } else {
        Layout::horizontal([Constraint::Percentage(28), Constraint::Percentage(72)]).split(area)
    };
    let chat_area = columns.get(2).copied();

    app.posts_area.set(columns[0]);
    app.preview_area.set(columns[1]);
    app.chat_area.set(chat_area.unwrap_or_default());

    draw_posts_sidebar(frame, app, columns[0]);
    if app.inline_editor.is_some() {
        draw_inline_editor_pane(frame, app, columns[1]);
    } else {
        draw_preview_pane(frame, app, columns[1]);
    }
    if let Some(chat_area) = chat_area {
        draw_chat_drawer(frame, app, chat_area);
    }
}

fn draw_posts_sidebar(frame: &mut Frame, app: &mut App, area: Rect) {
    let focused = app.focus == FocusPane::Posts && app.inline_editor.is_none();

    let label = sanitize_single_line(&app.project.config.site.label);
    let mut title_spans = vec![Span::styled(
        format!(" {label} ({}/{}) ", app.filtered_indices.len(), app.posts.len()),
        title_style(focused),
    )];

    // When a search filter is committed (not currently typing in bottom bar), show a crisp pill on the border!
    if !app.filter_query.is_empty() && !app.filter_active {
        let max_q = (area.width as usize).saturating_sub(20).max(4);
        let q_short = truncate_ellipsis(&app.filter_query, max_q);
        title_spans.push(Span::styled(
            format!(" /{q_short} "),
            theme::pill(Mocha::PEACH),
        ));
    } else {
        for other in &app.project.config.collections {
            let name = sanitize_single_line(&other.name);
            title_spans.push(Span::styled(format!("· {name} "), theme::muted()));
        }
    }

    let block = pane(Line::from(title_spans), focused);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if app.filtered_indices.is_empty() {
        let empty_msg = if app.posts.is_empty() {
            format!("No {} yet.\nPress [n] to create one.", label.to_lowercase())
        } else {
            format!("No matching {}.\nPress [Esc] to clear filter.", label.to_lowercase())
        };
        frame.render_widget(
            Paragraph::new(empty_msg)
                .style(theme::muted())
                .wrap(Wrap { trim: true }),
            inner,
        );
        return;
    }

    // Only rows that can end up on screen are formatted: the list scrolls just far enough to
    // show the selection, so the visible window always lies within a page of the old offset
    // or of the selection. Rows outside it only need the right height.
    let page = inner.height as usize / 2 + 1;
    let (first, last) = (
        app.list_state.offset().min(app.selected_idx),
        app.list_state.offset().max(app.selected_idx),
    );
    let on_screen = first.saturating_sub(page)..last + page + 1;

    let row_budget = inner.width.saturating_sub(3) as usize;
    let items: Vec<ListItem> = app
        .filtered_indices
        .iter()
        .enumerate()
        .map(|(row, &idx)| {
            if !on_screen.contains(&row) {
                return ListItem::new(vec![Line::default(), Line::default()]);
            }
            let post = &app.posts[idx];
            let modified_dot = if app.post_has_diff(post) {
                Span::styled("● ", theme::fg(Mocha::TEAL))
            } else {
                Span::raw("  ")
            };

            let title_clean = sanitize_single_line(&post.title());
            let title_fit = truncate_ellipsis(&title_clean, row_budget.saturating_sub(1));
            let title_line = Line::from(vec![
                modified_dot,
                Span::styled(title_fit, theme::fg(Mocha::TEXT)),
            ]);

            let date_short = shorten_date(&post.date());
            let tags_preview = post
                .tags()
                .into_iter()
                .take(2)
                .collect::<Vec<_>>()
                .join(", ");

            let mut meta_spans = vec![Span::raw("  ")];
            let mut meta_rem = row_budget.saturating_sub(1);
            if !date_short.is_empty() && meta_rem > 0 {
                let d_fit = truncate_ellipsis(&date_short, meta_rem);
                meta_rem = meta_rem.saturating_sub(d_fit.width());
                meta_spans.push(Span::styled(d_fit, theme::fg(Mocha::OVERLAY1)));
            }
            if !tags_preview.is_empty() && meta_rem > 4 {
                if !date_short.is_empty() {
                    meta_spans.push(Span::styled(" · ", theme::fg(Mocha::SURFACE2)));
                    meta_rem = meta_rem.saturating_sub(3);
                }
                let t_fit = truncate_ellipsis(&sanitize_single_line(&tags_preview), meta_rem);
                meta_spans.push(Span::styled(t_fit, theme::fg(Mocha::TEAL)));
            }

            ListItem::new(vec![title_line, Line::from(meta_spans)])
        })
        .collect();

    app.list_state.select(Some(app.selected_idx));

    let list = List::new(items)
        .highlight_style(theme::selected_row())
        .highlight_symbol("▎");

    frame.render_stateful_widget(list, inner, &mut app.list_state);
}

fn draw_inline_editor_pane(frame: &mut Frame, app: &mut App, area: Rect) {
    let Some(ed) = app.inline_editor.as_mut() else {
        return;
    };

    let dirty_mark = if ed.dirty { "● " } else { "" };
    let conflict_hint = if ed.save_conflict {
        " · Ctrl+F Overwrite"
    } else {
        ""
    };
    let title = format!(
        " {dirty_mark}Editing {} (Ln {}, Col {}) · Ctrl+S Save{conflict_hint} · Esc Cancel ",
        ed.target_slug,
        ed.row + 1,
        ed.col + 1
    );

    let block = panel(
        Span::styled(
            truncate_ellipsis(&title, area.width.saturating_sub(2) as usize),
            theme::bold(Mocha::PEACH),
        ),
        theme::fg(Mocha::PEACH),
        theme::base(),
    );
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width < 4 || inner.height == 0 {
        return;
    }

    let line_num_digits = ed.lines.len().max(1).to_string().len().max(3);
    let gutter_w = line_num_digits + 3; // "{num} │ "
    let text_w = (inner.width as usize).saturating_sub(gutter_w).max(1);
    let cursor_style = theme::fg(Mocha::CRUST).bg(Mocha::PEACH);

    let mut visual_lines: Vec<Line<'static>> = Vec::new();
    let mut cursor_visual_row: usize = 0;

    for (line_idx, line_text) in ed.lines.iter().enumerate() {
        let is_cursor_line = line_idx == ed.row;
        // Each char with its display width (`\t` -> 4 spaces, wide CJK/emoji -> 2 cols)
        let chars: Vec<(char, usize)> = line_text
            .chars()
            .map(|ch| {
                let width = if ch == '\t' {
                    4
                } else {
                    UnicodeWidthChar::width(ch).unwrap_or(0)
                };
                (ch, width)
            })
            .collect();
        let char_count = chars.len();
        let cursor_col = ed.col.min(char_count);

        // Partition the chars into display-width-bounded visual rows
        let mut rows: Vec<Range<usize>> = Vec::new();
        let (mut row_start, mut row_w) = (0, 0);
        for (i, &(_, width)) in chars.iter().enumerate() {
            if row_w > 0 && row_w + width > text_w {
                rows.push(row_start..i);
                row_start = i;
                row_w = 0;
            }
            row_w += width;
        }
        // If cursor is at EOL and current row is already completely full, give EOL its own visual row so cursor stays visible!
        let cursor_at_eol = is_cursor_line && cursor_col == char_count;
        let eol_needs_new_row = cursor_at_eol && row_start < char_count && row_w >= text_w;
        rows.push(row_start..char_count);
        if eol_needs_new_row {
            rows.push(char_count..char_count);
        }

        let (gutter_style, text_style) = if is_cursor_line {
            (theme::bold(Mocha::PEACH), theme::fg(Mocha::TEXT).bg(Mocha::SURFACE0))
        } else {
            (theme::fg(Mocha::SURFACE2), theme::fg(Mocha::TEXT))
        };
        let total_rows = rows.len();
        for (r_idx, row) in rows.into_iter().enumerate() {
            let gutter_str = if r_idx == 0 {
                format!("{:>width$} │ ", line_idx + 1, width = line_num_digits)
            } else {
                format!("{} │ ", " ".repeat(line_num_digits))
            };
            let mut spans = vec![Span::styled(gutter_str, gutter_style)];

            let mut before = String::new();
            let mut cursor_str: Option<String> = None;
            let mut after = String::new();
            let push_char = |text: &mut String, ch: char| {
                if ch == '\t' {
                    text.push_str("    ");
                } else {
                    text.push(ch);
                }
            };

            for i in row {
                let (ch, width) = chars[i];
                if is_cursor_line && i == cursor_col {
                    cursor_visual_row = visual_lines.len();
                    // If cursor lands on a zero-width combining mark, render a highlighted space so it's visible!
                    let mut shown = String::new();
                    push_char(&mut shown, if width == 0 { ' ' } else { ch });
                    cursor_str = Some(shown);
                } else if cursor_str.is_some() {
                    push_char(&mut after, ch);
                } else {
                    push_char(&mut before, ch);
                }
            }

            if cursor_at_eol && r_idx + 1 == total_rows {
                cursor_visual_row = visual_lines.len();
                cursor_str = Some(" ".to_string());
            }

            if !before.is_empty() {
                spans.push(Span::styled(before, text_style));
            }
            if let Some(c) = cursor_str {
                spans.push(Span::styled(c, cursor_style));
            }
            if !after.is_empty() {
                spans.push(Span::styled(after, text_style));
            }

            visual_lines.push(Line::from(spans));
        }
    }

    ed.ensure_visual_row_visible(cursor_visual_row, inner.height);
    ed.scroll = ed.scroll.min(max_scroll(visual_lines.len(), inner.height));

    let visible: Vec<Line<'static>> = visual_lines
        .into_iter()
        .skip(ed.scroll as usize)
        .take(inner.height as usize)
        .collect();

    frame.render_widget(Paragraph::new(Text::from(visible)), inner);
}

fn draw_preview_pane(frame: &mut Frame, app: &App, area: Rect) {
    let focused = app.focus == FocusPane::Preview;
    let mode_label = if app.raw_markdown {
        " Raw Markdown "
    } else {
        " Preview "
    };

    let block = pane(Span::styled(mode_label, title_style(focused)), focused);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let Some(post) = app.selected_post() else {
        app.max_preview_scroll.set(0);
        frame.render_widget(
            Paragraph::new("Select or create a post ([n]) to preview it here.")
                .style(theme::muted())
                .wrap(Wrap { trim: true }),
            inner,
        );
        return;
    };

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let mut cache = app.render_cache.borrow_mut();
    let pick_scroll = |max: u16| app.preview_scroll.min(max);

    if app.raw_markdown {
        cache.preview.update((true, &post.raw), inner.width, || {
            post.raw
                .lines()
                .enumerate()
                .map(|(idx, line)| {
                    Line::from(vec![
                        Span::styled(format!("{:>3} │ ", idx + 1), theme::fg(Mocha::SURFACE2)),
                        Span::styled(line.replace('\t', "    "), theme::fg(Mocha::TEXT)),
                    ])
                })
                .collect()
        });
        let max = cache.preview.render(frame, inner, pick_scroll);
        app.max_preview_scroll.set(max);
        return;
    }

    // Rendered mode: dynamically sized frontmatter card + dedicated 1-row divider + width-aware Markdown body
    let separator = Span::styled("  ·  ", theme::fg(Mocha::SURFACE2));
    let mut facts = Vec::new();
    if post.fields.iter().any(|(name, _)| name == "date") {
        let date = Some(post.date()).filter(|d| !d.is_empty());
        let date = date.unwrap_or_else(|| "No date".to_string());
        facts.extend([Span::styled(date, theme::fg(Mocha::SAPPHIRE)), separator.clone()]);
    }
    facts.extend([
        Span::styled(format!("{} words", post.word_count()), theme::fg(Mocha::OVERLAY1)),
        separator,
        Span::styled(format!("/{}", post.slug), theme::fg(Mocha::OVERLAY1)),
    ]);
    let mut meta_lines = vec![
        Line::from(Span::styled(
            sanitize_single_line(&post.title()),
            theme::bold(Mocha::MAUVE),
        )),
        Line::from(facts),
    ];

    let description = post.description();
    if !description.trim().is_empty() {
        meta_lines.push(Line::from(Span::styled(
            sanitize_single_line(&description),
            theme::fg(Mocha::SUBTEXT1).add_modifier(Modifier::ITALIC),
        )));
    }

    let tags = post.tags();
    if !tags.is_empty() {
        let mut tag_spans = Vec::new();
        for tag in tags {
            tag_spans.push(Span::styled(
                format!(" #{} ", sanitize_single_line(&tag)),
                theme::tag_chip(),
            ));
            tag_spans.push(Span::raw(" "));
        }
        meta_lines.push(Line::from(tag_spans));
    }

    let meta_para = Paragraph::new(Text::from(meta_lines)).wrap(Wrap { trim: true });
    let needed_meta_h = meta_para.line_count(inner.width).min(u16::MAX as usize) as u16;
    let max_meta_h = (inner.height / 2).max(2);

    // The divider gets its own row so it is never pushed off
    let [meta_area, divider, body] = Layout::vertical([
        Constraint::Length(needed_meta_h.min(max_meta_h)),
        Constraint::Length(1),
        Constraint::Min(1),
    ])
    .areas(inner);

    frame.render_widget(meta_para, meta_area);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            "─".repeat(divider.width as usize),
            theme::fg(Mocha::SURFACE1),
        ))),
        divider,
    );

    cache.preview.update((false, &post.body), body.width, || {
        render_markdown(&post.body, body.width).lines
    });
    let max = cache.preview.render(frame, body, pick_scroll);
    app.max_preview_scroll.set(max);
}

fn draw_chat_drawer(frame: &mut Frame, app: &App, area: Rect) {
    let focused = app.focus == FocusPane::Chat && app.inline_editor.is_none();
    let provider = &app.harness.provider;
    let drawer_title = match &provider.model {
        Some(model) => format!(" AI ({} · {}) ", provider.id, model),
        None => format!(" AI ({}) ", provider.id),
    };
    let auto_badge = if provider.auto_approve {
        Some((" AUTO ", Mocha::PEACH))
    } else if app.auto_off_pending_next_turn() {
        Some((" AUTO… ", Mocha::YELLOW))
    } else {
        None
    }
    .filter(|_| area.width >= 14);
    let badge_reserve = auto_badge.map_or(2, |(text, _)| text.width() + 3);
    let title_budget = area.width.saturating_sub(badge_reserve as u16) as usize;
    let mut title_spans = vec![Span::styled(
        truncate_ellipsis(&drawer_title, title_budget),
        title_style(focused),
    )];
    if let Some((badge_text, badge_color)) = auto_badge {
        title_spans.push(Span::styled(badge_text, theme::pill(badge_color)));
        title_spans.push(Span::raw(" "));
    }
    let block = pane(Line::from(title_spans), focused);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width < 6 || inner.height < 3 {
        return;
    }

    // Build permission bar first so we know its exact wrapped height and always reserve space for options
    let perm_widget_and_h = app.pending_permissions.front().map(|perm| {
        let queue_suffix = if app.pending_permissions.len() > 1 {
            format!(" (+{})", app.pending_permissions.len() - 1)
        } else {
            String::new()
        };
        let has_allow_once = pick_allow_option(&perm.options, false).is_some();
        let has_allow_always = pick_allow_option(&perm.options, true).is_some();
        let perm_inner_w = inner.width.saturating_sub(2).max(1);

        // The answer keys in display order: (key, badge style, offered by the agent).
        let keys = [
            ("y", theme::success_style(), has_allow_once),
            ("a", theme::bold(Mocha::BLUE), has_allow_always),
            ("A", theme::bold(Mocha::PEACH), has_allow_once),
            ("n", theme::error_style(), true),
        ];
        let options_line = |sep: &'static str, glue: &str, labels: [Option<String>; 4]| {
            let mut spans = Vec::new();
            for ((key, style, offered), label) in keys.iter().zip(labels) {
                if !offered {
                    continue;
                }
                if !spans.is_empty() {
                    spans.push(Span::raw(sep));
                }
                spans.push(Span::styled(format!("[{key}]{glue}"), *style));
                if let Some(label) = label {
                    spans.push(Span::styled(label, theme::fg(Mocha::SUBTEXT1)));
                }
            }
            Paragraph::new(Line::from(spans)).wrap(Wrap { trim: true })
        };

        // Cap each label and join badge+label with NBSP so pairs never split or hide `[A]`/`[n]`.
        let agent_label = |is_kind: fn(&str) -> bool, fallback: &str| {
            let name = perm.options.iter().find(|o| is_kind(&o.kind)).map(|o| o.name.as_str());
            let capped = truncate_ellipsis(&sanitize_single_line(name.unwrap_or(fallback)), 16);
            Some(capped.replace(' ', "\u{00a0}"))
        };
        let wide_para = options_line(
            "  ",
            "\u{00a0}",
            [
                agent_label(|kind| kind == "allow_once", "Allow"),
                agent_label(|kind| kind == "allow_always", "Always"),
                Some("Auto".to_string()),
                agent_label(|kind| kind.starts_with("reject"), "Reject"),
            ],
        );
        // Compact self-explanatory single-token labels (no internal spaces so tokens never split).
        let compact_para = options_line(" ", "", ["es", "lways", "uto", "o"].map(|l| Some(l.to_string())));
        // Ultra-compact fallback for tiny drawers (e.g. 40x12) so every key stays visible.
        let tiny_para = options_line(" ", "", [None, None, None, None]);

        let title_para = Paragraph::new(Line::from(Span::styled(
            format!("{} ({})", sanitize_single_line(&perm.title), perm.kind),
            theme::fg(Mocha::TEXT),
        )))
        .wrap(Wrap { trim: true });

        let max_perm_total = inner.height.saturating_sub(3).max(3);
        let max_inner_h = max_perm_total.saturating_sub(2).max(1);

        let wide_lines = wide_para.line_count(perm_inner_w);
        let opts_para = if perm_inner_w >= 34 && wide_lines <= 2 && wide_lines <= max_inner_h as usize
        {
            wide_para
        } else if compact_para.line_count(perm_inner_w) <= max_inner_h as usize {
            compact_para
        } else {
            tiny_para
        };

        let opts_h = (opts_para.line_count(perm_inner_w).max(1) as u16).min(max_inner_h);
        let title_budget_h = max_inner_h.saturating_sub(opts_h);
        let title_h = (title_para.line_count(perm_inner_w).clamp(1, 3) as u16).min(title_budget_h);
        let total_h = (title_h + opts_h + 2).min(max_perm_total);
        (title_para, opts_para, title_h, opts_h, queue_suffix, total_h)
    });

    let perm_height = perm_widget_and_h.as_ref().map_or(0, |perm| perm.5);

    // Give permission bar and prompt box priority over transcript (`Min(0)`) on short terminals
    let [transcript, perm_area, prompt_area] = Layout::vertical([
        Constraint::Min(0),
        Constraint::Length(perm_height),
        Constraint::Length(3),
    ])
    .areas(inner);

    if transcript.height > 0 {
        let thinking = (app.harness_status == HarnessStatus::Thinking)
            .then(|| (spinner(app), &app.thought_preview));
        let mut cache = app.render_cache.borrow_mut();
        cache.chat.update((&app.chat_messages, thinking), transcript.width, || {
            let mut lines = chat_transcript_lines(app, transcript.width);
            if let Some((spin, thought)) = thinking {
                let detail = thought
                    .as_deref()
                    .map(|t| t.replace('\n', " "))
                    .unwrap_or_else(|| "Thinking...".to_string());
                lines.push(Line::from(vec![
                    Span::styled(format!("{spin}  "), theme::fg(Mocha::PEACH)),
                    Span::styled(
                        detail,
                        theme::fg(Mocha::OVERLAY1).add_modifier(Modifier::ITALIC),
                    ),
                ]));
            }
            lines
        });
        // Keep empty-state instructions anchored at top (0); auto-scroll live conversation to bottom!
        let max = cache.chat.render(frame, transcript, |max| {
            if app.chat_messages.is_empty() {
                0
            } else if app.chat_auto_scroll {
                max
            } else {
                app.chat_scroll.min(max)
            }
        });
        app.last_chat_max_scroll.set(max);
    }

    if let Some((title_para, opts_para, title_h, opts_h, queue_suffix, _)) = perm_widget_and_h {
        let perm_block = panel(
            Span::styled(format!(" Permission{queue_suffix} "), theme::warning_style()),
            theme::fg(Mocha::PEACH),
            theme::bg(Mocha::MANTLE),
        );
        let perm_inner = perm_block.inner(perm_area);
        frame.render_widget(perm_block, perm_area);
        let [title_area, opts_area] =
            Layout::vertical([Constraint::Length(title_h), Constraint::Length(opts_h)])
                .areas(perm_inner);
        if title_h > 0 {
            frame.render_widget(title_para, title_area);
        }
        frame.render_widget(opts_para, opts_area);
    }

    // Horizontally scrolling prompt input so the end of what you're typing and the `▌` cursor are ALWAYS visible!
    let cursor = if focused && app.pending_permissions.is_empty() {
        "▌"
    } else {
        ""
    };
    let input_block = panel(
        Span::styled(" Prompt ", theme::muted()),
        if focused {
            theme::fg(Mocha::LAVENDER)
        } else {
            theme::border_unfocused()
        },
        theme::bg(Mocha::MANTLE),
    );

    let prompt_inner_w = prompt_area.width.saturating_sub(2) as usize;
    let visible_input = tail_by_display_width(&app.chat_input, prompt_inner_w.saturating_sub(1));

    frame.render_widget(
        Paragraph::new(format!("{visible_input}{cursor}"))
            .style(theme::fg(Mocha::TEXT))
            .block(input_block),
        prompt_area,
    );
}

fn chat_transcript_lines(app: &App, width: u16) -> Vec<Line<'static>> {
    let plain = |text: &'static str, style: Style| Line::from(Span::styled(text, style));
    if app.chat_messages.is_empty() {
        return vec![
            plain(
                "Ask AI to improve structure, tighten prose, fix typos, or suggest tags/description.",
                theme::muted(),
            ),
            Line::default(),
            plain("Examples:", theme::bold(Mocha::LAVENDER)),
            plain(" • Tighten the intro and add clearer headings", theme::subtext()),
            plain(" • Write a punchy description and suggest tags", theme::subtext()),
            plain(" • Review this post without editing it yet", theme::subtext()),
            Line::default(),
            plain(
                "Snapshots are saved before each AI turn (Tab out, then [v] diff / [u] revert).",
                theme::muted(),
            ),
        ];
    }

    let mut lines: Vec<Line<'static>> = Vec::new();
    for msg in &app.chat_messages {
        match &msg.role {
            ChatRole::User => {
                lines.push(Line::from(vec![
                    Span::styled("you ", theme::bold(Mocha::BLUE)),
                    Span::styled(msg.content.clone(), theme::fg(Mocha::TEXT)),
                ]));
                lines.push(Line::default());
            }
            ChatRole::Assistant => {
                lines.push(plain("assistant", theme::bold(Mocha::MAUVE)));
                lines.extend(render_markdown(&msg.content, width).lines);
                lines.push(Line::default());
            }
            ChatRole::Tool { status, .. } => {
                let status_color = match status.as_str() {
                    "completed" => Mocha::GREEN,
                    "failed" | "error" => Mocha::RED,
                    _ => Mocha::YELLOW,
                };
                lines.push(Line::from(vec![
                    Span::styled("⚙  ", theme::fg(status_color)),
                    Span::styled(msg.content.clone(), theme::fg(Mocha::SUBTEXT0)),
                    Span::styled(format!(" [{status}]"), theme::fg(status_color)),
                ]));
            }
            ChatRole::System => {
                for l in msg.content.lines() {
                    lines.push(Line::from(Span::styled(
                        l.to_string(),
                        theme::fg(Mocha::PEACH),
                    )));
                }
                lines.push(Line::default());
            }
        }
    }
    lines
}

fn draw_form_modal(frame: &mut Frame, app: &App, area: Rect) {
    let Some(form) = &app.form else {
        return;
    };

    let popup = centered_rect(68, 78, area);
    frame.render_widget(Clear, popup);

    let title = match form.mode {
        FormMode::NewPost => {
            format!(" New in {} ", sanitize_single_line(&app.project.config.site.label))
        }
        FormMode::EditMetadata => " Edit Frontmatter ".to_string(),
    };

    let block = panel(
        Span::styled(title, theme::title_focused()),
        theme::border_focused(),
        theme::surface(),
    );
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    // The error and footer rows are pinned so validation errors are NEVER off-screen
    let err_h = if form.error.is_some() { 1 } else { 0 };
    let [fields_area, error_area, footer_area] = Layout::vertical([
        Constraint::Min(2),
        Constraint::Length(err_h),
        Constraint::Length(1),
    ])
    .areas(inner);

    let content_w = fields_area.width.max(1);
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut focused_visual_y: usize = 0;
    let mut focused_visual_h: usize = 2;
    let mut running_visual_y: usize = 0;

    let push_counted = |lines: &mut Vec<Line<'static>>, running_y: &mut usize, line: Line<'static>| {
        let rows = Paragraph::new(line.clone())
            .wrap(Wrap { trim: false })
            .line_count(content_w)
            .max(1);
        *running_y += rows;
        lines.push(line);
    };

    for (idx, field) in form.fields.iter().enumerate() {
        let active = idx == form.focused;
        let start_y = running_visual_y;
        let req = if field.spec.required { "*" } else { "" };

        push_counted(
            &mut lines,
            &mut running_visual_y,
            Line::from(Span::styled(
                format!("{}{req}", field.spec.name),
                title_style(active),
            )),
        );

        let val_display = if field.spec.kind == FieldKind::Bool {
            let check = if field.bool_val {
                "[x] true"
            } else {
                "[ ] false"
            };
            format!(" {check}  (Space to toggle)")
        } else {
            let cursor = if active { "▌" } else { "" };
            format!(" {}{cursor}", field.value)
        };
        push_counted(
            &mut lines,
            &mut running_visual_y,
            Line::from(Span::styled(val_display, field_box_style(active))),
        );

        if active && field.spec.kind == FieldKind::List {
            let suggestions = form.tag_suggestions(&app.all_tags);
            if !suggestions.is_empty() {
                let mut spans = vec![Span::styled(" → / Ctrl+Space: ", theme::muted())];
                for (si, s) in suggestions.iter().enumerate() {
                    let chip_style = if si == 0 {
                        theme::pill(Mocha::TEAL)
                    } else {
                        theme::tag_chip()
                    };
                    spans.push(Span::styled(format!(" {s} "), chip_style));
                    spans.push(Span::raw(" "));
                }
                push_counted(&mut lines, &mut running_visual_y, Line::from(spans));
            }
        }

        if active {
            focused_visual_y = start_y;
            focused_visual_h = (running_visual_y - start_y).max(2);
        }
        push_counted(&mut lines, &mut running_visual_y, Line::default());
    }

    if form.mode == FormMode::NewPost {
        let active = form.is_on_slug();
        let start_y = running_visual_y;
        push_counted(
            &mut lines,
            &mut running_visual_y,
            Line::from(Span::styled("slug (filename)", title_style(active))),
        );
        let cursor = if active { "▌" } else { "" };
        let preview_slug = if form.slug.is_empty() {
            form.desired_slug()
        } else {
            form.slug.clone()
        };
        let box_bg = if active {
            Mocha::SURFACE1
        } else {
            Mocha::SURFACE0
        };
        push_counted(
            &mut lines,
            &mut running_visual_y,
            Line::from(Span::styled(
                format!(
                    " {}{cursor}.{}",
                    preview_slug, app.project.config.site.extension
                ),
                theme::fg(Mocha::SAPPHIRE).bg(box_bg),
            )),
        );
        if active {
            focused_visual_y = start_y;
            focused_visual_h = (running_visual_y - start_y).max(2);
        }
    }

    let view_h = fields_area.height as usize;
    let form_scroll = (focused_visual_y + focused_visual_h)
        .saturating_sub(view_h)
        .min(u16::MAX as usize) as u16;

    frame.render_widget(
        Paragraph::new(Text::from(lines))
            .wrap(Wrap { trim: false })
            .scroll((form_scroll, 0)),
        fields_area,
    );

    if let Some(err) = &form.error {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                truncate_ellipsis(&format!(" ✕ {err}"), error_area.width as usize),
                theme::error_style(),
            ))),
            error_area,
        );
    }

    let footer = if footer_area.width >= 56 {
        hints(&[
            (" Ctrl+S ", " Save  "),
            (" Ctrl+E ", " Save+$EDITOR  "),
            (" Esc ", " Cancel"),
        ])
    } else {
        hints(&[("^S", " Save "), ("^E", " Edit "), ("Esc", " Cancel")])
    };
    frame.render_widget(Paragraph::new(footer), footer_area);
}

fn draw_diff_modal(frame: &mut Frame, app: &App, scroll: u16, area: Rect) {
    let popup = centered_rect(84, 84, area);
    frame.render_widget(Clear, popup);

    let block = panel(
        Span::styled(
            " AI Edit Diff  ([u] Revert · [j/k/g/G] Scroll · [Esc] Close) ",
            theme::title_focused(),
        ),
        theme::fg(Mocha::TEAL),
        theme::bg(Mocha::MANTLE),
    );
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let mut no_diff = |message: &'static str| {
        app.max_diff_scroll.set(0);
        frame.render_widget(Paragraph::new(message).style(theme::muted()), inner);
    };
    let (Some(post), Some(snap)) = (app.selected_post(), app.selected_snapshot()) else {
        return no_diff("No diff available.");
    };

    let mut cache = app.render_cache.borrow_mut();
    cache.diff.update((&snap.before_raw, &post.raw), inner.width, || {
        compute_diff_hunks(&snap.before_raw, &post.raw)
            .into_iter()
            .map(|d| {
                let expanded = || d.content.replace('\t', "    ");
                let (text, style) = match d.tag {
                    DiffTag::HunkHeader => (d.content.clone(), theme::bold(Mocha::SAPPHIRE)),
                    DiffTag::Insert => (
                        format!("+ {}", expanded()),
                        theme::fg(Mocha::GREEN).bg(Mocha::SURFACE0),
                    ),
                    DiffTag::Delete => (
                        format!("- {}", expanded()),
                        theme::fg(Mocha::RED).bg(Mocha::SURFACE0),
                    ),
                    DiffTag::Equal => (format!("  {}", expanded()), theme::fg(Mocha::OVERLAY1)),
                };
                Line::from(Span::styled(text, style))
            })
            .collect()
    });
    if cache.diff.is_empty {
        return no_diff("No differences from pre-AI snapshot.");
    }
    let max = cache.diff.render(frame, inner, |max| scroll.min(max));
    app.max_diff_scroll.set(max);
}

fn draw_logs_modal(frame: &mut Frame, app: &App, scroll: u16, follow: bool, area: Rect) {
    let popup = centered_rect(82, 76, area);
    frame.render_widget(Clear, popup);

    let follow_badge = if follow { " [LIVE] " } else { "" };
    let block = panel(
        Span::styled(
            format!(" Preview Server Logs{follow_badge} ([j/k/g/G] · [Esc] Close) "),
            theme::title_focused(),
        ),
        theme::fg(Mocha::BLUE),
        theme::bg(Mocha::MANTLE),
    );
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    if app.preview.logs.is_empty() {
        app.max_logs_scroll.set(0);
        frame.render_widget(
            Paragraph::new("No server output yet. Press [p] to start the dev server.")
                .style(theme::muted()),
            inner,
        );
        return;
    }

    let lines: Vec<Line<'static>> = app
        .preview
        .logs
        .iter()
        .map(|l| Line::from(Span::styled(l.clone(), theme::fg(Mocha::SUBTEXT1))))
        .collect();
    let max = render_scrolled(frame, inner, lines, |max| {
        if follow { max } else { scroll.min(max) }
    });
    app.max_logs_scroll.set(max);
}

/// `[y] <action>  [n/Esc] <cancel>` button row of the confirmation dialogs.
fn confirm_buttons(yes_bg: Color, action: &'static str, cancel: &'static str) -> Line<'static> {
    Line::from(vec![
        Span::styled(" [y] ", theme::pill(yes_bg)),
        Span::styled(action, theme::subtext()),
        Span::styled(" [n/Esc] ", theme::key_hint()),
        Span::styled(cancel, theme::subtext()),
    ])
}

fn draw_confirm_dialog(
    frame: &mut Frame,
    title: &str,
    border_color: Color,
    title_style: Style,
    body_lines: Vec<Line<'static>>,
    buttons: Line<'static>,
    area: Rect,
) {
    let target_w = ((area.width as u32 * 64) / 100)
        .clamp(36, 72)
        .min(area.width.saturating_sub(2) as u32) as u16;
    let inner_w = target_w.saturating_sub(2).max(1);
    let body_para = Paragraph::new(Text::from(body_lines)).wrap(Wrap { trim: true });
    let body_h = body_para.line_count(inner_w).min(u16::MAX as usize) as u16;
    // Borders (2) + body + spacer (1) + pinned buttons row (1)
    let popup_h = (body_h + 4).min(area.height.saturating_sub(2)).max(5);

    let popup = centered_exact(target_w, popup_h, area);
    frame.render_widget(Clear, popup);

    let block = panel(
        Span::styled(format!(" {title} "), title_style),
        theme::fg(border_color),
        theme::bg(Mocha::MANTLE),
    );
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    // Pin the buttons row at the bottom so `[y]` / `[n]` can NEVER be clipped by long wrapped text!
    let [body_area, buttons_area] =
        Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(inner);
    frame.render_widget(body_para, body_area);
    frame.render_widget(Paragraph::new(buttons), buttons_area);
}

fn draw_delete_modal(frame: &mut Frame, slug: &str, title: &str, area: Rect) {
    let short_title = truncate_ellipsis(&sanitize_single_line(title), 44);
    let short_slug = truncate_ellipsis(slug, 32);
    let body = vec![
        Line::from(Span::styled(
            format!("Move \"{short_title}\" ({short_slug}) to .galley/trash/?"),
            theme::bold(Mocha::TEXT),
        )),
        Line::from(Span::styled(
            "You can recover it later from .galley/trash/.",
            theme::muted(),
        )),
    ];
    draw_confirm_dialog(
        frame,
        "Move Post to Trash",
        Mocha::RED,
        theme::error_style(),
        body,
        confirm_buttons(Mocha::RED, " Trash  ", " Cancel"),
        area,
    );
}

fn draw_revert_modal(frame: &mut Frame, slug: &str, edited_after_ai: bool, area: Rect) {
    let short_slug = truncate_ellipsis(slug, 36);
    let consequence = if edited_after_ai {
        Span::styled(
            "⚠ File changed after the AI turn — reverting will overwrite manual edits!",
            theme::error_style(),
        )
    } else {
        Span::styled(
            "Restores the exact file content from before the last AI turn.",
            theme::muted(),
        )
    };
    let body = vec![
        Line::from(Span::styled(
            format!("Revert \"{short_slug}\" to the pre-AI snapshot?"),
            theme::bold(Mocha::TEXT),
        )),
        Line::from(consequence),
    ];
    draw_confirm_dialog(
        frame,
        "Confirm Revert",
        Mocha::PEACH,
        theme::warning_style(),
        body,
        confirm_buttons(Mocha::PEACH, " Revert  ", " Cancel"),
        area,
    );
}

fn draw_discard_modal(frame: &mut Frame, title: &str, what: &str, quit_after: bool, area: Rect) {
    let (prompt, action_label) = if quit_after {
        (format!("Discard unsaved {what} and quit?"), " Discard & quit  ")
    } else {
        (format!("Discard unsaved {what}?"), " Discard  ")
    };
    draw_confirm_dialog(
        frame,
        title,
        Mocha::PEACH,
        theme::warning_style(),
        vec![Line::from(Span::styled(prompt, theme::bold(Mocha::TEXT)))],
        confirm_buttons(Mocha::RED, action_label, " Keep editing"),
        area,
    );
}

/// Label row plus single-line text input, as used for the model override and commit message.
fn draw_text_input(
    frame: &mut Frame,
    area: Rect,
    editing: bool,
    (editing_label, idle_label): (&'static str, &'static str),
    placeholder: &'static str,
    text: &str,
    cursor: usize,
) {
    let box_cols = area.width.saturating_sub(3) as usize;
    let display = if text.is_empty() && !editing {
        placeholder.to_string()
    } else {
        format!(" {}", render_input_with_cursor(text, cursor, box_cols, editing))
    };
    let lines = vec![
        Line::from(Span::styled(
            if editing { editing_label } else { idle_label },
            title_style(editing),
        )),
        Line::from(Span::styled(display, field_box_style(editing))),
    ];
    frame.render_widget(Paragraph::new(Text::from(lines)), area);
}

fn draw_provider_picker_modal(
    frame: &mut Frame,
    app: &App,
    picker: &ProviderPickerState,
    area: Rect,
) {
    let editing = picker.editing_model;
    let popup_w = ((area.width as u32 * 68) / 100)
        .clamp(44, 76)
        .min(area.width.saturating_sub(2) as u32) as u16;
    let list_rows = picker.providers.len().clamp(3, 8) as u16;
    let err_h = if picker.error.is_some() { 1 } else { 0 };
    // Borders (2) + list + breathing row (1) + model (2) + auto row (1) + err + footer (1)
    let popup_h = (list_rows + 7 + err_h)
        .min(area.height.saturating_sub(2))
        .max(9);

    let popup = centered_exact(popup_w, popup_h, area);
    frame.render_widget(Clear, popup);

    let block = panel(
        Span::styled(" AI Provider ", theme::title_focused()),
        theme::border_focused(),
        theme::surface(),
    );
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    // Provider list, model override label + input, auto-approve toggle, pinned error row, footer
    let [list_area, model_area, auto_area, error_area, footer_area] = Layout::vertical([
        Constraint::Min(3),
        Constraint::Length(2),
        Constraint::Length(1),
        Constraint::Length(err_h),
        Constraint::Length(1),
    ])
    .areas(inner);

    let active_id = &app.harness.provider.id;
    let inner_w = list_area.width as usize;
    let show_proto = inner_w >= 54;
    let compact_status = inner_w < 44;
    let name_col: usize = if show_proto {
        20
    } else if compact_status {
        16
    } else {
        19
    };

    let mut rows: Vec<Line<'static>> = Vec::new();
    for (idx, p) in picker.providers.iter().enumerate() {
        let is_selected = idx == picker.selected;
        let active_mark = if &p.id == active_id { "* " } else { "  " };

        let status_label = match (p.installed, compact_status) {
            (true, false) => "installed",
            (false, false) => "not on PATH",
            (true, true) => "ok",
            (false, true) => "missing",
        };
        let status_fg = if p.installed {
            Mocha::GREEN
        } else {
            Mocha::OVERLAY1
        };

        let row_bg = row_bg(is_selected, !editing);
        let name_style = if is_selected {
            theme::bold(Mocha::TEXT)
        } else if p.installed {
            theme::fg(Mocha::SUBTEXT1)
        } else {
            theme::fg(Mocha::OVERLAY1)
        }
        .bg(row_bg);

        let name_text = format!(
            "{:<width$}",
            truncate_ellipsis(&p.display_name, name_col.saturating_sub(1)),
            width = name_col
        );
        let mut used_w = 3 + name_col + status_label.len();
        let mut spans = vec![
            row_marker(is_selected, row_bg),
            Span::styled(active_mark, theme::bold(Mocha::MAUVE).bg(row_bg)),
            Span::styled(name_text, name_style),
        ];

        if show_proto {
            let proto = format!("[{:<11}] ", p.protocol.label());
            used_w += proto.len();
            spans.push(Span::styled(proto, theme::fg(Mocha::SAPPHIRE).bg(row_bg)));
        }

        spans.push(Span::styled(status_label, theme::fg(status_fg).bg(row_bg)));

        if p.auto_approve && used_w + 7 <= inner_w {
            used_w += 7;
            spans.push(Span::styled(" [auto]", theme::bold(Mocha::PEACH).bg(row_bg)));
        }

        if let Some(m) = &p.model {
            let avail = inner_w.saturating_sub(used_w + 4);
            if avail >= 3 {
                spans.push(Span::styled(
                    format!("  ({})", truncate_ellipsis(m, avail)),
                    theme::fg(Mocha::TEAL).bg(row_bg),
                ));
            }
        }

        rows.push(Line::from(spans));
    }

    let list_scroll = (picker.selected + 1).saturating_sub(list_area.height as usize) as u16;
    frame.render_widget(
        Paragraph::new(Text::from(rows)).scroll((list_scroll, 0)),
        list_area,
    );

    draw_text_input(
        frame,
        model_area,
        editing,
        ("Model override (Ctrl+U clear, Tab list)", "Model override (Tab to edit)"),
        " (provider default)",
        &picker.model_input,
        picker.model_cursor,
    );

    // Auto-approve toggle row (shows count across all providers + selected provider state)
    let selected_auto = picker.selected_auto_approve();
    let enabled_auto = picker.enabled_auto_count();
    let total_providers = picker.providers.len();
    let auto_state_style = if selected_auto {
        theme::bold(Mocha::PEACH)
    } else {
        theme::fg(Mocha::OVERLAY1)
    };
    let short_hint = if editing { "^Y" } else { "Spc/a" };
    let (auto_label, auto_state) = if auto_area.width >= 54 {
        let state = if selected_auto { " On " } else { " Off" };
        let toggle_hint = if editing {
            "Ctrl+Y toggle"
        } else {
            "Space toggle · a all"
        };
        (
            format!("Auto ({enabled_auto}/{total_providers}): "),
            format!("{state} · {toggle_hint}"),
        )
    } else if auto_area.width >= 38 {
        let state = if selected_auto { " On" } else { " Off" };
        (
            format!("Auto ({enabled_auto}/{total_providers}): "),
            format!("{state} ({short_hint})"),
        )
    } else {
        (
            format!("Auto {enabled_auto}/{total_providers}: "),
            format!(" ({short_hint})"),
        )
    };
    let auto_line = Line::from(vec![
        Span::styled(auto_label, theme::fg(Mocha::SUBTEXT0)),
        Span::styled(if selected_auto { "[x]" } else { "[ ]" }, auto_state_style),
        Span::styled(auto_state, auto_state_style),
    ]);
    frame.render_widget(Paragraph::new(auto_line), auto_area);

    if let Some(err) = &picker.error {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                truncate_ellipsis(&format!(" {err}"), error_area.width as usize),
                theme::error_style(),
            ))),
            error_area,
        );
    }

    let auto_key = if editing { "^Y" } else { "Spc/a" };
    let footer_w = footer_area.width;
    let footer = if !editing && footer_w >= 72 {
        hints(&[
            (" Enter ", " Switch  "),
            (" Space ", " Auto  "),
            (" a ", " All  "),
            (" Tab ", " Model  "),
            (" Ctrl+S ", " Save  "),
            (" Esc ", " Cancel"),
        ])
    } else if !editing && footer_w >= 60 {
        hints(&[
            ("Enter", " Use "),
            ("Space", " Auto "),
            ("a", " All "),
            ("Tab", " Model "),
            ("^S", " Save "),
            ("Esc", " Close"),
        ])
    } else if editing && footer_w >= 68 {
        hints(&[
            (" Enter ", " Switch  "),
            (" Ctrl+Y ", " Auto  "),
            (" Tab ", " List  "),
            (" Ctrl+S ", " Save  "),
            (" Esc ", " Cancel"),
        ])
    } else if footer_w >= 52 {
        hints(&[
            ("Enter", " Use "),
            (if editing { "^Y" } else { "Space" }, " Auto "),
            ("Tab", if editing { " List " } else { " Model " }),
            ("^S", " Save "),
            ("Esc", " Close"),
        ])
    } else if footer_w >= 40 {
        hints(&[
            ("Enter", " Use "),
            (auto_key, " Auto "),
            ("Tab", if editing { " Lst " } else { " Mdl " }),
            ("^S", " Save "),
            ("Esc", ""),
        ])
    } else {
        hints(&[
            ("Enter", " Use "),
            (auto_key, " Auto "),
            ("^S", " Save "),
            ("Esc", ""),
        ])
    };
    frame.render_widget(Paragraph::new(footer), footer_area);
}

fn draw_git_publish_modal(
    frame: &mut Frame,
    app: &App,
    state: &GitPublishState,
    area: Rect,
) {
    let editing = state.editing_message;
    let popup_w = ((area.width as u32 * 76) / 100)
        .clamp(46, 90)
        .min(area.width.saturating_sub(2) as u32) as u16;
    let file_count = state.status.as_ref().map_or(0, |s| s.files.len());
    let has_files = file_count > 0;
    let list_rows = if has_files {
        file_count.clamp(3, 10) as u16 + 1
    } else {
        3
    };
    let msg_h = if has_files { 3 } else { 0 };
    let notice_h: u16 = if state.error.is_some() {
        2
    } else if state.busy.is_some() || state.status.as_ref().is_some_and(|s| s.behind > 0) {
        1
    } else {
        0
    };
    // Borders (2) + list + msg + notice + footer (1)
    let popup_h = (list_rows + msg_h + notice_h + 3)
        .min(area.height.saturating_sub(2))
        .max(7);

    let popup = centered_exact(popup_w, popup_h, area);
    frame.render_widget(Clear, popup);

    let title = match &state.status {
        Some(st) => {
            let mut parts = vec![format!("Git Publish · {}", st.branch)];
            if st.ahead > 0 {
                parts.push(format!("↑{}", st.ahead));
            }
            if st.behind > 0 {
                parts.push(format!("↓{}", st.behind));
            }
            if let Some(up) = &st.upstream {
                parts.push(format!("({up})"));
            } else if let Some(rem) = &st.default_remote {
                parts.push(format!("(new -> {rem}/{})", st.branch));
            } else {
                parts.push("(no remote)".to_string());
            }
            format!(
                " {} ",
                truncate_ellipsis(&parts.join(" "), popup.width.saturating_sub(4) as usize)
            )
        }
        None => " Git Publish ".to_string(),
    };

    let block = panel(
        Span::styled(title, theme::title_focused()),
        theme::border_focused(),
        theme::surface(),
    );
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    // File list or clean status, commit message input, busy / warning / pinned error row, footer
    let [files_area, message_area, notice_area, footer_area] = Layout::vertical([
        Constraint::Min(2),
        Constraint::Length(msg_h),
        Constraint::Length(notice_h),
        Constraint::Length(1),
    ])
    .areas(inner);

    let inner_w = files_area.width as usize;

    if let Some(status) = &state.status {
        if status.files.is_empty() {
            let detail = if status.can_push_existing_commits() {
                let target = status.push_target();
                let detail = if status.ahead > 0 {
                    let plural = if status.ahead == 1 { "" } else { "s" };
                    format!(
                        "{} unpushed commit{plural} ready to push to {target}.",
                        status.ahead
                    )
                } else {
                    format!("Local branch '{}' is ready to push to {target}.", status.branch)
                };
                Span::styled(detail, theme::fg(Mocha::SUBTEXT1))
            } else {
                Span::styled("Nothing to commit or push.", theme::muted())
            };
            let clean_lines = vec![
                Line::from(Span::styled(
                    "Working tree is clean.",
                    theme::bold(Mocha::GREEN),
                )),
                Line::from(detail),
            ];
            frame.render_widget(
                Paragraph::new(Text::from(clean_lines)).wrap(Wrap { trim: true }),
                files_area,
            );
        } else {
            let checked = state.checked_count();
            let header_text = if inner_w >= 46 {
                format!(
                    "Changed files ({checked}/{} selected · a toggle all)",
                    status.files.len()
                )
            } else {
                format!("Files ({checked}/{})", status.files.len())
            };

            let [header_area, list_area] =
                Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(files_area);

            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(header_text, title_style(!editing)))),
                header_area,
            );

            let mut rows: Vec<Line<'static>> = Vec::with_capacity(status.files.len());
            for (idx, file) in status.files.iter().enumerate() {
                let is_selected = idx == state.selected_idx;
                let row_bg = row_bg(is_selected, !editing);
                let (checkbox, check_fg) = if file.kind == GitFileKind::Unmerged {
                    ("[!] ", Mocha::RED)
                } else if file.selected {
                    ("[x] ", Mocha::GREEN)
                } else {
                    ("[ ] ", Mocha::OVERLAY1)
                };
                let badge_fg = match file.kind {
                    GitFileKind::Modified => Mocha::YELLOW,
                    GitFileKind::Added | GitFileKind::Untracked => Mocha::GREEN,
                    GitFileKind::Deleted | GitFileKind::Unmerged => Mocha::RED,
                    GitFileKind::Renamed => Mocha::SAPPHIRE,
                };
                let path_fg = if is_selected || file.is_content {
                    Mocha::TEXT
                } else if file.is_galley_internal {
                    Mocha::OVERLAY1
                } else {
                    Mocha::SUBTEXT0
                };

                let suffix = if file.is_galley_internal && inner_w >= 46 {
                    " (internal)"
                } else {
                    ""
                };
                // Reserve width for marker(1) + checkbox(4) + badge(2) + suffix
                let path_budget = inner_w.saturating_sub(7 + suffix.len());
                let raw_label = match &file.orig_path {
                    Some(orig) => format!("{orig} -> {}", file.path),
                    None => file.path.clone(),
                };
                let path_display =
                    truncate_ellipsis(&sanitize_single_line(&raw_label), path_budget);

                let mut spans = vec![
                    row_marker(is_selected, row_bg),
                    Span::styled(checkbox, theme::fg(check_fg).bg(row_bg)),
                    Span::styled(
                        format!("{} ", file.kind.badge()),
                        theme::bold(badge_fg).bg(row_bg),
                    ),
                    Span::styled(path_display, theme::fg(path_fg).bg(row_bg)),
                ];
                if !suffix.is_empty() {
                    spans.push(Span::styled(suffix, theme::fg(Mocha::OVERLAY0).bg(row_bg)));
                }
                rows.push(Line::from(spans));
            }

            let view_h = list_area.height as usize;
            let scroll = if view_h > 0 {
                (state.selected_idx + 1).saturating_sub(view_h) as u16
            } else {
                0
            };
            frame.render_widget(
                Paragraph::new(Text::from(rows)).scroll((scroll, 0)),
                list_area,
            );
        }
    } else if state.busy.is_none() && state.error.is_none() {
        frame.render_widget(Paragraph::new("No git status loaded."), files_area);
    }

    if msg_h > 0 {
        draw_text_input(
            frame,
            message_area,
            editing,
            ("Commit message (Ctrl+U clear, Tab files)", "Commit message (Tab to edit)"),
            " (enter commit message)",
            &state.message_input,
            state.message_cursor,
        );
    }

    if notice_h > 0 {
        let notice_w = notice_area.width as usize;
        if let Some(busy_text) = &state.busy {
            let text = sanitize_single_line(&format!(" {} {busy_text}", spinner(app)));
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    truncate_ellipsis(&text, notice_w),
                    theme::fg(Mocha::PEACH),
                ))),
                notice_area,
            );
        } else if let Some(err) = &state.error {
            frame.render_widget(
                Paragraph::new(format!(" {}", sanitize_single_line(err)))
                    .style(theme::error_style())
                    .wrap(Wrap { trim: true }),
                notice_area,
            );
        } else if let Some(st) = &state.status
            && st.behind > 0
        {
            let plural = if st.behind == 1 { "" } else { "s" };
            let text = format!(
                " Behind remote by {} commit{plural}; pull first if push is rejected.",
                st.behind
            );
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    truncate_ellipsis(&text, notice_w),
                    theme::warning_style(),
                ))),
                notice_area,
            );
        }
    }

    let push_only = state.checked_count() == 0
        && state
            .status
            .as_ref()
            .is_some_and(|s| s.can_push_existing_commits());
    let w = footer_area.width;
    let footer = if has_files && !editing {
        let enter_wide = if push_only { " Push  " } else { " Commit & Push  " };
        let enter_short = if push_only { " Push " } else { " Cmt+Push " };
        if w >= 87 {
            hints(&[
                (" Space ", " Toggle  "),
                (" a ", " All  "),
                (" Enter ", enter_wide),
                (" Ctrl+S ", " Commit  "),
                (" Tab ", " Msg  "),
                (" Esc ", " Close"),
            ])
        } else if w >= 78 {
            hints(&[
                (" Space ", " Toggle  "),
                (" Enter ", enter_wide),
                (" Ctrl+S ", " Commit  "),
                (" Tab ", " Msg  "),
                (" Esc ", " Close"),
            ])
        } else if w >= 59 {
            hints(&[
                ("Space", " Toggle  "),
                ("Enter", if push_only { " Push  " } else { " Cmt+Push  " }),
                ("^S", " Commit  "),
                ("Tab", " Msg  "),
                ("Esc", " Close"),
            ])
        } else if w >= 44 {
            hints(&[
                ("Space", " Toggle "),
                ("Enter", enter_short),
                ("^S", " Cmt "),
                ("Esc", " Close"),
            ])
        } else {
            hints(&[("Spc", " Tgl "), ("Enter", enter_short), ("Esc", " Close")])
        }
    } else if has_files {
        // Editing commit message (`Space` types a space, `Tab` returns to file list).
        if w >= 64 {
            hints(&[
                (" Enter ", if push_only { " Push  " } else { " Commit & Push  " }),
                (" Ctrl+S ", " Commit  "),
                (" Tab ", " Files  "),
                (" Esc ", " Close"),
            ])
        } else if w >= 47 {
            hints(&[
                ("Enter", if push_only { " Push " } else { " Commit+Push " }),
                ("^S", " Commit "),
                ("Tab", " Files "),
                ("Esc", " Close"),
            ])
        } else {
            let mut pairs = vec![
                ("Enter", if push_only { " Push " } else { " Cmt+Push " }),
                ("^S", " Cmt "),
            ];
            if w >= 41 {
                pairs.push(("Tab", " Files "));
            }
            pairs.push(("Esc", " Close"));
            hints(&pairs)
        }
    } else if push_only {
        hints(&[(" Enter ", " Push  "), (" Esc ", " Close")])
    } else {
        hints(&[(" Esc ", " Close")])
    };
    frame.render_widget(Paragraph::new(footer), footer_area);
}

fn draw_trash_modal(
    frame: &mut Frame,
    app: &App,
    state: &TrashModalState,
    area: Rect,
) {
    let popup = centered_rect(82, 82, area);
    frame.render_widget(Clear, popup);

    let title = if state.items.is_empty() {
        " Trash (empty) ".to_string()
    } else {
        format!(" Trash ({}) ", state.items.len())
    };

    let block = panel(
        Span::styled(title, theme::title_focused()),
        theme::border_focused(),
        theme::surface(),
    );
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let notice_text: Option<String> = match state.confirm {
        TrashConfirm::DeleteOne => {
            let target = state
                .items
                .get(state.selected)
                .map(|i| sanitize_single_line(&i.title))
                .unwrap_or_else(|| "selected item".to_string());
            let title_budget = (inner.width as usize).saturating_sub(12).max(16);
            Some(format!(
                " Permanently delete '{}'? Cannot be undone.",
                truncate_ellipsis(&target, title_budget)
            ))
        }
        TrashConfirm::EmptyAll => {
            let count = state.items.len();
            let plural = if count == 1 { "" } else { "s" };
            Some(format!(
                " Permanently delete all {count} trashed post{plural}? Cannot be undone."
            ))
        }
        TrashConfirm::None => state
            .error
            .as_ref()
            .map(|err| format!(" {}", sanitize_single_line(err))),
    };

    let notice_h: u16 = match &notice_text {
        Some(text) => Paragraph::new(text.as_str())
            .wrap(Wrap { trim: true })
            .line_count(inner.width.max(1))
            .clamp(1, 4)
            .min(inner.height.saturating_sub(3).max(1) as usize) as u16,
        None => 0,
    };

    // List (+ preview), confirmation / error bar, footer
    let [main_area, notice_area, footer_area] = Layout::vertical([
        Constraint::Min(2),
        Constraint::Length(notice_h),
        Constraint::Length(1),
    ])
    .areas(inner);

    if state.items.is_empty() {
        app.max_trash_preview_scroll.set(0);
        let empty = Paragraph::new(
            "Trash is empty.\n\nDeleted posts are moved to .galley/trash/ so you can preview, restore, or permanently delete them here.",
        )
        .style(theme::muted())
        .wrap(Wrap { trim: true });
        frame.render_widget(empty, main_area);
    } else {
        // Side-by-side preview starting at 56 inner cols (works on 80x24!); stacked preview on narrower tall panes.
        let (list_area, preview_area, preview_border) = if main_area.width >= 56 {
            let [list, preview] =
                Layout::horizontal([Constraint::Percentage(38), Constraint::Percentage(62)])
                    .areas(main_area);
            (list, Some(preview), Borders::LEFT)
        } else if main_area.height >= 8 {
            let [list, preview] =
                Layout::vertical([Constraint::Percentage(45), Constraint::Percentage(55)])
                    .areas(main_area);
            (list, Some(preview), Borders::TOP)
        } else {
            (main_area, None, Borders::NONE)
        };

        let list_w = list_area.width as usize;
        let mut rows: Vec<Line<'static>> = Vec::with_capacity(state.items.len() * 2);
        for (idx, item) in state.items.iter().enumerate() {
            let is_selected = idx == state.selected;
            let row_bg = row_bg(is_selected, true);
            let title_style = if is_selected {
                theme::bold(Mocha::TEXT)
            } else {
                theme::fg(Mocha::SUBTEXT1)
            }
            .bg(row_bg);
            let title_fit = truncate_ellipsis(
                &sanitize_single_line(&item.title),
                list_w.saturating_sub(2),
            );
            let meta_raw = format!("{} · {}", item.trashed_at, format_size(item.size_bytes));
            let meta_fit = truncate_ellipsis(&meta_raw, list_w.saturating_sub(2));
            rows.push(Line::from(vec![
                row_marker(is_selected, row_bg),
                Span::styled(format!(" {title_fit}"), title_style),
            ]));
            rows.push(Line::from(vec![
                Span::styled("  ", theme::bg(row_bg)),
                Span::styled(meta_fit, theme::fg(Mocha::OVERLAY1).bg(row_bg)),
            ]));
        }

        let visible_items = (list_area.height as usize / 2).max(1);
        let item_scroll = ((state.selected + 1).saturating_sub(visible_items) * 2) as u16;
        frame.render_widget(
            Paragraph::new(Text::from(rows)).scroll((item_scroll, 0)),
            list_area,
        );

        if let Some(prev_area) = preview_area
            && let Some(item) = state.items.get(state.selected)
        {
            let ext = item
                .trash_path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("md");
            let orig_label = item
                .original_rel_path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| format!("{}.{ext}", item.slug));
            let mut prev_block = Block::default()
                .title(Span::styled(
                    format!(
                        " {} ",
                        truncate_ellipsis(
                            &sanitize_single_line(&orig_label),
                            prev_area.width.saturating_sub(4) as usize
                        )
                    ),
                    theme::subtext(),
                ))
                .borders(preview_border)
                .border_style(theme::border_unfocused())
                .style(theme::bg(Mocha::MANTLE));
            if preview_border == Borders::LEFT {
                prev_block = prev_block.padding(Padding::left(1));
            }
            let prev_inner = prev_block.inner(prev_area);
            frame.render_widget(prev_block, prev_area);

            let body_lines: Vec<Line<'static>> = state
                .preview_text
                .lines()
                .map(|l| Line::from(Span::styled(l.to_string(), theme::fg(Mocha::TEXT))))
                .collect();
            let max = render_scrolled(frame, prev_inner, body_lines, |max| {
                state.preview_scroll.min(max)
            });
            app.max_trash_preview_scroll.set(max);
        } else {
            app.max_trash_preview_scroll.set(0);
        }
    }

    if let Some(text) = notice_text
        && notice_h > 0
    {
        frame.render_widget(
            Paragraph::new(text)
                .style(theme::error_style())
                .wrap(Wrap { trim: true }),
            notice_area,
        );
    }

    let w = footer_area.width;
    let footer = if state.confirm != TrashConfirm::None {
        let empty_all = state.confirm == TrashConfirm::EmptyAll;
        let (yes, action, cancel) = if w >= 38 {
            let action = if empty_all {
                " Empty trash  "
            } else {
                " Delete forever  "
            };
            (" y ", action, " n / Esc ")
        } else {
            ("y", if empty_all { " Empty " } else { " Del " }, "n/Esc")
        };
        Line::from(vec![
            Span::styled(yes, theme::pill(Mocha::RED)),
            Span::styled(action, theme::error_style()),
            Span::styled(cancel, theme::key_hint()),
            Span::styled(" Cancel", theme::subtext()),
        ])
    } else if state.items.is_empty() {
        hints(&[(" Esc ", " Close")])
    } else if w >= 87 {
        hints(&[
            (" Enter/r ", " Restore  "),
            (" d ", " Delete forever  "),
            (" X ", " Empty trash  "),
            (" PgUp/Dn ", " Preview  "),
            (" Esc ", " Close"),
        ])
    } else if w >= 62 {
        hints(&[
            (" Enter/r ", " Restore  "),
            (" d ", " Delete forever  "),
            (" X ", " Empty  "),
            (" Esc ", " Close"),
        ])
    } else if w >= 42 {
        hints(&[
            ("r", " Restore "),
            ("d", " Del "),
            ("X", " Empty "),
            ("Esc", " Close"),
        ])
    } else {
        hints(&[
            ("r", " Rest "),
            ("d", " Del "),
            ("X", " All "),
            ("Esc", " Close"),
        ])
    };
    frame.render_widget(Paragraph::new(footer), footer_area);
}

fn format_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn draw_help_modal(frame: &mut Frame, app: &App, scroll: u16, area: Rect) {
    let popup = centered_rect(74, 82, area);
    frame.render_widget(Clear, popup);

    let bindings = [
        ("Navigation", ""),
        ("j / k / ↑ / ↓", "Move selection or scroll preview"),
        ("PgUp / PgDn / g / G", "Page scroll / jump top or bottom"),
        ("Ctrl+d / Ctrl+u", "Scroll preview down / up faster"),
        ("Tab / Shift+Tab", "Cycle pane focus (Posts → Preview → AI)"),
        ("s", "Switch collection (e.g. Devlogs → Projects)"),
        ("/  (Esc to clear)", "Filter posts in bottom bar (↑↓ selects live)"),
        ("Mouse wheel / click", "Scroll pane under cursor / click to focus"),
        ("", ""),
        ("Writing & Metadata", ""),
        ("n", "Create new post (schema form + template)"),
        ("m", "Edit frontmatter (Ctrl+S save, Ctrl+E save+$EDITOR)"),
        ("→ / Ctrl+Space", "Insert tag suggestion in metadata form"),
        ("i", "Edit post inline (Ctrl+S save, Esc cancel)"),
        ("e / Enter", "Open selected post in $EDITOR (Neovim/etc.)"),
        ("r", "Toggle Rendered Markdown / Raw Markdown"),
        ("d", "Move selected post to .galley/trash/"),
        ("T", "Open Trash manager (preview, restore, delete forever)"),
        ("R", "Reload posts from disk"),
        ("", ""),
        ("Browser Preview & Git", ""),
        ("o", "Open post in default browser (auto-starts dev server)"),
        ("p", "Start / stop local dev server"),
        ("L", "Inspect preview server logs (j/k/g/G)"),
        ("c", "Git publish modal (Space toggle, r refresh, Enter push)"),
        ("", ""),
        ("AI Assistant", ""),
        ("a", "Open/focus AI chat drawer (or close when focused)"),
        ("Ctrl+y", "Toggle Auto mode for active AI provider"),
        ("A (on prompt)", "Enable Auto mode & approve pending prompts"),
        ("P / Ctrl+p", "Switch AI provider, model, and auto-approve mode"),
        ("v", "Inspect unified diff hunks of AI edits"),
        ("u", "Revert last AI turn (with confirmation)"),
        ("Ctrl+r (in chat)", "Start a fresh AI session"),
        ("F5 (in chat)", "Reconnect to ACP harness"),
        ("Esc (in chat)", "Close AI drawer (keeps background turn running)"),
        ("Ctrl+x (in chat)", "Stop / cancel active AI turn"),
        ("q / Ctrl+c", "Quit cleanly (stops server & ACP process)"),
    ];

    let lines: Vec<Line<'static>> = bindings
        .iter()
        .map(|&(key, desc)| {
            if !desc.is_empty() {
                Line::from(vec![
                    Span::styled(format!("{key:<20}"), theme::bold(Mocha::LAVENDER)),
                    Span::styled(desc, theme::fg(Mocha::TEXT)),
                ])
            } else if key.is_empty() {
                Line::default()
            } else {
                Line::from(Span::styled(key, theme::bold(Mocha::MAUVE)))
            }
        })
        .collect();

    let inner_w = popup.width.saturating_sub(2).max(1);
    let inner_h = popup.height.saturating_sub(2).max(1);
    let para = Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false });
    let max = max_scroll(para.line_count(inner_w), inner_h);
    app.max_help_scroll.set(max);

    let clamped = scroll.min(max);
    let scroll_hint = if clamped < max {
        " ↓ more (j/k) "
    } else if max > 0 {
        " (j/k scroll) "
    } else {
        " "
    };

    let block = panel(
        Span::styled(
            format!(" Galley Keybindings{scroll_hint}· [Esc] Close "),
            theme::title_focused(),
        ),
        theme::border_focused(),
        theme::bg(Mocha::MANTLE),
    );
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    frame.render_widget(para.scroll((clamped, 0)), inner);
}

fn draw_footer(frame: &mut Frame, app: &App, area: Rect) {
    // Neovim-style bottom `/` search bar! Completely eliminates blending with the Devlogs list.
    if app.filter_active {
        let right_hint = if area.width >= 56 {
            " Enter keep · Esc clear · ↑↓ move "
        } else {
            " Enter/Esc "
        };
        let right_w = right_hint.width().min((area.width as usize) / 2);
        let left_w = (area.width as usize).saturating_sub(right_w);

        let visible_query = tail_by_display_width(&app.filter_query, left_w.saturating_sub(5));
        let left = Line::from(vec![
            Span::styled(" / ", theme::pill(Mocha::MAUVE)),
            Span::raw(" "),
            Span::styled(format!("{visible_query}▌"), theme::fg(Mocha::TEXT)),
        ]);

        let [left_area, right_area] =
            Layout::horizontal([Constraint::Min(10), Constraint::Length(right_w as u16)])
                .areas(area);
        frame.render_widget(
            Paragraph::new(left).style(theme::bg(Mocha::CRUST)),
            left_area,
        );
        frame.render_widget(
            Paragraph::new(Span::styled(right_hint, theme::muted()))
                .alignment(Alignment::Right)
                .style(theme::bg(Mocha::CRUST)),
            right_area,
        );
        return;
    }

    let in_chat = app.focus == FocusPane::Chat && app.chat_open;
    let mut keys: Vec<(&str, &str)> = if app.inline_editor.is_some() {
        vec![
            ("^S", "save"),
            ("Esc", "cancel"),
            ("↑↓←→", "move"),
            ("PgUp/Dn", "scroll"),
        ]
    } else if in_chat {
        let busy = matches!(
            app.harness_status,
            HarnessStatus::Thinking | HarnessStatus::Connecting
        );
        vec![
            if busy { ("^X", "stop") } else { ("Enter", "send") },
            ("Esc", "close"),
            (
                "^Y",
                if app.harness.provider.auto_approve {
                    "auto*"
                } else {
                    "auto"
                },
            ),
            ("^P", "provider"),
            ("^R", "reset"),
            ("Tab", "pane"),
            ("F5", "reconnect"),
        ]
    } else {
        vec![
            ("n", "new"),
            ("i", "inline"),
            ("e", "edit"),
            ("m", "meta"),
            ("/", "find"),
            ("s", "switch"),
            ("o", "web"),
            ("c", "git"),
            ("T", "trash"),
            ("a", "AI"),
            ("?", "help"),
            ("q", "quit"),
        ]
    };

    if app.project.config.collections.is_empty() {
        keys.retain(|(key, _)| *key != "s");
    }

    let (left_area, toast_area) = if let Some(toast) = &app.toast {
        let toast_w = (toast.text.width() + 3).min((area.width as usize) * 55 / 100);
        let [left, right] =
            Layout::horizontal([Constraint::Min(12), Constraint::Length(toast_w as u16)])
                .areas(area);
        (left, Some((right, toast)))
    } else {
        // Give hints the FULL footer width when there is no toast!
        (area, None)
    };

    // Pack hints cleanly until width budget is reached, reserving `? help` and `q quit` in normal mode.
    let hint_width = |&(key, label): &(&str, &str)| key.width() + 2 + label.width() + 2;
    let budget = left_area.width as usize;
    let mut tail_start = keys.len();
    if app.inline_editor.is_none() && !in_chat && keys.len() >= 2 {
        let tail_w: usize = keys[keys.len() - 2..].iter().map(hint_width).sum();
        if budget >= tail_w + 10 {
            tail_start = keys.len() - 2;
        }
    }
    let (head_hints, tail_hints) = keys.split_at(tail_start);
    let head_budget = budget.saturating_sub(tail_hints.iter().map(hint_width).sum());

    let mut left_spans = Vec::new();
    let mut used = 0usize;
    let shown_head = head_hints.iter().take_while(|hint| {
        used += hint_width(hint);
        used <= head_budget
    });
    for (key, label) in shown_head.chain(tail_hints) {
        left_spans.push(Span::styled(format!(" {key} "), theme::pill(Mocha::SURFACE2)));
        left_spans.push(Span::styled(
            format!(" {label} "),
            theme::fg(Mocha::SUBTEXT0),
        ));
    }

    frame.render_widget(
        Paragraph::new(Line::from(left_spans)).style(theme::surface()),
        left_area,
    );

    if let Some((t_area, toast)) = toast_area {
        let style = match toast.kind {
            ToastKind::Info => theme::fg(Mocha::SAPPHIRE),
            ToastKind::Success => theme::success_style(),
            ToastKind::Warning => theme::warning_style(),
            ToastKind::Error => theme::error_style(),
        };
        let avail = t_area.width.saturating_sub(3) as usize;
        let clean_toast = sanitize_single_line(&toast.text);
        // Truncate from the LEFT on long toasts so the actionable suffix ("press [v] for diff...") stays visible!
        let shown = if clean_toast.width() > avail {
            format!(
                "…{}",
                tail_by_display_width(&clean_toast, avail.saturating_sub(1))
            )
        } else {
            clean_toast
        };
        let line = Line::from(vec![
            Span::styled("│ ", theme::fg(Mocha::SURFACE2)),
            Span::styled(format!("{shown} "), style),
        ]);
        frame.render_widget(
            Paragraph::new(line)
                .alignment(Alignment::Right)
                .style(theme::surface()),
            t_area,
        );
    }
}

fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let centered = |percent: u16| {
        [
            Constraint::Percentage((100 - percent) / 2),
            Constraint::Percentage(percent),
            Constraint::Percentage((100 - percent) / 2),
        ]
    };
    let [_, middle, _] = Layout::vertical(centered(percent_y)).areas(area);
    let [_, center, _] = Layout::horizontal(centered(percent_x)).areas(middle);
    center
}

fn centered_exact(width: u16, height: u16, area: Rect) -> Rect {
    let w = width.min(area.width).max(1);
    let h = height.min(area.height).max(1);
    let x = area.x + area.width.saturating_sub(w) / 2;
    let y = area.y + area.height.saturating_sub(h) / 2;
    Rect::new(x, y, w, h)
}

fn short_agent_name(name: &str) -> String {
    let lower = name.to_lowercase();
    if lower.contains("antigravity") {
        return "agy".to_string();
    }
    match ["claude", "codex", "opencode"].iter().find(|known| lower.contains(*known)) {
        Some(known) => known.to_string(),
        None => truncate_ellipsis(name, 10),
    }
}

fn sanitize_single_line(s: &str) -> String {
    s.replace('\t', "  ").replace(['\r', '\n'], " ")
}

fn shorten_date(d: &str) -> String {
    if d.len() >= 10 && d.as_bytes().get(4) == Some(&b'-') && d.as_bytes().get(7) == Some(&b'-') {
        d[..10].to_string()
    } else {
        d.to_string()
    }
}

fn truncate_ellipsis(s: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if s.width() <= max_width {
        return s.to_string();
    }
    if max_width == 1 {
        return "…".to_string();
    }
    let mut out = String::new();
    let mut w = 0usize;
    let limit = max_width - 1;
    for ch in s.chars() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if w + cw > limit {
            break;
        }
        out.push(ch);
        w += cw;
    }
    out.push('…');
    out
}

/// Return the trailing slice of `s` that fits within `max_width` display columns.
fn tail_by_display_width(s: &str, max_width: usize) -> String {
    if max_width == 0 || s.is_empty() {
        return String::new();
    }
    if s.width() <= max_width {
        return s.to_string();
    }
    let mut rev_chars: Vec<char> = Vec::new();
    let mut w = 0usize;
    for ch in s.chars().rev() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if w + cw > max_width {
            break;
        }
        rev_chars.push(ch);
        w += cw;
    }
    rev_chars.into_iter().rev().collect()
}

fn render_input_with_cursor(
    s: &str,
    cursor_char: usize,
    max_cols: usize,
    show_cursor: bool,
) -> String {
    if max_cols == 0 {
        return String::new();
    }
    if !show_cursor {
        return tail_by_display_width(s, max_cols);
    }
    let chars: Vec<char> = s.chars().collect();
    let cursor = cursor_char.min(chars.len());
    let before: String = chars[..cursor].iter().collect();
    let after: String = chars[cursor..].iter().collect();

    // Keep the cursor visible within max_cols, allocating trailing space to text after cursor.
    let after_w = after.width();
    let before_budget = if after_w < max_cols / 3 {
        max_cols.saturating_sub(after_w)
    } else {
        (max_cols * 2) / 3
    };
    let before_vis = tail_by_display_width(&before, before_budget);
    let rem = max_cols.saturating_sub(before_vis.width());
    let mut after_vis = String::new();
    let mut w = 0usize;
    for ch in after.chars() {
        let cw = ch.width().unwrap_or(0);
        if w + cw > rem {
            break;
        }
        after_vis.push(ch);
        w += cw;
    }
    format!("{before_vis}▌{after_vis}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use tokio::sync::mpsc;

    use crate::config::{LoadedProject, detect_config};
    use crate::tui::app::Modal;
    use crate::tui::form::PostForm;

    #[tokio::test]
    async fn renders_matrix_of_sizes_and_modals_without_clipping_buttons_or_panicking() {
        let cfg = detect_config(&PathBuf::from("/tmp/galley-ui-test-nonexistent"));
        let project = LoadedProject {
            root: PathBuf::from("/tmp/galley-ui-test-nonexistent"),
            config_path: PathBuf::from("/tmp/galley-ui-test-nonexistent/galley.toml"),
            config: cfg.clone(),
        };
        let (ptx, _prx) = mpsc::unbounded_channel();
        let (htx, _hrx) = mpsc::unbounded_channel();
        let (gtx, _grx) = mpsc::unbounded_channel();
        let mut app = App::new(project, ptx, htx, gtx).unwrap();

        for &(w, h) in &[
            (1, 1),
            (20, 6),
            (40, 12),
            (60, 16),
            (80, 24),
            (82, 24),
            (105, 30),
            (120, 36),
            (160, 45),
        ] {
            let backend = TestBackend::new(w, h);
            let mut terminal = Terminal::new(backend).unwrap();

            app.modal = Modal::None;
            app.chat_open = false;
            terminal.draw(|f| draw(f, &mut app)).unwrap();
            if w >= 80 && h >= 24 {
                let buf = terminal.backend().buffer();
                let footer_row: String = (0..w).map(|x| buf[(x, h - 1)].symbol()).collect();
                assert!(
                    footer_row.contains("help") && footer_row.contains("quit"),
                    "Main footer missing help/quit at {w}x{h}: {footer_row}"
                );
            }

            app.filter_active = true;
            app.filter_query = "rust".into();
            terminal.draw(|f| draw(f, &mut app)).unwrap();
            app.filter_active = false;

            app.chat_open = true;
            app.focus = FocusPane::Chat;
            app.harness_status = HarnessStatus::Thinking;
            terminal.draw(|f| draw(f, &mut app)).unwrap();
            if w >= 40 && h >= 12 {
                let buf = terminal.backend().buffer();
                let footer_row: String = (0..w).map(|x| buf[(x, h - 1)].symbol()).collect();
                assert!(
                    footer_row.contains("Esc") && footer_row.contains("close"),
                    "Chat footer missing Esc close while thinking at {w}x{h}: {footer_row}"
                );
            }
            if w >= 80 && h >= 24 {
                let buf = terminal.backend().buffer();
                let footer_row: String = (0..w).map(|x| buf[(x, h - 1)].symbol()).collect();
                assert!(
                    footer_row.contains("Tab") && footer_row.contains("pane"),
                    "Chat footer missing Tab pane at {w}x{h}: {footer_row}"
                );
            }
            app.harness_status = HarnessStatus::Ready {
                agent_name: "Claude Code".into(),
            };

            // Render chat drawer with Auto mode ON + long pending permission labels + toast
            app.harness.provider.auto_approve = true;
            app.preview.status = PreviewStatus::Running { port: 5173 };
            app.set_toast("Auto ON · ^P ^S saves", ToastKind::Success);
            app.pending_permissions.push_back(crate::tui::app::PendingPermission {
                request_id: serde_json::json!(1),
                title: "Edit a very long blog post filename in src/content/posts/release-notes.md"
                    .into(),
                kind: "edit".into(),
                options: vec![
                    crate::harness::PermissionOption {
                        option_id: "allow_1".into(),
                        name: "Yes, proceed".into(),
                        kind: "allow_once".into(),
                    },
                    crate::harness::PermissionOption {
                        option_id: "always_1".into(),
                        name: "Yes, and don't ask again this session".into(),
                        kind: "allow_always".into(),
                    },
                    crate::harness::PermissionOption {
                        option_id: "reject_1".into(),
                        name: "No, and tell Codex what to do differently".into(),
                        kind: "reject_once".into(),
                    },
                ],
            });
            terminal.draw(|f| draw(f, &mut app)).unwrap();
            if w >= 40 && h >= 12 {
                let buf = terminal.backend().buffer();
                let header_row: String = (0..w).map(|x| buf[(x, 0)].symbol()).collect();
                let chat_r = app.chat_area.get();
                let drawer_rendered: String = (chat_r.y..chat_r.y + chat_r.height)
                    .map(|y| {
                        (chat_r.x..chat_r.x + chat_r.width)
                            .map(|x| buf[(x, y)].symbol())
                            .collect::<String>()
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                assert!(
                    header_row.contains("AUTO"),
                    "Header missing AUTO pill at {w}x{h}: {header_row}"
                );
                assert!(
                    drawer_rendered.contains("[y]")
                        && drawer_rendered.contains("[a]")
                        && drawer_rendered.contains("[A]")
                        && drawer_rendered.contains("[n]"),
                    "Permission options ([y]/[a]/[A]/[n]) clipped in drawer at {w}x{h}:\n{drawer_rendered}"
                );
                if w >= 80 && h >= 24 {
                    let footer_row: String = (0..w).map(|x| buf[(x, h - 1)].symbol()).collect();
                    assert!(
                        footer_row.contains("Auto ON · ^P ^S saves"),
                        "Auto toast truncated at {w}x{h}: {footer_row}"
                    );
                    assert!(
                        drawer_rendered.contains("[A]uto")
                            || drawer_rendered.contains("[A]\u{00a0}Auto"),
                        "Permission [A] Auto label broken/split at {w}x{h}:\n{drawer_rendered}"
                    );
                }
            }
            app.pending_permissions.clear();
            app.toast = None;
            app.preview.status = PreviewStatus::Stopped;
            app.harness.provider.auto_approve = false;
            app.focus = FocusPane::Posts;

            app.modal = Modal::Help { scroll: 0 };
            terminal.draw(|f| draw(f, &mut app)).unwrap();

            app.modal = Modal::ConfirmRevert {
                path: PathBuf::from("/tmp/demo.md"),
                slug: "demo-very-long-post-slug-name".into(),
                edited_after_ai: true,
            };
            terminal.draw(|f| draw(f, &mut app)).unwrap();
            if w >= 60 && h >= 14 {
                let buf = terminal.backend().buffer();
                let rendered: String = (0..h)
                    .map(|y| {
                        (0..w)
                            .map(|x| buf[(x, y)].symbol())
                            .collect::<String>()
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                assert!(rendered.contains("[y]"), "Revert [y] button missing at {w}x{h}");
                assert!(rendered.contains("[n/Esc]"), "Revert [n/Esc] button missing at {w}x{h}");
            }

            app.open_provider_picker();
            terminal.draw(|f| draw(f, &mut app)).unwrap();
            if w >= 40 && h >= 12 {
                let buf = terminal.backend().buffer();
                let rendered: String = (0..h)
                    .map(|y| {
                        (0..w)
                            .map(|x| buf[(x, y)].symbol())
                            .collect::<String>()
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                assert!(
                    rendered.contains("Auto (") || rendered.contains("Auto "),
                    "Provider picker missing Auto row at {w}x{h}:\n{rendered}"
                );
            }
            if w >= 60 && h >= 16 {
                let buf = terminal.backend().buffer();
                let rendered: String = (0..h)
                    .map(|y| {
                        (0..w)
                            .map(|x| buf[(x, y)].symbol())
                            .collect::<String>()
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                assert!(
                    rendered.contains("Claude Code"),
                    "Provider picker missing Claude Code at {w}x{h}"
                );
                assert!(
                    rendered.contains("Tab"),
                    "Provider picker missing Tab hint at {w}x{h}:\n{rendered}"
                );
                assert!(
                    rendered.contains("installed")
                        || rendered.contains("not on PATH")
                        || rendered.contains("ok")
                        || rendered.contains("missing"),
                    "Provider picker clipped status at {w}x{h}:\n{rendered}"
                );
            }

            app.modal = Modal::GitPublish(Box::new(GitPublishState {
                generation: 1,
                status: Some(crate::git::GitRepoStatus {
                    repo_root: PathBuf::from("/tmp/demo"),
                    content_rel_prefix: Some("src/content/posts".into()),
                    branch: "main".into(),
                    is_detached: false,
                    is_unborn: false,
                    upstream: Some("origin/main".into()),
                    upstream_remote: Some("origin".into()),
                    upstream_merge: Some("refs/heads/main".into()),
                    default_remote: Some("origin".into()),
                    ahead: 1,
                    behind: 0,
                    files: vec![
                        crate::git::GitChangedFile {
                            path: "src/content/posts/new-post.md".into(),
                            orig_path: None,
                            kind: GitFileKind::Untracked,
                            is_content: true,
                            is_galley_internal: false,
                            selected: true,
                        },
                        crate::git::GitChangedFile {
                            path: "src/lib/posts.ts".into(),
                            orig_path: None,
                            kind: GitFileKind::Modified,
                            is_content: false,
                            is_galley_internal: false,
                            selected: false,
                        },
                    ],
                    has_unmerged: false,
                    in_merge_or_rebase: false,
                }),
                selected_idx: 0,
                editing_message: false,
                message_input: "publish: new-post".into(),
                message_cursor: 17,
                message_touched: false,
                busy: None,
                error: None,
            }));
            terminal.draw(|f| draw(f, &mut app)).unwrap();
            if w >= 40 && h >= 12 {
                let buf = terminal.backend().buffer();
                let rendered: String = (0..h)
                    .map(|y| {
                        (0..w)
                            .map(|x| buf[(x, y)].symbol())
                            .collect::<String>()
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                assert!(
                    rendered.contains("Git Publish"),
                    "Git modal missing title at {w}x{h}"
                );
                assert!(
                    rendered.contains("Space") || rendered.contains("Spc"),
                    "Git modal missing Space toggle hint at {w}x{h}:\n{rendered}"
                );
                assert!(
                    rendered.contains("Close"),
                    "Git modal clipped Close hint at {w}x{h}:\n{rendered}"
                );
                assert!(
                    rendered.contains("Commit") || rendered.contains("Cmt+Push"),
                    "Git modal mislabeled commit+push at {w}x{h}:\n{rendered}"
                );
                if w >= 60 && h >= 16 {
                    assert!(
                        rendered.contains("publish: new-post"),
                        "Git modal missing commit message at {w}x{h}:\n{rendered}"
                    );
                }
            }

            let trash_dir_tmp = std::env::temp_dir().join("galley-ui-trash-fixture");
            let _ = std::fs::create_dir_all(trash_dir_tmp.join(".galley/trash"));
            let trash_file_tmp = trash_dir_tmp.join(".galley/trash/20261216-100000-000-draft-0.md");
            let _ = std::fs::write(&trash_file_tmp, "# Sample Draft\n\nPreview body marker.\n");
            let listed_tmp =
                crate::content::list_trashed_posts(&trash_dir_tmp, &cfg).unwrap_or_default();

            app.modal = Modal::Trash(Box::new(TrashModalState {
                items: listed_tmp.clone(),
                selected: 0,
                preview_text: "# Sample Draft\n\nPreview body marker.\n".into(),
                preview_scroll: 0,
                confirm: TrashConfirm::None,
                error: None,
            }));
            terminal.draw(|f| draw(f, &mut app)).unwrap();
            if w >= 40 && h >= 12 {
                let buf = terminal.backend().buffer();
                let rendered: String = (0..h)
                    .map(|y| {
                        (0..w)
                            .map(|x| buf[(x, y)].symbol())
                            .collect::<String>()
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                assert!(rendered.contains("Trash"), "Trash modal missing title at {w}x{h}");
                assert!(
                    rendered.contains("Close"),
                    "Trash modal clipped Close at {w}x{h}:\n{rendered}"
                );
                if w >= 80 && h >= 24 {
                    assert!(
                        rendered.contains("Preview body marker."),
                        "Trash modal missing preview at {w}x{h}:\n{rendered}"
                    );
                }
            }

            // Confirm delete at narrow & wide sizes must show title and Cancel cleanly
            app.modal = Modal::Trash(Box::new(TrashModalState {
                items: listed_tmp,
                selected: 0,
                preview_text: String::new(),
                preview_scroll: 0,
                confirm: TrashConfirm::DeleteOne,
                error: None,
            }));
            terminal.draw(|f| draw(f, &mut app)).unwrap();
            if w >= 40 && h >= 12 {
                let buf = terminal.backend().buffer();
                let rendered: String = (0..h)
                    .map(|y| {
                        (0..w)
                            .map(|x| buf[(x, y)].symbol())
                            .collect::<String>()
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                assert!(
                    !rendered.contains("''"),
                    "Trash delete confirmation hid title at {w}x{h}:\n{rendered}"
                );
                assert!(
                    rendered.contains("Cancel"),
                    "Trash delete confirmation clipped Cancel at {w}x{h}:\n{rendered}"
                );
            }
            let _ = std::fs::remove_dir_all(&trash_dir_tmp);

            app.form = Some(PostForm::new_post(&cfg));
            app.modal = Modal::Form(crate::tui::app::FormModalState {
                open_editor_after: false,
            });
            terminal.draw(|f| draw(f, &mut app)).unwrap();
        }

        app.quit();
    }
}
