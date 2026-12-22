use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, List, ListItem, Paragraph, Wrap,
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

    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // Header bar
            Constraint::Min(0),    // Main workspace
            Constraint::Length(1), // Footer / Neovim-style `/` search / toast bar
        ])
        .split(area);

    draw_header(frame, app, root[0]);
    draw_workspace(frame, app, root[1]);
    draw_footer(frame, app, root[2]);

    // Render active modal on top
    match app.modal.clone() {
        Modal::None => {}
        Modal::Form(_) => draw_form_modal(frame, app, area),
        Modal::ConfirmDelete { slug, title, .. } => draw_delete_modal(frame, &slug, &title, area),
        Modal::ConfirmRevert {
            slug,
            edited_after_ai,
            ..
        } => draw_revert_modal(frame, &slug, edited_after_ai, area),
        Modal::ConfirmDiscardInlineEdit { quit_after } => {
            draw_discard_modal(frame, "Unsaved Inline Edits", "inline edits", quit_after, area)
        }
        Modal::ConfirmDiscardForm { quit_after } => {
            draw_discard_modal(frame, "Unsaved Form", "metadata form changes", quit_after, area)
        }
        Modal::Diff { scroll } => draw_diff_modal(frame, app, scroll, area),
        Modal::ServerLogs { scroll, follow } => draw_logs_modal(frame, app, scroll, follow, area),
        Modal::ProviderPicker(picker) => draw_provider_picker_modal(frame, app, &picker, area),
        Modal::GitPublish(git_state) => draw_git_publish_modal(frame, app, &git_state, area),
        Modal::Trash(trash_state) => draw_trash_modal(frame, app, &trash_state, area),
        Modal::Help { scroll } => draw_help_modal(frame, app, scroll, area),
    }
}

fn draw_header(frame: &mut Frame, app: &App, area: Rect) {
    // Build prioritized right pills; drop lower-priority pills when width is tight
    let mut pills: Vec<Span<'static>> = Vec::new();

    if !app.pending_permissions.is_empty() && !app.chat_open {
        pills.push(Span::styled(" ⚠ approve [a] ", theme::pill(Mocha::PEACH)));
    } else if app.inline_editor.is_some() {
        pills.push(Span::styled(" ✎ INLINE ", theme::pill(Mocha::PEACH)));
    } else if let Some(post) = app.selected_post()
        && app.post_has_diff(&post.path)
    {
        pills.push(Span::styled(" Δ AI [v] ", theme::pill(Mocha::TEAL)));
    }

    let preview_pill = match &app.preview.status {
        PreviewStatus::Running { port } => {
            Span::styled(format!(" ● :{port} "), theme::pill(Mocha::GREEN))
        }
        PreviewStatus::Starting => {
            let spin = SPINNER[(app.tick_count as usize) % SPINNER.len()];
            Span::styled(format!(" {spin} dev "), theme::pill(Mocha::YELLOW))
        }
        PreviewStatus::Failed(_) => Span::styled(" ✕ dev ", theme::pill(Mocha::RED)),
        PreviewStatus::Stopped => Span::styled(
            " ○ dev ",
            Style::default().fg(Mocha::OVERLAY1).bg(Mocha::SURFACE0),
        ),
    };

    let ai_pill = match &app.harness_status {
        HarnessStatus::Ready { agent_name } => Span::styled(
            format!(" ✦ {} ", short_agent_name(agent_name)),
            theme::pill(Mocha::LAVENDER),
        ),
        HarnessStatus::Thinking => {
            let spin = SPINNER[(app.tick_count as usize) % SPINNER.len()];
            Span::styled(format!(" {spin} AI "), theme::pill(Mocha::PEACH))
        }
        HarnessStatus::Connecting => {
            let spin = SPINNER[(app.tick_count as usize) % SPINNER.len()];
            Span::styled(
                format!(" {spin} {} ", short_agent_name(&app.harness.provider.id)),
                theme::pill(Mocha::YELLOW),
            )
        }
        HarnessStatus::AuthRequired(_) => Span::styled(" ⚠ auth ", theme::pill(Mocha::YELLOW)),
        HarnessStatus::Error(_) => Span::styled(" ✕ AI ", theme::pill(Mocha::RED)),
        HarnessStatus::Disconnected => Span::styled(
            format!(" ✦ {} ", short_agent_name(&app.harness.provider.id)),
            Style::default().fg(Mocha::OVERLAY1).bg(Mocha::SURFACE0),
        ),
    };

    // Build prioritized right pills: (display_order, keep_priority, span)
    // Display left-to-right: [status] [preview] [auto] [ai]
    // Drop lowest priority first when width is tight: preview (0) -> status (1) -> auto (2) -> ai (3)
    let mut entries: Vec<(usize, u8, Span<'static>)> = Vec::new();
    let mut order = 0usize;
    for p in pills {
        entries.push((order, 1, p));
        order += 1;
    }
    entries.push((order, 0, preview_pill));
    order += 1;
    if app.harness.provider.auto_approve {
        entries.push((order, 2, Span::styled(" AUTO ", theme::pill(Mocha::PEACH))));
        order += 1;
    } else if app.auto_off_pending_next_turn() {
        entries.push((order, 2, Span::styled(" AUTO… ", theme::pill(Mocha::YELLOW))));
        order += 1;
    }
    entries.push((order, 3, ai_pill));

    let max_right = (area.width as usize) / 2;
    let total_width = |items: &[(usize, u8, Span<'static>)]| -> usize {
        items.iter().map(|(_, _, s)| s.width()).sum::<usize>() + items.len().saturating_sub(1)
    };
    while entries.len() > 1 && total_width(&entries) > max_right {
        if let Some((drop_idx, _)) = entries
            .iter()
            .enumerate()
            .min_by_key(|(_, (ord, prio, _))| (*prio, *ord))
        {
            entries.remove(drop_idx);
        } else {
            break;
        }
    }

    let mut right_spans: Vec<Span<'static>> = Vec::new();
    let mut right_w = 0usize;
    for (i, (_, _, p)) in entries.into_iter().enumerate() {
        if i > 0 {
            right_spans.push(Span::raw(" "));
            right_w += 1;
        }
        right_w += p.width();
        right_spans.push(p);
    }
    right_w = right_w.min(max_right);

    let left_budget = (area.width as usize).saturating_sub(right_w + 1);
    let mut left_spans = vec![Span::styled(" galley ", theme::pill(Mocha::MAUVE))];
    let mut used = 8usize;

    let site_name = sanitize_single_line(&app.project.config.site.name);
    if left_budget > used + 4 {
        let name_budget = (left_budget - used - 1).min(24);
        let name_str = truncate_ellipsis(&site_name, name_budget);
        left_spans.push(Span::raw(" "));
        used += 1 + name_str.width();
        left_spans.push(Span::styled(
            name_str,
            Style::default()
                .fg(Mocha::TEXT)
                .add_modifier(Modifier::BOLD),
        ));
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
            left_spans.push(Span::styled(sep, Style::default().fg(Mocha::SURFACE2)));
            left_spans.push(Span::styled(
                truncate_ellipsis(&fname, rem),
                Style::default().fg(Mocha::SAPPHIRE),
            ));
        }
    }

    let chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Min(10), Constraint::Length(right_w as u16)])
        .split(area);

    frame.render_widget(
        Paragraph::new(Line::from(left_spans)).style(theme::surface()),
        chunks[0],
    );
    frame.render_widget(
        Paragraph::new(Line::from(right_spans))
            .alignment(Alignment::Right)
            .style(theme::surface()),
        chunks[1],
    );
}

fn draw_workspace(frame: &mut Frame, app: &mut App, area: Rect) {
    let columns = if app.chat_open {
        Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Percentage(24),
                Constraint::Percentage(42),
                Constraint::Percentage(34),
            ])
            .split(area)
    } else {
        Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(28), Constraint::Percentage(72)])
            .split(area)
    };

    app.posts_area.set(columns[0]);
    app.preview_area.set(columns[1]);
    if app.chat_open && columns.len() > 2 {
        app.chat_area.set(columns[2]);
    } else {
        app.chat_area.set(Rect::default());
    }

    draw_posts_sidebar(frame, app, columns[0]);
    if app.inline_editor.is_some() {
        draw_inline_editor_pane(frame, app, columns[1]);
    } else {
        draw_preview_pane(frame, app, columns[1]);
    }
    if app.chat_open && columns.len() > 2 {
        draw_chat_drawer(frame, app, columns[2]);
    }
}

fn draw_posts_sidebar(frame: &mut Frame, app: &mut App, area: Rect) {
    let focused = app.focus == FocusPane::Posts && app.inline_editor.is_none();

    let count_part = format!("({}/{})", app.filtered_indices.len(), app.posts.len());
    let mut title_spans = vec![Span::styled(
        format!(" Devlogs {count_part} "),
        if focused {
            theme::title_focused()
        } else {
            theme::title_unfocused()
        },
    )];

    // When a search filter is committed (not currently typing in bottom bar), show a crisp pill on the border!
    if !app.filter_query.is_empty() && !app.filter_active {
        let max_q = (area.width as usize).saturating_sub(20).max(4);
        let q_short = truncate_ellipsis(&app.filter_query, max_q);
        title_spans.push(Span::styled(
            format!(" /{q_short} "),
            theme::pill(Mocha::PEACH),
        ));
    }

    let block = Block::default()
        .title(Line::from(title_spans))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(if focused {
            theme::border_focused()
        } else {
            theme::border_unfocused()
        })
        .style(theme::base());

    let inner = block.inner(area);
    frame.render_widget(block, area);

    if app.filtered_indices.is_empty() {
        let empty_msg = if app.posts.is_empty() {
            "No devlogs yet.\nPress [n] to create one."
        } else {
            "No matching devlogs.\nPress [Esc] to clear filter."
        };
        frame.render_widget(
            Paragraph::new(empty_msg)
                .style(theme::muted())
                .wrap(Wrap { trim: true }),
            inner,
        );
        return;
    }

    let row_budget = inner.width.saturating_sub(3) as usize;
    let items: Vec<ListItem> = app
        .filtered_indices
        .iter()
        .map(|&idx| {
            let post = &app.posts[idx];
            let has_diff = app.post_has_diff(&post.path);
            let modified_dot = if has_diff {
                Span::styled("● ", Style::default().fg(Mocha::TEAL))
            } else {
                Span::raw("  ")
            };

            let title_clean = sanitize_single_line(&post.title());
            let title_fit = truncate_ellipsis(&title_clean, row_budget.saturating_sub(1));
            let title_line = Line::from(vec![
                modified_dot,
                Span::styled(title_fit, Style::default().fg(Mocha::TEXT)),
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
                meta_spans.push(Span::styled(d_fit, Style::default().fg(Mocha::OVERLAY1)));
            }
            if !tags_preview.is_empty() && meta_rem > 4 {
                if !date_short.is_empty() {
                    meta_spans.push(Span::styled(" · ", Style::default().fg(Mocha::SURFACE2)));
                    meta_rem = meta_rem.saturating_sub(3);
                }
                let t_fit = truncate_ellipsis(&sanitize_single_line(&tags_preview), meta_rem);
                meta_spans.push(Span::styled(t_fit, Style::default().fg(Mocha::TEAL)));
            }
            let meta_line = Line::from(meta_spans);

            ListItem::new(vec![title_line, meta_line])
        })
        .collect();

    app.list_state.select(Some(app.selected_idx));

    let list = List::new(items)
        .highlight_style(theme::selected_row())
        .highlight_symbol("▎");

    frame.render_stateful_widget(list, inner, &mut app.list_state);
}

/// Visual cell item mapping each character in a logical editor line to its display string & width.
struct VisualAtom {
    char_idx: usize,
    display: String,
    width: usize,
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

    let block = Block::default()
        .title(Span::styled(
            truncate_ellipsis(&title, area.width.saturating_sub(2) as usize),
            Style::default()
                .fg(Mocha::PEACH)
                .add_modifier(Modifier::BOLD),
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Mocha::PEACH))
        .style(theme::base());

    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width < 4 || inner.height == 0 {
        return;
    }

    let line_num_digits = ed.lines.len().max(1).to_string().len().max(3);
    let gutter_w = line_num_digits + 3; // "{num} │ "
    let text_w = (inner.width as usize).saturating_sub(gutter_w).max(1);

    let mut visual_lines: Vec<Line<'static>> = Vec::new();
    let mut cursor_visual_row: usize = 0;

    for (line_idx, line_text) in ed.lines.iter().enumerate() {
        let is_cursor_line = line_idx == ed.row;
        let char_count = line_text.chars().count();
        let cursor_col = ed.col.min(char_count);

        // Expand each char into a VisualAtom with accurate display width (`\t` -> 4 spaces, wide CJK/emoji -> 2 cols)
        let mut atoms: Vec<VisualAtom> = Vec::with_capacity(char_count + 1);
        for (ci, ch) in line_text.chars().enumerate() {
            if ch == '\t' {
                atoms.push(VisualAtom {
                    char_idx: ci,
                    display: "    ".to_string(),
                    width: 4,
                });
            } else {
                let w = UnicodeWidthChar::width(ch).unwrap_or(0);
                atoms.push(VisualAtom {
                    char_idx: ci,
                    display: ch.to_string(),
                    width: w,
                });
            }
        }
        // Synthetic end-of-line atom so cursor at `col == char_count` always wraps cleanly onto the next row if full!
        let eol_idx = char_count;

        // Partition atoms into display-width-bounded visual rows
        let mut rows: Vec<Vec<usize>> = Vec::new();
        let mut cur_row: Vec<usize> = Vec::new();
        let mut cur_w = 0usize;

        for (ai, atom) in atoms.iter().enumerate() {
            let aw = atom.width;
            if cur_w > 0 && cur_w + aw > text_w {
                rows.push(std::mem::take(&mut cur_row));
                cur_w = 0;
            }
            cur_row.push(ai);
            cur_w += aw;
        }
        // If cursor is at EOL and current row is already completely full, give EOL its own visual row so cursor stays visible!
        let cursor_at_eol = is_cursor_line && cursor_col == eol_idx;
        let eol_needs_new_row = cursor_at_eol && !cur_row.is_empty() && cur_w >= text_w;
        rows.push(cur_row);
        if eol_needs_new_row {
            rows.push(Vec::new());
        }

        let total_rows = rows.len();
        for (r_idx, atom_indices) in rows.into_iter().enumerate() {
            let gutter_str = if r_idx == 0 {
                format!("{:>width$} │ ", line_idx + 1, width = line_num_digits)
            } else {
                format!("{} │ ", " ".repeat(line_num_digits))
            };
            let gutter_style = if is_cursor_line {
                Style::default()
                    .fg(Mocha::PEACH)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Mocha::SURFACE2)
            };

            let mut spans = vec![Span::styled(gutter_str, gutter_style)];
            let normal_bg = if is_cursor_line {
                Style::default().fg(Mocha::TEXT).bg(Mocha::SURFACE0)
            } else {
                Style::default().fg(Mocha::TEXT)
            };
            let cursor_style = Style::default().fg(Mocha::CRUST).bg(Mocha::PEACH);

            let mut before = String::new();
            let mut cursor_str: Option<String> = None;
            let mut after = String::new();

            for &ai in &atom_indices {
                let atom = &atoms[ai];
                if is_cursor_line && atom.char_idx == cursor_col {
                    cursor_visual_row = visual_lines.len();
                    // If cursor lands on a zero-width combining mark, render a highlighted space so it's visible!
                    let shown = if atom.width == 0 {
                        " ".to_string()
                    } else {
                        atom.display.clone()
                    };
                    cursor_str = Some(shown);
                } else if cursor_str.is_some() {
                    after.push_str(&atom.display);
                } else {
                    before.push_str(&atom.display);
                }
            }

            if cursor_at_eol && r_idx + 1 == total_rows {
                cursor_visual_row = visual_lines.len();
                cursor_str = Some(" ".to_string());
            }

            if !before.is_empty() {
                spans.push(Span::styled(before, normal_bg));
            }
            if let Some(c) = cursor_str {
                spans.push(Span::styled(c, cursor_style));
            }
            if !after.is_empty() {
                spans.push(Span::styled(after, normal_bg));
            }

            visual_lines.push(Line::from(spans));
        }
    }

    ed.ensure_visual_row_visible(cursor_visual_row, inner.height);
    let max_scroll = visual_lines
        .len()
        .saturating_sub(inner.height as usize)
        .min(u16::MAX as usize) as u16;
    ed.scroll = ed.scroll.min(max_scroll);

    let start = ed.scroll as usize;
    let visible: Vec<Line<'static>> = visual_lines
        .into_iter()
        .skip(start)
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

    let block = Block::default()
        .title(Span::styled(
            mode_label,
            if focused {
                theme::title_focused()
            } else {
                theme::title_unfocused()
            },
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(if focused {
            theme::border_focused()
        } else {
            theme::border_unfocused()
        })
        .style(theme::base());

    let inner = block.inner(area);
    frame.render_widget(block, area);

    let Some(post) = app.selected_post() else {
        app.max_preview_scroll.set(0);
        frame.render_widget(
            Paragraph::new("Select or create a devlog ([n]) to preview it here.")
                .style(theme::muted())
                .wrap(Wrap { trim: true }),
            inner,
        );
        return;
    };

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    if app.raw_markdown {
        let raw_lines: Vec<Line<'static>> = post
            .raw
            .lines()
            .enumerate()
            .map(|(idx, line)| {
                Line::from(vec![
                    Span::styled(
                        format!("{:>3} │ ", idx + 1),
                        Style::default().fg(Mocha::SURFACE2),
                    ),
                    Span::styled(line.replace('\t', "    "), Style::default().fg(Mocha::TEXT)),
                ])
            })
            .collect();

        let para = Paragraph::new(Text::from(raw_lines)).wrap(Wrap { trim: false });
        let total = para.line_count(inner.width);
        let max_scroll = total
            .saturating_sub(inner.height as usize)
            .min(u16::MAX as usize) as u16;
        app.max_preview_scroll.set(max_scroll);
        frame.render_widget(para.scroll((app.preview_scroll.min(max_scroll), 0)), inner);
        return;
    }

    // Rendered mode: dynamically sized frontmatter card + dedicated 1-row divider + width-aware Markdown body
    let has_desc = !post.description().trim().is_empty();
    let has_tags = !post.tags().is_empty();

    let mut meta_lines = vec![
        Line::from(Span::styled(
            sanitize_single_line(&post.title()),
            Style::default()
                .fg(Mocha::MAUVE)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(vec![
            Span::styled(
                if post.date().is_empty() {
                    "No date".to_string()
                } else {
                    post.date()
                },
                Style::default().fg(Mocha::SAPPHIRE),
            ),
            Span::styled("  ·  ", Style::default().fg(Mocha::SURFACE2)),
            Span::styled(
                format!("{} words", post.word_count()),
                Style::default().fg(Mocha::OVERLAY1),
            ),
            Span::styled("  ·  ", Style::default().fg(Mocha::SURFACE2)),
            Span::styled(
                format!("/{}", post.slug),
                Style::default().fg(Mocha::OVERLAY1),
            ),
        ]),
    ];

    if has_desc {
        meta_lines.push(Line::from(Span::styled(
            sanitize_single_line(&post.description()),
            Style::default()
                .fg(Mocha::SUBTEXT1)
                .add_modifier(Modifier::ITALIC),
        )));
    }

    if has_tags {
        let mut tag_spans = Vec::new();
        for tag in post.tags() {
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
    let meta_h = needed_meta_h.min(max_meta_h);

    let split = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(meta_h),
            Constraint::Length(1), // Dedicated divider so it is never pushed off
            Constraint::Min(1),
        ])
        .split(inner);

    frame.render_widget(meta_para, split[0]);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            "─".repeat(split[1].width as usize),
            Style::default().fg(Mocha::SURFACE1),
        ))),
        split[1],
    );

    let rendered = render_markdown(&post.body, split[2].width);
    let body_para = Paragraph::new(rendered).wrap(Wrap { trim: false });
    let total = body_para.line_count(split[2].width.max(1));
    let max_scroll = total
        .saturating_sub(split[2].height as usize)
        .min(u16::MAX as usize) as u16;
    app.max_preview_scroll.set(max_scroll);

    frame.render_widget(
        body_para.scroll((app.preview_scroll.min(max_scroll), 0)),
        split[2],
    );
}

fn draw_chat_drawer(frame: &mut Frame, app: &App, area: Rect) {
    let focused = app.focus == FocusPane::Chat && app.inline_editor.is_none();
    let drawer_title = match &app.harness.provider.model {
        Some(model) => format!(" AI ({} · {}) ", app.harness.provider.id, model),
        None => format!(" AI ({}) ", app.harness.provider.id),
    };
    let auto_badge: Option<(&'static str, ratatui::style::Color)> =
        if app.harness.provider.auto_approve {
            Some((" AUTO ", Mocha::PEACH))
        } else if app.auto_off_pending_next_turn() {
            Some((" AUTO… ", Mocha::YELLOW))
        } else {
            None
        };
    let show_auto_badge = auto_badge.is_some() && area.width >= 14;
    let badge_reserve = if show_auto_badge {
        auto_badge.map(|(t, _)| t.width() + 3).unwrap_or(2)
    } else {
        2
    };
    let title_budget = area.width.saturating_sub(badge_reserve as u16) as usize;
    let mut title_spans = vec![Span::styled(
        truncate_ellipsis(&drawer_title, title_budget),
        if focused {
            theme::title_focused()
        } else {
            theme::title_unfocused()
        },
    )];
    if show_auto_badge
        && let Some((badge_text, badge_color)) = auto_badge
    {
        title_spans.push(Span::styled(badge_text, theme::pill(badge_color)));
        title_spans.push(Span::raw(" "));
    }
    let block = Block::default()
        .title(Line::from(title_spans))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(if focused {
            theme::border_focused()
        } else {
            theme::border_unfocused()
        })
        .style(theme::base());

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

        // Compact self-explanatory single-token labels (no internal spaces so tokens never split).
        let compact_opts_line = {
            let mut spans = Vec::new();
            let push_sep = |s: &mut Vec<Span<'static>>| {
                if !s.is_empty() {
                    s.push(Span::raw(" "));
                }
            };
            if has_allow_once {
                spans.push(Span::styled("[y]", theme::success_style()));
                spans.push(Span::styled("es", Style::default().fg(Mocha::SUBTEXT1)));
            }
            if has_allow_always {
                push_sep(&mut spans);
                spans.push(Span::styled(
                    "[a]",
                    Style::default()
                        .fg(Mocha::BLUE)
                        .add_modifier(Modifier::BOLD),
                ));
                spans.push(Span::styled("lways", Style::default().fg(Mocha::SUBTEXT1)));
            }
            if has_allow_once {
                push_sep(&mut spans);
                spans.push(Span::styled(
                    "[A]",
                    Style::default()
                        .fg(Mocha::PEACH)
                        .add_modifier(Modifier::BOLD),
                ));
                spans.push(Span::styled("uto", Style::default().fg(Mocha::SUBTEXT1)));
            }
            push_sep(&mut spans);
            spans.push(Span::styled("[n]", theme::error_style()));
            spans.push(Span::styled("o", Style::default().fg(Mocha::SUBTEXT1)));
            Line::from(spans)
        };

        let wide_opts_line = {
            let allow_once_label = perm
                .options
                .iter()
                .find(|o| o.kind == "allow_once")
                .map(|o| o.name.as_str())
                .unwrap_or("Allow");
            let allow_always_label = perm
                .options
                .iter()
                .find(|o| o.kind == "allow_always")
                .map(|o| o.name.as_str())
                .unwrap_or("Always");
            let reject_label = perm
                .options
                .iter()
                .find(|o| o.kind.starts_with("reject"))
                .map(|o| o.name.as_str())
                .unwrap_or("Reject");
            // Cap each label and join badge+label with NBSP so pairs never split or hide `[A]`/`[n]`.
            let cap = |s: &str| truncate_ellipsis(&sanitize_single_line(s), 16).replace(' ', "\u{00a0}");
            let mut spans = Vec::new();
            let push_sep = |s: &mut Vec<Span<'static>>| {
                if !s.is_empty() {
                    s.push(Span::raw("  "));
                }
            };
            if has_allow_once {
                spans.push(Span::styled("[y]\u{00a0}", theme::success_style()));
                spans.push(Span::styled(
                    cap(allow_once_label),
                    Style::default().fg(Mocha::SUBTEXT1),
                ));
            }
            if has_allow_always {
                push_sep(&mut spans);
                spans.push(Span::styled(
                    "[a]\u{00a0}",
                    Style::default()
                        .fg(Mocha::BLUE)
                        .add_modifier(Modifier::BOLD),
                ));
                spans.push(Span::styled(
                    cap(allow_always_label),
                    Style::default().fg(Mocha::SUBTEXT1),
                ));
            }
            if has_allow_once {
                push_sep(&mut spans);
                spans.push(Span::styled(
                    "[A]\u{00a0}",
                    Style::default()
                        .fg(Mocha::PEACH)
                        .add_modifier(Modifier::BOLD),
                ));
                spans.push(Span::styled("Auto", Style::default().fg(Mocha::SUBTEXT1)));
            }
            push_sep(&mut spans);
            spans.push(Span::styled("[n]\u{00a0}", theme::error_style()));
            spans.push(Span::styled(
                cap(reject_label),
                Style::default().fg(Mocha::SUBTEXT1),
            ));
            Line::from(spans)
        };

        let title_para = Paragraph::new(Line::from(Span::styled(
            format!("{} ({})", sanitize_single_line(&perm.title), perm.kind),
            Style::default().fg(Mocha::TEXT),
        )))
        .wrap(Wrap { trim: true });

        let max_perm_total = inner.height.saturating_sub(3).max(3);
        let max_inner_h = max_perm_total.saturating_sub(2).max(1);

        // Ultra-compact fallback for tiny drawers (e.g. 40x12) so every key stays visible.
        let tiny_opts_line = {
            let mut spans = Vec::new();
            let push_sep = |s: &mut Vec<Span<'static>>| {
                if !s.is_empty() {
                    s.push(Span::raw(" "));
                }
            };
            if has_allow_once {
                spans.push(Span::styled("[y]", theme::success_style()));
            }
            if has_allow_always {
                push_sep(&mut spans);
                spans.push(Span::styled(
                    "[a]",
                    Style::default()
                        .fg(Mocha::BLUE)
                        .add_modifier(Modifier::BOLD),
                ));
            }
            if has_allow_once {
                push_sep(&mut spans);
                spans.push(Span::styled(
                    "[A]",
                    Style::default()
                        .fg(Mocha::PEACH)
                        .add_modifier(Modifier::BOLD),
                ));
            }
            push_sep(&mut spans);
            spans.push(Span::styled("[n]", theme::error_style()));
            Line::from(spans)
        };

        let wide_para = Paragraph::new(wide_opts_line).wrap(Wrap { trim: true });
        let compact_para = Paragraph::new(compact_opts_line).wrap(Wrap { trim: true });
        let tiny_para = Paragraph::new(tiny_opts_line).wrap(Wrap { trim: true });
        let wide_lines = wide_para.line_count(perm_inner_w);
        let compact_lines = compact_para.line_count(perm_inner_w);
        let opts_para = if perm_inner_w >= 34 && wide_lines <= 2 && wide_lines <= max_inner_h as usize
        {
            wide_para
        } else if compact_lines <= max_inner_h as usize {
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

    let perm_height = perm_widget_and_h
        .as_ref()
        .map(|(_, _, _, _, _, h)| *h)
        .unwrap_or(0);

    // Give permission bar and prompt box priority over transcript (`Min(0)`) on short terminals
    let layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(0),              // Transcript
            Constraint::Length(perm_height), // Permission bar (if any)
            Constraint::Length(3),           // Prompt input box
        ])
        .split(inner);

    if layout[0].height > 0 {
        let mut lines: Vec<Line<'static>> = Vec::new();
        if app.chat_messages.is_empty() {
            lines.push(Line::from(Span::styled(
                "Ask AI to improve structure, tighten prose, fix typos, or suggest tags/description.",
                theme::muted(),
            )));
            lines.push(Line::default());
            lines.push(Line::from(Span::styled(
                "Examples:",
                Style::default()
                    .fg(Mocha::LAVENDER)
                    .add_modifier(Modifier::BOLD),
            )));
            lines.push(Line::from(Span::styled(
                " • Tighten the intro and add clearer headings",
                theme::subtext(),
            )));
            lines.push(Line::from(Span::styled(
                " • Write a punchy description and suggest tags",
                theme::subtext(),
            )));
            lines.push(Line::from(Span::styled(
                " • Review this post without editing it yet",
                theme::subtext(),
            )));
            lines.push(Line::default());
            lines.push(Line::from(Span::styled(
                "Snapshots are saved before each AI turn (Tab out, then [v] diff / [u] revert).",
                theme::muted(),
            )));
        } else {
            for msg in &app.chat_messages {
                match &msg.role {
                    ChatRole::User => {
                        lines.push(Line::from(vec![
                            Span::styled(
                                "you ",
                                Style::default()
                                    .fg(Mocha::BLUE)
                                    .add_modifier(Modifier::BOLD),
                            ),
                            Span::styled(msg.content.clone(), Style::default().fg(Mocha::TEXT)),
                        ]));
                        lines.push(Line::default());
                    }
                    ChatRole::Assistant => {
                        lines.push(Line::from(Span::styled(
                            "assistant",
                            Style::default()
                                .fg(Mocha::MAUVE)
                                .add_modifier(Modifier::BOLD),
                        )));
                        let md = render_markdown(&msg.content, layout[0].width);
                        lines.extend(md.lines);
                        lines.push(Line::default());
                    }
                    ChatRole::Tool { status, .. } => {
                        let status_color = match status.as_str() {
                            "completed" => Mocha::GREEN,
                            "failed" | "error" => Mocha::RED,
                            _ => Mocha::YELLOW,
                        };
                        lines.push(Line::from(vec![
                            Span::styled("⚙  ", Style::default().fg(status_color)),
                            Span::styled(msg.content.clone(), Style::default().fg(Mocha::SUBTEXT0)),
                            Span::styled(format!(" [{status}]"), Style::default().fg(status_color)),
                        ]));
                    }
                    ChatRole::System => {
                        for l in msg.content.lines() {
                            lines.push(Line::from(Span::styled(
                                l.to_string(),
                                Style::default().fg(Mocha::PEACH),
                            )));
                        }
                        lines.push(Line::default());
                    }
                }
            }
        }

        if app.harness_status == HarnessStatus::Thinking {
            let spin = SPINNER[(app.tick_count as usize) % SPINNER.len()];
            let detail = app
                .thought_preview
                .as_deref()
                .map(|t| t.replace('\n', " "))
                .unwrap_or_else(|| "Thinking...".to_string());
            lines.push(Line::from(vec![
                Span::styled(format!("{spin}  "), Style::default().fg(Mocha::PEACH)),
                Span::styled(
                    detail,
                    Style::default()
                        .fg(Mocha::OVERLAY1)
                        .add_modifier(Modifier::ITALIC),
                ),
            ]));
        }

        // Exact ratatui wrapped line count (accurate for CJK, emoji, and English word boundaries!)
        let transcript = Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false });
        let total_lines = transcript.line_count(layout[0].width.max(1));
        let max_scroll = total_lines
            .saturating_sub(layout[0].height as usize)
            .min(u16::MAX as usize) as u16;
        app.last_chat_max_scroll.set(max_scroll);

        // Keep empty-state instructions anchored at top (0); auto-scroll live conversation to bottom!
        let scroll = if app.chat_messages.is_empty() {
            0
        } else if app.chat_auto_scroll {
            max_scroll
        } else {
            app.chat_scroll.min(max_scroll)
        };

        frame.render_widget(transcript.scroll((scroll, 0)), layout[0]);
    }

    if let Some((title_para, opts_para, title_h, opts_h, queue_suffix, _)) = perm_widget_and_h {
        let perm_block = Block::default()
            .title(Span::styled(
                format!(" Permission{queue_suffix} "),
                theme::warning_style(),
            ))
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Mocha::PEACH))
            .style(Style::default().bg(Mocha::MANTLE));
        let perm_inner = perm_block.inner(layout[1]);
        frame.render_widget(perm_block, layout[1]);
        let perm_split = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(title_h), Constraint::Length(opts_h)])
            .split(perm_inner);
        if title_h > 0 {
            frame.render_widget(title_para, perm_split[0]);
        }
        frame.render_widget(opts_para, perm_split[1]);
    }

    // Horizontally scrolling prompt input so the end of what you're typing and the `▌` cursor are ALWAYS visible!
    let cursor = if focused && app.pending_permissions.is_empty() {
        "▌"
    } else {
        ""
    };
    let input_block = Block::default()
        .title(Span::styled(" Prompt ", theme::muted()))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(if focused {
            Style::default().fg(Mocha::LAVENDER)
        } else {
            theme::border_unfocused()
        })
        .style(Style::default().bg(Mocha::MANTLE));

    let prompt_inner_w = layout[2].width.saturating_sub(2) as usize;
    let visible_input = tail_by_display_width(&app.chat_input, prompt_inner_w.saturating_sub(1));

    frame.render_widget(
        Paragraph::new(format!("{visible_input}{cursor}"))
            .style(Style::default().fg(Mocha::TEXT))
            .block(input_block),
        layout[2],
    );
}

fn draw_form_modal(frame: &mut Frame, app: &App, area: Rect) {
    let Some(form) = &app.form else {
        return;
    };

    let popup = centered_rect(68, 78, area);
    frame.render_widget(Clear, popup);

    let title = match form.mode {
        FormMode::NewPost => " New Devlog ",
        FormMode::EditMetadata => " Edit Frontmatter ",
    };

    let block = Block::default()
        .title(Span::styled(title, theme::title_focused()))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme::border_focused())
        .style(Style::default().bg(Mocha::MANTLE).fg(Mocha::TEXT));

    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let err_h = if form.error.is_some() { 1 } else { 0 };
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(2),
            Constraint::Length(err_h), // Pinned error row so validation errors are NEVER off-screen
            Constraint::Length(1),     // Pinned responsive footer
        ])
        .split(inner);

    let content_w = chunks[0].width.max(1);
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
        let label_style = if active {
            Style::default()
                .fg(Mocha::MAUVE)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Mocha::SUBTEXT0)
        };

        push_counted(
            &mut lines,
            &mut running_visual_y,
            Line::from(Span::styled(format!("{}{req}", field.spec.name), label_style)),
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

        let box_style = if active {
            Style::default().fg(Mocha::TEXT).bg(Mocha::SURFACE1)
        } else {
            Style::default().fg(Mocha::SUBTEXT1).bg(Mocha::SURFACE0)
        };
        push_counted(
            &mut lines,
            &mut running_visual_y,
            Line::from(Span::styled(val_display, box_style)),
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
        let label_style = if active {
            Style::default()
                .fg(Mocha::MAUVE)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Mocha::SUBTEXT0)
        };
        push_counted(
            &mut lines,
            &mut running_visual_y,
            Line::from(Span::styled("slug (filename)", label_style)),
        );
        let cursor = if active { "▌" } else { "" };
        let preview_slug = if form.slug.is_empty() {
            form.desired_slug()
        } else {
            form.slug.clone()
        };
        let box_style = if active {
            Style::default().fg(Mocha::SAPPHIRE).bg(Mocha::SURFACE1)
        } else {
            Style::default().fg(Mocha::SAPPHIRE).bg(Mocha::SURFACE0)
        };
        push_counted(
            &mut lines,
            &mut running_visual_y,
            Line::from(Span::styled(
                format!(
                    " {}{cursor}.{}",
                    preview_slug, app.project.config.site.extension
                ),
                box_style,
            )),
        );
        if active {
            focused_visual_y = start_y;
            focused_visual_h = (running_visual_y - start_y).max(2);
        }
    }

    let view_h = chunks[0].height as usize;
    let form_scroll = if focused_visual_y + focused_visual_h > view_h {
        (focused_visual_y + focused_visual_h - view_h).min(u16::MAX as usize) as u16
    } else {
        0
    };

    frame.render_widget(
        Paragraph::new(Text::from(lines))
            .wrap(Wrap { trim: false })
            .scroll((form_scroll, 0)),
        chunks[0],
    );

    if let Some(err) = &form.error {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                truncate_ellipsis(&format!(" ✕ {err}"), chunks[1].width as usize),
                theme::error_style(),
            ))),
            chunks[1],
        );
    }

    let footer = if chunks[2].width >= 56 {
        Line::from(vec![
            Span::styled(" Ctrl+S ", theme::key_hint()),
            Span::styled(" Save  ", theme::subtext()),
            Span::styled(" Ctrl+E ", theme::key_hint()),
            Span::styled(" Save+$EDITOR  ", theme::subtext()),
            Span::styled(" Esc ", theme::key_hint()),
            Span::styled(" Cancel", theme::subtext()),
        ])
    } else {
        Line::from(vec![
            Span::styled("^S", theme::key_hint()),
            Span::styled(" Save ", theme::subtext()),
            Span::styled("^E", theme::key_hint()),
            Span::styled(" Edit ", theme::subtext()),
            Span::styled("Esc", theme::key_hint()),
            Span::styled(" Cancel", theme::subtext()),
        ])
    };
    frame.render_widget(Paragraph::new(footer), chunks[2]);
}

fn draw_diff_modal(frame: &mut Frame, app: &App, scroll: u16, area: Rect) {
    let popup = centered_rect(84, 84, area);
    frame.render_widget(Clear, popup);

    let block = Block::default()
        .title(Span::styled(
            " AI Edit Diff  ([u] Revert · [j/k/g/G] Scroll · [Esc] Close) ",
            theme::title_focused(),
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Mocha::TEAL))
        .style(Style::default().bg(Mocha::MANTLE));

    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let (Some(post), Some(snap)) = (app.selected_post(), app.selected_snapshot()) else {
        app.max_diff_scroll.set(0);
        frame.render_widget(
            Paragraph::new("No diff available.").style(theme::muted()),
            inner,
        );
        return;
    };

    let diff_lines = compute_diff_hunks(&snap.before_raw, &post.raw);
    if diff_lines.is_empty() {
        app.max_diff_scroll.set(0);
        frame.render_widget(
            Paragraph::new("No differences from pre-AI snapshot.").style(theme::muted()),
            inner,
        );
        return;
    }

    let rendered: Vec<Line<'static>> = diff_lines
        .into_iter()
        .map(|d| match d.tag {
            DiffTag::HunkHeader => Line::from(Span::styled(
                d.content,
                Style::default()
                    .fg(Mocha::SAPPHIRE)
                    .add_modifier(Modifier::BOLD),
            )),
            DiffTag::Insert => Line::from(Span::styled(
                format!("+ {}", d.content.replace('\t', "    ")),
                Style::default().fg(Mocha::GREEN).bg(Mocha::SURFACE0),
            )),
            DiffTag::Delete => Line::from(Span::styled(
                format!("- {}", d.content.replace('\t', "    ")),
                Style::default().fg(Mocha::RED).bg(Mocha::SURFACE0),
            )),
            DiffTag::Equal => Line::from(Span::styled(
                format!("  {}", d.content.replace('\t', "    ")),
                Style::default().fg(Mocha::OVERLAY1),
            )),
        })
        .collect();

    let para = Paragraph::new(Text::from(rendered)).wrap(Wrap { trim: false });
    let total = para.line_count(inner.width.max(1));
    let max_scroll = total
        .saturating_sub(inner.height as usize)
        .min(u16::MAX as usize) as u16;
    app.max_diff_scroll.set(max_scroll);

    frame.render_widget(para.scroll((scroll.min(max_scroll), 0)), inner);
}

fn draw_logs_modal(frame: &mut Frame, app: &App, scroll: u16, follow: bool, area: Rect) {
    let popup = centered_rect(82, 76, area);
    frame.render_widget(Clear, popup);

    let follow_badge = if follow { " [LIVE] " } else { "" };
    let block = Block::default()
        .title(Span::styled(
            format!(" Preview Server Logs{follow_badge} ([j/k/g/G] · [Esc] Close) "),
            theme::title_focused(),
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Mocha::BLUE))
        .style(Style::default().bg(Mocha::MANTLE));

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
        .map(|l| Line::from(Span::styled(l.clone(), Style::default().fg(Mocha::SUBTEXT1))))
        .collect();

    let para = Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false });
    let total = para.line_count(inner.width.max(1));
    let max_scroll = total
        .saturating_sub(inner.height as usize)
        .min(u16::MAX as usize) as u16;
    app.max_logs_scroll.set(max_scroll);

    let eff_scroll = if follow {
        max_scroll
    } else {
        scroll.min(max_scroll)
    };

    frame.render_widget(para.scroll((eff_scroll, 0)), inner);
}

fn draw_confirm_dialog(
    frame: &mut Frame,
    title: &str,
    border_color: ratatui::style::Color,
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

    let block = Block::default()
        .title(Span::styled(format!(" {title} "), title_style))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border_color))
        .style(Style::default().bg(Mocha::MANTLE));

    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    // Pin the buttons row at the bottom so `[y]` / `[n]` can NEVER be clipped by long wrapped text!
    let split = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(inner);

    frame.render_widget(body_para, split[0]);
    frame.render_widget(Paragraph::new(buttons), split[1]);
}

fn draw_delete_modal(frame: &mut Frame, slug: &str, title: &str, area: Rect) {
    let short_title = truncate_ellipsis(&sanitize_single_line(title), 44);
    let short_slug = truncate_ellipsis(slug, 32);
    let body = vec![
        Line::from(Span::styled(
            format!("Move \"{short_title}\" ({short_slug}) to .galley/trash/?"),
            Style::default()
                .fg(Mocha::TEXT)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(
            "You can recover it later from .galley/trash/.",
            theme::muted(),
        )),
    ];
    let buttons = Line::from(vec![
        Span::styled(" [y] ", theme::pill(Mocha::RED)),
        Span::styled(" Trash  ", theme::subtext()),
        Span::styled(" [n/Esc] ", theme::key_hint()),
        Span::styled(" Cancel", theme::subtext()),
    ]);
    draw_confirm_dialog(
        frame,
        "Move Post to Trash",
        Mocha::RED,
        theme::error_style(),
        body,
        buttons,
        area,
    );
}

fn draw_revert_modal(frame: &mut Frame, slug: &str, edited_after_ai: bool, area: Rect) {
    let short_slug = truncate_ellipsis(slug, 36);
    let mut body = vec![Line::from(Span::styled(
        format!("Revert \"{short_slug}\" to the pre-AI snapshot?"),
        Style::default()
            .fg(Mocha::TEXT)
            .add_modifier(Modifier::BOLD),
    ))];
    if edited_after_ai {
        body.push(Line::from(Span::styled(
            "⚠ File changed after the AI turn — reverting will overwrite manual edits!",
            theme::error_style(),
        )));
    } else {
        body.push(Line::from(Span::styled(
            "Restores the exact file content from before the last AI turn.",
            theme::muted(),
        )));
    }
    let buttons = Line::from(vec![
        Span::styled(" [y] ", theme::pill(Mocha::PEACH)),
        Span::styled(" Revert  ", theme::subtext()),
        Span::styled(" [n/Esc] ", theme::key_hint()),
        Span::styled(" Cancel", theme::subtext()),
    ]);
    draw_confirm_dialog(
        frame,
        "Confirm Revert",
        Mocha::PEACH,
        theme::warning_style(),
        body,
        buttons,
        area,
    );
}

fn draw_discard_modal(
    frame: &mut Frame,
    title: &str,
    what: &str,
    quit_after: bool,
    area: Rect,
) {
    let prompt = if quit_after {
        format!("Discard unsaved {what} and quit?")
    } else {
        format!("Discard unsaved {what}?")
    };
    let action_label = if quit_after {
        " Discard & quit  "
    } else {
        " Discard  "
    };
    let body = vec![Line::from(Span::styled(
        prompt,
        Style::default()
            .fg(Mocha::TEXT)
            .add_modifier(Modifier::BOLD),
    ))];
    let buttons = Line::from(vec![
        Span::styled(" [y] ", theme::pill(Mocha::RED)),
        Span::styled(action_label, theme::subtext()),
        Span::styled(" [n/Esc] ", theme::key_hint()),
        Span::styled(" Keep editing", theme::subtext()),
    ]);
    draw_confirm_dialog(
        frame,
        title,
        Mocha::PEACH,
        theme::warning_style(),
        body,
        buttons,
        area,
    );
}

fn draw_provider_picker_modal(
    frame: &mut Frame,
    app: &App,
    picker: &ProviderPickerState,
    area: Rect,
) {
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

    let block = Block::default()
        .title(Span::styled(" AI Provider ", theme::title_focused()))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme::border_focused())
        .style(Style::default().bg(Mocha::MANTLE).fg(Mocha::TEXT));

    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(3),        // Provider list
            Constraint::Length(2),     // Model override label + input
            Constraint::Length(1),     // Auto-approve toggle row
            Constraint::Length(err_h), // Pinned error row
            Constraint::Length(1),     // Footer
        ])
        .split(inner);

    let active_id = &app.harness.provider.id;
    let inner_w = chunks[0].width as usize;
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
        let is_active = &p.id == active_id;
        let marker = if is_selected { "▎" } else { " " };
        let active_mark = if is_active { "* " } else { "  " };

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

        let row_bg = if is_selected && !picker.editing_model {
            Mocha::SURFACE1
        } else if is_selected {
            Mocha::SURFACE0
        } else {
            Mocha::MANTLE
        };

        let name_style = if is_selected {
            Style::default()
                .fg(Mocha::TEXT)
                .bg(row_bg)
                .add_modifier(Modifier::BOLD)
        } else if p.installed {
            Style::default().fg(Mocha::SUBTEXT1).bg(row_bg)
        } else {
            Style::default().fg(Mocha::OVERLAY1).bg(row_bg)
        };

        let name_text = format!(
            "{:<width$}",
            truncate_ellipsis(&p.display_name, name_col.saturating_sub(1)),
            width = name_col
        );
        let mut used_w = 3 + name_col + status_label.len();
        let mut spans = vec![
            Span::styled(
                marker,
                Style::default()
                    .fg(Mocha::MAUVE)
                    .bg(row_bg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                active_mark,
                Style::default()
                    .fg(Mocha::MAUVE)
                    .bg(row_bg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(name_text, name_style),
        ];

        if show_proto {
            let proto = format!("[{:<11}] ", p.protocol.label());
            used_w += proto.len();
            spans.push(Span::styled(
                proto,
                Style::default().fg(Mocha::SAPPHIRE).bg(row_bg),
            ));
        }

        spans.push(Span::styled(
            status_label,
            Style::default().fg(status_fg).bg(row_bg),
        ));

        if p.auto_approve && used_w + 7 <= inner_w {
            used_w += 7;
            spans.push(Span::styled(
                " [auto]",
                Style::default()
                    .fg(Mocha::PEACH)
                    .bg(row_bg)
                    .add_modifier(Modifier::BOLD),
            ));
        }

        if let Some(m) = &p.model {
            let avail = inner_w.saturating_sub(used_w + 4);
            if avail >= 3 {
                spans.push(Span::styled(
                    format!("  ({})", truncate_ellipsis(m, avail)),
                    Style::default().fg(Mocha::TEAL).bg(row_bg),
                ));
            }
        }

        rows.push(Line::from(spans));
    }

    let list_scroll = if picker.selected >= chunks[0].height as usize {
        (picker.selected + 1 - chunks[0].height as usize) as u16
    } else {
        0
    };
    frame.render_widget(
        Paragraph::new(Text::from(rows)).scroll((list_scroll, 0)),
        chunks[0],
    );

    // Model override box
    let model_label_style = if picker.editing_model {
        Style::default()
            .fg(Mocha::MAUVE)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Mocha::SUBTEXT0)
    };
    let model_box_style = if picker.editing_model {
        Style::default().fg(Mocha::TEXT).bg(Mocha::SURFACE1)
    } else {
        Style::default().fg(Mocha::SUBTEXT1).bg(Mocha::SURFACE0)
    };
    let box_cols = chunks[1].width.saturating_sub(3) as usize;
    let model_display = if picker.model_input.is_empty() && !picker.editing_model {
        " (provider default)".to_string()
    } else {
        let rendered = render_input_with_cursor(
            &picker.model_input,
            picker.model_cursor,
            box_cols,
            picker.editing_model,
        );
        format!(" {rendered}")
    };

    let model_lines = vec![
        Line::from(Span::styled(
            if picker.editing_model {
                "Model override (Ctrl+U clear, Tab list)"
            } else {
                "Model override (Tab to edit)"
            },
            model_label_style,
        )),
        Line::from(Span::styled(model_display, model_box_style)),
    ];
    frame.render_widget(Paragraph::new(Text::from(model_lines)), chunks[1]);

    // Auto-approve toggle row (shows count across all providers + selected provider state)
    let selected_auto = picker.selected_auto_approve();
    let enabled_auto = picker.enabled_auto_count();
    let total_providers = picker.providers.len();
    let auto_check = if selected_auto { "[x]" } else { "[ ]" };
    let auto_state_style = if selected_auto {
        Style::default()
            .fg(Mocha::PEACH)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Mocha::OVERLAY1)
    };
    let toggle_hint = if picker.editing_model {
        "Ctrl+Y toggle"
    } else {
        "Space toggle · a all"
    };
    let auto_w = chunks[2].width;
    let auto_line = if auto_w >= 54 {
        let state = if selected_auto { " On " } else { " Off" };
        Line::from(vec![
            Span::styled(
                format!("Auto ({enabled_auto}/{total_providers}): "),
                Style::default().fg(Mocha::SUBTEXT0),
            ),
            Span::styled(auto_check, auto_state_style),
            Span::styled(format!("{state} · {toggle_hint}"), auto_state_style),
        ])
    } else if auto_w >= 38 {
        let state = if selected_auto { " On" } else { " Off" };
        let short_hint = if picker.editing_model { "^Y" } else { "Spc/a" };
        Line::from(vec![
            Span::styled(
                format!("Auto ({enabled_auto}/{total_providers}): "),
                Style::default().fg(Mocha::SUBTEXT0),
            ),
            Span::styled(auto_check, auto_state_style),
            Span::styled(format!("{state} ({short_hint})"), auto_state_style),
        ])
    } else {
        let short_hint = if picker.editing_model { "^Y" } else { "Spc/a" };
        Line::from(vec![
            Span::styled(
                format!("Auto {enabled_auto}/{total_providers}: "),
                Style::default().fg(Mocha::SUBTEXT0),
            ),
            Span::styled(auto_check, auto_state_style),
            Span::styled(format!(" ({short_hint})"), auto_state_style),
        ])
    };
    frame.render_widget(Paragraph::new(auto_line), chunks[2]);

    if let Some(err) = &picker.error {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                truncate_ellipsis(&format!(" {err}"), chunks[3].width as usize),
                theme::error_style(),
            ))),
            chunks[3],
        );
    }

    let auto_key_wide = if picker.editing_model { " Ctrl+Y " } else { " Space " };
    let auto_key_mid = if picker.editing_model { "^Y" } else { "Space" };
    let auto_key_narrow = if picker.editing_model { "^Y" } else { "Spc/a" };
    let tab_label_wide = if picker.editing_model { " List  " } else { " Model  " };
    let tab_label_mid = if picker.editing_model { " List " } else { " Model " };
    let tab_label_narrow = if picker.editing_model { " Lst " } else { " Mdl " };

    let footer = if !picker.editing_model && chunks[4].width >= 72 {
        Line::from(vec![
            Span::styled(" Enter ", theme::key_hint()),
            Span::styled(" Switch  ", theme::subtext()),
            Span::styled(" Space ", theme::key_hint()),
            Span::styled(" Auto  ", theme::subtext()),
            Span::styled(" a ", theme::key_hint()),
            Span::styled(" All  ", theme::subtext()),
            Span::styled(" Tab ", theme::key_hint()),
            Span::styled(" Model  ", theme::subtext()),
            Span::styled(" Ctrl+S ", theme::key_hint()),
            Span::styled(" Save  ", theme::subtext()),
            Span::styled(" Esc ", theme::key_hint()),
            Span::styled(" Cancel", theme::subtext()),
        ])
    } else if !picker.editing_model && chunks[4].width >= 60 {
        Line::from(vec![
            Span::styled("Enter", theme::key_hint()),
            Span::styled(" Use ", theme::subtext()),
            Span::styled("Space", theme::key_hint()),
            Span::styled(" Auto ", theme::subtext()),
            Span::styled("a", theme::key_hint()),
            Span::styled(" All ", theme::subtext()),
            Span::styled("Tab", theme::key_hint()),
            Span::styled(" Model ", theme::subtext()),
            Span::styled("^S", theme::key_hint()),
            Span::styled(" Save ", theme::subtext()),
            Span::styled("Esc", theme::key_hint()),
            Span::styled(" Close", theme::subtext()),
        ])
    } else if picker.editing_model && chunks[4].width >= 68 {
        Line::from(vec![
            Span::styled(" Enter ", theme::key_hint()),
            Span::styled(" Switch  ", theme::subtext()),
            Span::styled(auto_key_wide, theme::key_hint()),
            Span::styled(" Auto  ", theme::subtext()),
            Span::styled(" Tab ", theme::key_hint()),
            Span::styled(tab_label_wide, theme::subtext()),
            Span::styled(" Ctrl+S ", theme::key_hint()),
            Span::styled(" Save  ", theme::subtext()),
            Span::styled(" Esc ", theme::key_hint()),
            Span::styled(" Cancel", theme::subtext()),
        ])
    } else if chunks[4].width >= 52 {
        Line::from(vec![
            Span::styled("Enter", theme::key_hint()),
            Span::styled(" Use ", theme::subtext()),
            Span::styled(auto_key_mid, theme::key_hint()),
            Span::styled(" Auto ", theme::subtext()),
            Span::styled("Tab", theme::key_hint()),
            Span::styled(tab_label_mid, theme::subtext()),
            Span::styled("^S", theme::key_hint()),
            Span::styled(" Save ", theme::subtext()),
            Span::styled("Esc", theme::key_hint()),
            Span::styled(" Close", theme::subtext()),
        ])
    } else if chunks[4].width >= 40 {
        Line::from(vec![
            Span::styled("Enter", theme::key_hint()),
            Span::styled(" Use ", theme::subtext()),
            Span::styled(auto_key_narrow, theme::key_hint()),
            Span::styled(" Auto ", theme::subtext()),
            Span::styled("Tab", theme::key_hint()),
            Span::styled(tab_label_narrow, theme::subtext()),
            Span::styled("^S", theme::key_hint()),
            Span::styled(" Save ", theme::subtext()),
            Span::styled("Esc", theme::key_hint()),
        ])
    } else {
        Line::from(vec![
            Span::styled("Enter", theme::key_hint()),
            Span::styled(" Use ", theme::subtext()),
            Span::styled(auto_key_narrow, theme::key_hint()),
            Span::styled(" Auto ", theme::subtext()),
            Span::styled("^S", theme::key_hint()),
            Span::styled(" Save ", theme::subtext()),
            Span::styled("Esc", theme::key_hint()),
        ])
    };
    frame.render_widget(Paragraph::new(footer), chunks[4]);
}

fn draw_git_publish_modal(
    frame: &mut Frame,
    app: &App,
    state: &GitPublishState,
    area: Rect,
) {
    let popup_w = ((area.width as u32 * 76) / 100)
        .clamp(46, 90)
        .min(area.width.saturating_sub(2) as u32) as u16;
    let file_count = state.status.as_ref().map(|s| s.files.len()).unwrap_or(0);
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

    let block = Block::default()
        .title(Span::styled(title, theme::title_focused()))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme::border_focused())
        .style(Style::default().bg(Mocha::MANTLE).fg(Mocha::TEXT));

    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(2),           // File list or clean status
            Constraint::Length(msg_h),    // Commit message input
            Constraint::Length(notice_h), // Busy / warning / pinned error row
            Constraint::Length(1),        // Footer
        ])
        .split(inner);

    let inner_w = chunks[0].width as usize;

    if let Some(status) = &state.status {
        if status.files.is_empty() {
            let clean_lines = if status.can_push_existing_commits() {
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
                let detail = if status.ahead > 0 {
                    let plural = if status.ahead == 1 { "" } else { "s" };
                    format!(
                        "{} unpushed commit{plural} ready to push to {target}.",
                        status.ahead
                    )
                } else {
                    format!("Local branch '{}' is ready to push to {target}.", status.branch)
                };
                vec![
                    Line::from(Span::styled(
                        "Working tree is clean.",
                        Style::default()
                            .fg(Mocha::GREEN)
                            .add_modifier(Modifier::BOLD),
                    )),
                    Line::from(Span::styled(detail, Style::default().fg(Mocha::SUBTEXT1))),
                ]
            } else {
                vec![
                    Line::from(Span::styled(
                        "Working tree is clean.",
                        Style::default()
                            .fg(Mocha::GREEN)
                            .add_modifier(Modifier::BOLD),
                    )),
                    Line::from(Span::styled(
                        "Nothing to commit or push.",
                        theme::muted(),
                    )),
                ]
            };
            frame.render_widget(
                Paragraph::new(Text::from(clean_lines)).wrap(Wrap { trim: true }),
                chunks[0],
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
            let header_style = if !state.editing_message {
                Style::default()
                    .fg(Mocha::MAUVE)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Mocha::SUBTEXT0)
            };

            let list_chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Length(1), Constraint::Min(1)])
                .split(chunks[0]);

            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(header_text, header_style))),
                list_chunks[0],
            );

            let mut rows: Vec<Line<'static>> = Vec::with_capacity(status.files.len());
            for (idx, file) in status.files.iter().enumerate() {
                let is_selected = idx == state.selected_idx;
                let row_bg = if is_selected && !state.editing_message {
                    Mocha::SURFACE1
                } else if is_selected {
                    Mocha::SURFACE0
                } else {
                    Mocha::MANTLE
                };
                let marker = if is_selected { "▎" } else { " " };
                let checkbox = if file.kind == GitFileKind::Unmerged {
                    "[!] "
                } else if file.selected {
                    "[x] "
                } else {
                    "[ ] "
                };
                let check_fg = if file.kind == GitFileKind::Unmerged {
                    Mocha::RED
                } else if file.selected {
                    Mocha::GREEN
                } else {
                    Mocha::OVERLAY1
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
                    Span::styled(
                        marker,
                        Style::default()
                            .fg(Mocha::MAUVE)
                            .bg(row_bg)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(checkbox, Style::default().fg(check_fg).bg(row_bg)),
                    Span::styled(
                        format!("{} ", file.kind.badge()),
                        Style::default()
                            .fg(badge_fg)
                            .bg(row_bg)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(path_display, Style::default().fg(path_fg).bg(row_bg)),
                ];
                if !suffix.is_empty() {
                    spans.push(Span::styled(
                        suffix,
                        Style::default().fg(Mocha::OVERLAY0).bg(row_bg),
                    ));
                }
                rows.push(Line::from(spans));
            }

            let view_h = list_chunks[1].height as usize;
            let scroll = if view_h > 0 && state.selected_idx >= view_h {
                (state.selected_idx + 1 - view_h) as u16
            } else {
                0
            };
            frame.render_widget(
                Paragraph::new(Text::from(rows)).scroll((scroll, 0)),
                list_chunks[1],
            );
        }
    } else if state.busy.is_none() && state.error.is_none() {
        frame.render_widget(Paragraph::new("No git status loaded."), chunks[0]);
    }

    if msg_h > 0 {
        let msg_label_style = if state.editing_message {
            Style::default()
                .fg(Mocha::MAUVE)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Mocha::SUBTEXT0)
        };
        let msg_box_style = if state.editing_message {
            Style::default().fg(Mocha::TEXT).bg(Mocha::SURFACE1)
        } else {
            Style::default().fg(Mocha::SUBTEXT1).bg(Mocha::SURFACE0)
        };
        let box_cols = chunks[1].width.saturating_sub(3) as usize;
        let msg_display = if state.message_input.is_empty() && !state.editing_message {
            " (enter commit message)".to_string()
        } else {
            let rendered = render_input_with_cursor(
                &state.message_input,
                state.message_cursor,
                box_cols,
                state.editing_message,
            );
            format!(" {rendered}")
        };
        let msg_lines = vec![
            Line::from(Span::styled(
                if state.editing_message {
                    "Commit message (Ctrl+U clear, Tab files)"
                } else {
                    "Commit message (Tab to edit)"
                },
                msg_label_style,
            )),
            Line::from(Span::styled(msg_display, msg_box_style)),
        ];
        frame.render_widget(Paragraph::new(Text::from(msg_lines)), chunks[1]);
    }

    if notice_h > 0 {
        if let Some(busy_text) = &state.busy {
            let spin = SPINNER[(app.tick_count as usize) % SPINNER.len()];
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    truncate_ellipsis(
                        &sanitize_single_line(&format!(" {spin} {busy_text}")),
                        chunks[2].width as usize,
                    ),
                    Style::default().fg(Mocha::PEACH),
                ))),
                chunks[2],
            );
        } else if let Some(err) = &state.error {
            let clean = sanitize_single_line(err);
            frame.render_widget(
                Paragraph::new(format!(" {clean}"))
                    .style(theme::error_style())
                    .wrap(Wrap { trim: true }),
                chunks[2],
            );
        } else if let Some(st) = &state.status
            && st.behind > 0
        {
            let plural = if st.behind == 1 { "" } else { "s" };
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    truncate_ellipsis(
                        &format!(
                            " Behind remote by {} commit{plural}; pull first if push is rejected.",
                            st.behind
                        ),
                        chunks[2].width as usize,
                    ),
                    theme::warning_style(),
                ))),
                chunks[2],
            );
        }
    }

    let checked = state.checked_count();
    let push_only = checked == 0
        && state
            .status
            .as_ref()
            .is_some_and(|s| s.can_push_existing_commits());
    let can_enter = has_files || push_only;
    let w = chunks[3].width;
    let footer = if has_files && !state.editing_message {
        let enter_wide = if push_only { " Push  " } else { " Commit & Push  " };
        let enter_short = if push_only { " Push " } else { " Cmt+Push " };
        if w >= 87 {
            Line::from(vec![
                Span::styled(" Space ", theme::key_hint()),
                Span::styled(" Toggle  ", theme::subtext()),
                Span::styled(" a ", theme::key_hint()),
                Span::styled(" All  ", theme::subtext()),
                Span::styled(" Enter ", theme::key_hint()),
                Span::styled(enter_wide, theme::subtext()),
                Span::styled(" Ctrl+S ", theme::key_hint()),
                Span::styled(" Commit  ", theme::subtext()),
                Span::styled(" Tab ", theme::key_hint()),
                Span::styled(" Msg  ", theme::subtext()),
                Span::styled(" Esc ", theme::key_hint()),
                Span::styled(" Close", theme::subtext()),
            ])
        } else if w >= 78 {
            Line::from(vec![
                Span::styled(" Space ", theme::key_hint()),
                Span::styled(" Toggle  ", theme::subtext()),
                Span::styled(" Enter ", theme::key_hint()),
                Span::styled(enter_wide, theme::subtext()),
                Span::styled(" Ctrl+S ", theme::key_hint()),
                Span::styled(" Commit  ", theme::subtext()),
                Span::styled(" Tab ", theme::key_hint()),
                Span::styled(" Msg  ", theme::subtext()),
                Span::styled(" Esc ", theme::key_hint()),
                Span::styled(" Close", theme::subtext()),
            ])
        } else if w >= 59 {
            Line::from(vec![
                Span::styled("Space", theme::key_hint()),
                Span::styled(" Toggle  ", theme::subtext()),
                Span::styled("Enter", theme::key_hint()),
                Span::styled(
                    if push_only { " Push  " } else { " Cmt+Push  " },
                    theme::subtext(),
                ),
                Span::styled("^S", theme::key_hint()),
                Span::styled(" Commit  ", theme::subtext()),
                Span::styled("Tab", theme::key_hint()),
                Span::styled(" Msg  ", theme::subtext()),
                Span::styled("Esc", theme::key_hint()),
                Span::styled(" Close", theme::subtext()),
            ])
        } else if w >= 44 {
            Line::from(vec![
                Span::styled("Space", theme::key_hint()),
                Span::styled(" Toggle ", theme::subtext()),
                Span::styled("Enter", theme::key_hint()),
                Span::styled(enter_short, theme::subtext()),
                Span::styled("^S", theme::key_hint()),
                Span::styled(" Cmt ", theme::subtext()),
                Span::styled("Esc", theme::key_hint()),
                Span::styled(" Close", theme::subtext()),
            ])
        } else {
            Line::from(vec![
                Span::styled("Spc", theme::key_hint()),
                Span::styled(" Tgl ", theme::subtext()),
                Span::styled("Enter", theme::key_hint()),
                Span::styled(enter_short, theme::subtext()),
                Span::styled("Esc", theme::key_hint()),
                Span::styled(" Close", theme::subtext()),
            ])
        }
    } else if has_files {
        // Editing commit message (`Space` types a space, `Tab` returns to file list).
        if w >= 64 {
            Line::from(vec![
                Span::styled(" Enter ", theme::key_hint()),
                Span::styled(
                    if push_only { " Push  " } else { " Commit & Push  " },
                    theme::subtext(),
                ),
                Span::styled(" Ctrl+S ", theme::key_hint()),
                Span::styled(" Commit  ", theme::subtext()),
                Span::styled(" Tab ", theme::key_hint()),
                Span::styled(" Files  ", theme::subtext()),
                Span::styled(" Esc ", theme::key_hint()),
                Span::styled(" Close", theme::subtext()),
            ])
        } else if w >= 47 {
            Line::from(vec![
                Span::styled("Enter", theme::key_hint()),
                Span::styled(
                    if push_only { " Push " } else { " Commit+Push " },
                    theme::subtext(),
                ),
                Span::styled("^S", theme::key_hint()),
                Span::styled(" Commit ", theme::subtext()),
                Span::styled("Tab", theme::key_hint()),
                Span::styled(" Files ", theme::subtext()),
                Span::styled("Esc", theme::key_hint()),
                Span::styled(" Close", theme::subtext()),
            ])
        } else {
            let mut spans = vec![
                Span::styled("Enter", theme::key_hint()),
                Span::styled(
                    if push_only { " Push " } else { " Cmt+Push " },
                    theme::subtext(),
                ),
                Span::styled("^S", theme::key_hint()),
                Span::styled(" Cmt ", theme::subtext()),
            ];
            if w >= 41 {
                spans.push(Span::styled("Tab", theme::key_hint()));
                spans.push(Span::styled(" Files ", theme::subtext()));
            }
            spans.push(Span::styled("Esc", theme::key_hint()));
            spans.push(Span::styled(" Close", theme::subtext()));
            Line::from(spans)
        }
    } else {
        let mut spans = Vec::new();
        if can_enter {
            spans.push(Span::styled(" Enter ", theme::key_hint()));
            spans.push(Span::styled(" Push  ", theme::subtext()));
        }
        spans.push(Span::styled(" Esc ", theme::key_hint()));
        spans.push(Span::styled(" Close", theme::subtext()));
        Line::from(spans)
    };
    frame.render_widget(Paragraph::new(footer), chunks[3]);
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

    let block = Block::default()
        .title(Span::styled(title, theme::title_focused()))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme::border_focused())
        .style(Style::default().bg(Mocha::MANTLE).fg(Mocha::TEXT));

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

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(2),           // List (+ preview)
            Constraint::Length(notice_h), // Confirmation / error bar
            Constraint::Length(1),        // Footer
        ])
        .split(inner);

    if state.items.is_empty() {
        app.max_trash_preview_scroll.set(0);
        let empty = Paragraph::new(
            "Trash is empty.\n\nDeleted posts are moved to .galley/trash/ so you can preview, restore, or permanently delete them here.",
        )
        .style(theme::muted())
        .wrap(Wrap { trim: true });
        frame.render_widget(empty, chunks[0]);
    } else {
        // Side-by-side preview starting at 56 inner cols (works on 80x24!); stacked preview on narrower tall panes.
        let side_by_side = chunks[0].width >= 56;
        let stacked_preview = !side_by_side && chunks[0].height >= 8;
        let (list_area, preview_area, preview_border) = if side_by_side {
            let cols = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Percentage(38), Constraint::Percentage(62)])
                .split(chunks[0]);
            (cols[0], Some(cols[1]), Borders::LEFT)
        } else if stacked_preview {
            let split = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Percentage(45), Constraint::Percentage(55)])
                .split(chunks[0]);
            (split[0], Some(split[1]), Borders::TOP)
        } else {
            (chunks[0], None, Borders::NONE)
        };

        let list_w = list_area.width as usize;
        let mut rows: Vec<Line<'static>> = Vec::with_capacity(state.items.len() * 2);
        for (idx, item) in state.items.iter().enumerate() {
            let is_selected = idx == state.selected;
            let row_bg = if is_selected {
                Mocha::SURFACE1
            } else {
                Mocha::MANTLE
            };
            let marker = if is_selected { "▎" } else { " " };
            let title_style = if is_selected {
                Style::default()
                    .fg(Mocha::TEXT)
                    .bg(row_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Mocha::SUBTEXT1).bg(row_bg)
            };
            let title_fit = truncate_ellipsis(
                &sanitize_single_line(&item.title),
                list_w.saturating_sub(2),
            );
            let meta_raw = format!("{} · {}", item.trashed_at, format_size(item.size_bytes));
            let meta_fit = truncate_ellipsis(&meta_raw, list_w.saturating_sub(2));
            rows.push(Line::from(vec![
                Span::styled(
                    marker,
                    Style::default()
                        .fg(Mocha::MAUVE)
                        .bg(row_bg)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!(" {title_fit}"), title_style),
            ]));
            rows.push(Line::from(vec![
                Span::styled("  ", Style::default().bg(row_bg)),
                Span::styled(meta_fit, Style::default().fg(Mocha::OVERLAY1).bg(row_bg)),
            ]));
        }

        let visible_items = (list_area.height as usize / 2).max(1);
        let item_scroll = if state.selected >= visible_items {
            ((state.selected + 1 - visible_items) * 2) as u16
        } else {
            0
        };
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
                .style(Style::default().bg(Mocha::MANTLE));
            if preview_border == Borders::LEFT {
                prev_block = prev_block.padding(ratatui::widgets::Padding::left(1));
            }
            let prev_inner = prev_block.inner(prev_area);
            frame.render_widget(prev_block, prev_area);

            let body_lines: Vec<Line<'static>> = state
                .preview_text
                .lines()
                .map(|l| Line::from(Span::styled(l.to_string(), Style::default().fg(Mocha::TEXT))))
                .collect();
            let para = Paragraph::new(Text::from(body_lines)).wrap(Wrap { trim: false });
            let total = para.line_count(prev_inner.width.max(1));
            let max_scroll = total
                .saturating_sub(prev_inner.height as usize)
                .min(u16::MAX as usize) as u16;
            app.max_trash_preview_scroll.set(max_scroll);
            let clamped = state.preview_scroll.min(max_scroll);
            frame.render_widget(para.scroll((clamped, 0)), prev_inner);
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
            chunks[1],
        );
    }

    let w = chunks[2].width;
    let footer = if state.confirm != TrashConfirm::None {
        if w >= 38 {
            let action = if state.confirm == TrashConfirm::EmptyAll {
                " Empty trash  "
            } else {
                " Delete forever  "
            };
            Line::from(vec![
                Span::styled(" y ", theme::pill(Mocha::RED)),
                Span::styled(action, theme::error_style()),
                Span::styled(" n / Esc ", theme::key_hint()),
                Span::styled(" Cancel", theme::subtext()),
            ])
        } else {
            let action = if state.confirm == TrashConfirm::EmptyAll {
                " Empty "
            } else {
                " Del "
            };
            Line::from(vec![
                Span::styled("y", theme::pill(Mocha::RED)),
                Span::styled(action, theme::error_style()),
                Span::styled("n/Esc", theme::key_hint()),
                Span::styled(" Cancel", theme::subtext()),
            ])
        }
    } else if state.items.is_empty() {
        Line::from(vec![
            Span::styled(" Esc ", theme::key_hint()),
            Span::styled(" Close", theme::subtext()),
        ])
    } else if w >= 87 {
        Line::from(vec![
            Span::styled(" Enter/r ", theme::key_hint()),
            Span::styled(" Restore  ", theme::subtext()),
            Span::styled(" d ", theme::key_hint()),
            Span::styled(" Delete forever  ", theme::subtext()),
            Span::styled(" X ", theme::key_hint()),
            Span::styled(" Empty trash  ", theme::subtext()),
            Span::styled(" PgUp/Dn ", theme::key_hint()),
            Span::styled(" Preview  ", theme::subtext()),
            Span::styled(" Esc ", theme::key_hint()),
            Span::styled(" Close", theme::subtext()),
        ])
    } else if w >= 62 {
        Line::from(vec![
            Span::styled(" Enter/r ", theme::key_hint()),
            Span::styled(" Restore  ", theme::subtext()),
            Span::styled(" d ", theme::key_hint()),
            Span::styled(" Delete forever  ", theme::subtext()),
            Span::styled(" X ", theme::key_hint()),
            Span::styled(" Empty  ", theme::subtext()),
            Span::styled(" Esc ", theme::key_hint()),
            Span::styled(" Close", theme::subtext()),
        ])
    } else if w >= 42 {
        Line::from(vec![
            Span::styled("r", theme::key_hint()),
            Span::styled(" Restore ", theme::subtext()),
            Span::styled("d", theme::key_hint()),
            Span::styled(" Del ", theme::subtext()),
            Span::styled("X", theme::key_hint()),
            Span::styled(" Empty ", theme::subtext()),
            Span::styled("Esc", theme::key_hint()),
            Span::styled(" Close", theme::subtext()),
        ])
    } else {
        Line::from(vec![
            Span::styled("r", theme::key_hint()),
            Span::styled(" Rest ", theme::subtext()),
            Span::styled("d", theme::key_hint()),
            Span::styled(" Del ", theme::subtext()),
            Span::styled("X", theme::key_hint()),
            Span::styled(" All ", theme::subtext()),
            Span::styled("Esc", theme::key_hint()),
            Span::styled(" Close", theme::subtext()),
        ])
    };
    frame.render_widget(Paragraph::new(footer), chunks[2]);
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
        ("Tab / Shift+Tab", "Cycle pane focus (Devlogs → Preview → AI)"),
        ("/  (Esc to clear)", "Filter devlogs in bottom bar (↑↓ selects live)"),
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
        .map(|(k, desc)| {
            if desc.is_empty() {
                if k.is_empty() {
                    Line::default()
                } else {
                    Line::from(Span::styled(
                        (*k).to_string(),
                        Style::default()
                            .fg(Mocha::MAUVE)
                            .add_modifier(Modifier::BOLD),
                    ))
                }
            } else {
                Line::from(vec![
                    Span::styled(
                        format!("{k:<20}"),
                        Style::default()
                            .fg(Mocha::LAVENDER)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled((*desc).to_string(), Style::default().fg(Mocha::TEXT)),
                ])
            }
        })
        .collect();

    let inner_w = popup.width.saturating_sub(2).max(1);
    let inner_h = popup.height.saturating_sub(2).max(1);
    let para = Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false });
    let total = para.line_count(inner_w);
    let max_scroll = total
        .saturating_sub(inner_h as usize)
        .min(u16::MAX as usize) as u16;
    app.max_help_scroll.set(max_scroll);

    let clamped = scroll.min(max_scroll);
    let scroll_hint = if clamped < max_scroll {
        " ↓ more (j/k) "
    } else if max_scroll > 0 {
        " (j/k scroll) "
    } else {
        " "
    };

    let block = Block::default()
        .title(Span::styled(
            format!(" Galley Keybindings{scroll_hint}· [Esc] Close "),
            theme::title_focused(),
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme::border_focused())
        .style(Style::default().bg(Mocha::MANTLE));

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
            Span::styled(
                format!("{visible_query}▌"),
                Style::default().fg(Mocha::TEXT),
            ),
        ]);

        let chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(10), Constraint::Length(right_w as u16)])
            .split(area);

        frame.render_widget(
            Paragraph::new(left).style(Style::default().bg(Mocha::CRUST)),
            chunks[0],
        );
        frame.render_widget(
            Paragraph::new(Span::styled(right_hint, theme::muted()))
                .alignment(Alignment::Right)
                .style(Style::default().bg(Mocha::CRUST)),
            chunks[1],
        );
        return;
    }

    let hints: Vec<(&str, &str)> = if app.inline_editor.is_some() {
        vec![
            ("^S", "save"),
            ("Esc", "cancel"),
            ("↑↓←→", "move"),
            ("PgUp/Dn", "scroll"),
        ]
    } else if app.focus == FocusPane::Chat && app.chat_open {
        let mut chat_hints = if matches!(
            app.harness_status,
            HarnessStatus::Thinking | HarnessStatus::Connecting
        ) {
            vec![("^X", "stop")]
        } else {
            vec![("Enter", "send")]
        };
        chat_hints.push(("Esc", "close"));
        chat_hints.push((
            "^Y",
            if app.harness.provider.auto_approve {
                "auto*"
            } else {
                "auto"
            },
        ));
        chat_hints.extend([
            ("^P", "provider"),
            ("^R", "reset"),
            ("Tab", "pane"),
            ("F5", "reconnect"),
        ]);
        chat_hints
    } else {
        vec![
            ("n", "new"),
            ("i", "inline"),
            ("e", "edit"),
            ("m", "meta"),
            ("/", "find"),
            ("o", "web"),
            ("c", "git"),
            ("T", "trash"),
            ("a", "AI"),
            ("?", "help"),
            ("q", "quit"),
        ]
    };

    let (left_area, toast_area) = if let Some(toast) = &app.toast {
        let toast_w = (toast.text.width() + 3).min((area.width as usize) * 55 / 100);
        let chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(12), Constraint::Length(toast_w as u16)])
            .split(area);
        (chunks[0], Some((chunks[1], toast)))
    } else {
        // Give hints the FULL footer width when there is no toast!
        (area, None)
    };

    // Pack hints cleanly until width budget is reached, reserving `? help` and `q quit` in normal mode.
    let budget = left_area.width as usize;
    let reserve_tail = app.inline_editor.is_none()
        && !(app.focus == FocusPane::Chat && app.chat_open)
        && hints.len() >= 2;
    let (head_hints, tail_hints) = if reserve_tail {
        let tail_w: usize = hints[hints.len() - 2..]
            .iter()
            .map(|(k, l)| k.width() + 2 + l.width() + 2)
            .sum();
        if budget >= tail_w + 10 {
            (&hints[..hints.len() - 2], &hints[hints.len() - 2..])
        } else {
            (&hints[..], &hints[..0])
        }
    } else {
        (&hints[..], &hints[..0])
    };
    let tail_w: usize = tail_hints
        .iter()
        .map(|(k, l)| k.width() + 2 + l.width() + 2)
        .sum();
    let head_budget = budget.saturating_sub(tail_w);

    let mut left_spans = Vec::new();
    let mut used = 0usize;
    let push_hint = |spans: &mut Vec<Span<'static>>, k: &str, label: &str| {
        spans.push(Span::styled(
            format!(" {k} "),
            Style::default()
                .fg(Mocha::CRUST)
                .bg(Mocha::SURFACE2)
                .add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(
            format!(" {label} "),
            Style::default().fg(Mocha::SUBTEXT0),
        ));
    };
    for &(k, label) in head_hints {
        let piece_w = k.width() + 2 + label.width() + 2;
        if used + piece_w > head_budget {
            break;
        }
        push_hint(&mut left_spans, k, label);
        used += piece_w;
    }
    for &(k, label) in tail_hints {
        push_hint(&mut left_spans, k, label);
    }

    frame.render_widget(
        Paragraph::new(Line::from(left_spans)).style(theme::surface()),
        left_area,
    );

    if let Some((t_area, toast)) = toast_area {
        let style = match toast.kind {
            ToastKind::Info => Style::default().fg(Mocha::SAPPHIRE),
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
            Span::styled("│ ", Style::default().fg(Mocha::SURFACE2)),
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
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(area);

    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vertical[1])[1]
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
        "agy".to_string()
    } else if lower.contains("claude") {
        "claude".to_string()
    } else if lower.contains("codex") {
        "codex".to_string()
    } else if lower.contains("opencode") {
        "opencode".to_string()
    } else {
        truncate_ellipsis(name, 10)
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
