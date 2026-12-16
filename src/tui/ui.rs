use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap,
};

use crate::config::FieldKind;
use crate::content::{DiffTag, compute_diff_hunks};
use crate::harness::HarnessStatus;
use crate::preview::PreviewStatus;
use crate::theme::{self, Mocha};
use crate::tui::app::{App, ChatRole, FocusPane, Modal, ToastKind};
use crate::tui::form::FormMode;
use crate::tui::markdown::render_markdown;

const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub fn draw(frame: &mut Frame, app: &mut App) {
    let area = frame.area();
    frame.render_widget(Block::default().style(theme::base()), area);

    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // Header bar
            Constraint::Min(10),   // Main workspace
            Constraint::Length(1), // Footer / status bar
        ])
        .split(area);

    draw_header(frame, app, root[0]);
    draw_workspace(frame, app, root[1]);
    draw_footer(frame, app, root[2]);

    // Render active modal on top
    match app.modal.clone() {
        Modal::None => {}
        Modal::Form(_) => draw_form_modal(frame, app, area),
        Modal::ConfirmDelete { slug, title } => draw_delete_modal(frame, &slug, &title, area),
        Modal::ConfirmRevert {
            slug,
            edited_after_ai,
        } => draw_revert_modal(frame, &slug, edited_after_ai, area),
        Modal::ConfirmDiscardInlineEdit { quit_after } => {
            draw_discard_inline_modal(frame, quit_after, area)
        }
        Modal::Diff { scroll } => draw_diff_modal(frame, app, scroll, area),
        Modal::ServerLogs { scroll } => draw_logs_modal(frame, app, scroll, area),
        Modal::Help => draw_help_modal(frame, area),
    }
}

fn draw_header(frame: &mut Frame, app: &App, area: Rect) {
    let mut left_spans = vec![
        Span::styled(" galley ", theme::pill(Mocha::MAUVE)),
        Span::raw(" "),
        Span::styled(
            app.project.config.site.name.clone(),
            Style::default()
                .fg(Mocha::TEXT)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("  ({} posts)", app.posts.len()),
            theme::muted(),
        ),
    ];

    if let Some(post) = app.selected_post() {
        left_spans.push(Span::styled("  │  ", Style::default().fg(Mocha::SURFACE2)));
        left_spans.push(Span::styled(
            format!("{}.{}", post.slug, app.project.config.site.extension),
            Style::default().fg(Mocha::SAPPHIRE),
        ));
    }

    let mut right_spans: Vec<Span<'static>> = Vec::new();

    if app.inline_editor.is_some() {
        right_spans.push(Span::styled(" ✎ INLINE EDIT ", theme::pill(Mocha::PEACH)));
        right_spans.push(Span::raw(" "));
    } else if let Some(post) = app.selected_post()
        && app.post_has_diff(&post.slug)
    {
        right_spans.push(Span::styled(" Δ AI edited [v] ", theme::pill(Mocha::TEAL)));
        right_spans.push(Span::raw(" "));
    }

    match &app.preview.status {
        PreviewStatus::Running { port } => {
            right_spans.push(Span::styled(
                format!(" ● :{port} "),
                theme::pill(Mocha::GREEN),
            ));
        }
        PreviewStatus::Starting => {
            let spin = SPINNER[(app.tick_count as usize) % SPINNER.len()];
            right_spans.push(Span::styled(
                format!(" {spin} starting "),
                theme::pill(Mocha::YELLOW),
            ));
        }
        PreviewStatus::Failed(_) => {
            right_spans.push(Span::styled(" ✕ preview err ", theme::pill(Mocha::RED)));
        }
        PreviewStatus::Stopped => {
            right_spans.push(Span::styled(
                " ○ preview off ",
                Style::default().fg(Mocha::OVERLAY1).bg(Mocha::SURFACE0),
            ));
        }
    }

    right_spans.push(Span::raw(" "));

    match &app.harness_status {
        HarnessStatus::Ready { agent_name } => {
            right_spans.push(Span::styled(
                format!(" ✦ {} ", short_agent_name(agent_name)),
                theme::pill(Mocha::LAVENDER),
            ));
        }
        HarnessStatus::Thinking => {
            let spin = SPINNER[(app.tick_count as usize) % SPINNER.len()];
            right_spans.push(Span::styled(
                format!(" {spin} AI thinking "),
                theme::pill(Mocha::PEACH),
            ));
        }
        HarnessStatus::Connecting => {
            let spin = SPINNER[(app.tick_count as usize) % SPINNER.len()];
            right_spans.push(Span::styled(
                format!(" {spin} ACP... "),
                theme::pill(Mocha::YELLOW),
            ));
        }
        HarnessStatus::AuthRequired(_) => {
            right_spans.push(Span::styled(" ⚠ AI auth ", theme::pill(Mocha::YELLOW)));
        }
        HarnessStatus::Error(_) => {
            right_spans.push(Span::styled(" ✕ AI err ", theme::pill(Mocha::RED)));
        }
        HarnessStatus::Disconnected => {
            right_spans.push(Span::styled(
                format!(" ✦ {} ", app.project.config.ai.harness),
                Style::default().fg(Mocha::OVERLAY1).bg(Mocha::SURFACE0),
            ));
        }
    }

    let chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Min(20), Constraint::Length(56)])
        .split(area);

    frame.render_widget(
        Paragraph::new(Line::from(left_spans)).style(theme::surface()),
        chunks[0],
    );
    frame.render_widget(
        Paragraph::new(Line::from(right_spans))
            .alignment(ratatui::layout::Alignment::Right)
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

fn draw_posts_sidebar(frame: &mut Frame, app: &App, area: Rect) {
    let focused = app.focus == FocusPane::Posts && app.inline_editor.is_none();
    let title = format!(" Devlogs ({}/{}) ", app.filtered_indices.len(), app.posts.len());
    let block = Block::default()
        .title(Span::styled(
            title,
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

    let show_filter = app.filter_active || !app.filter_query.is_empty();
    let (filter_area, list_area) = if show_filter {
        let split = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(1), Constraint::Min(1)])
            .split(inner);
        (Some(split[0]), split[1])
    } else {
        (None, inner)
    };

    if let Some(f_area) = filter_area {
        let cursor = if app.filter_active { "▌" } else { "" };
        let filter_line = Line::from(vec![
            Span::styled(
                " / ",
                Style::default()
                    .fg(Mocha::MAUVE)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("{}{cursor}", app.filter_query),
                Style::default().fg(Mocha::TEXT),
            ),
        ]);
        frame.render_widget(
            Paragraph::new(filter_line).style(Style::default().bg(Mocha::SURFACE0)),
            f_area,
        );
    }

    if app.filtered_indices.is_empty() {
        let empty_msg = if app.posts.is_empty() {
            "No posts yet.\nPress [n] to create one."
        } else {
            "No matching posts.\nPress [Esc] to clear filter."
        };
        frame.render_widget(
            Paragraph::new(empty_msg)
                .style(theme::muted())
                .wrap(Wrap { trim: true }),
            list_area,
        );
        return;
    }

    let items: Vec<ListItem> = app
        .filtered_indices
        .iter()
        .map(|&idx| {
            let post = &app.posts[idx];
            let modified_dot = if app.post_has_diff(&post.slug) {
                Span::styled("● ", Style::default().fg(Mocha::TEAL))
            } else {
                Span::raw("  ")
            };

            let title_line = Line::from(vec![
                modified_dot,
                Span::styled(post.title(), Style::default().fg(Mocha::TEXT)),
            ]);

            let date = post.date();
            let tags_preview = post
                .tags()
                .into_iter()
                .take(2)
                .collect::<Vec<_>>()
                .join(", ");

            let mut meta_spans = vec![Span::raw("  ")];
            if !date.is_empty() {
                meta_spans.push(Span::styled(date, Style::default().fg(Mocha::OVERLAY1)));
            }
            if !tags_preview.is_empty() {
                if !post.date().is_empty() {
                    meta_spans.push(Span::styled(" · ", Style::default().fg(Mocha::SURFACE2)));
                }
                meta_spans.push(Span::styled(
                    tags_preview,
                    Style::default().fg(Mocha::TEAL),
                ));
            }
            let meta_line = Line::from(meta_spans);

            ListItem::new(vec![title_line, meta_line])
        })
        .collect();

    let mut state = ListState::default();
    state.select(Some(app.selected_idx));

    let list = List::new(items)
        .highlight_style(theme::selected_row())
        .highlight_symbol("▎");

    frame.render_stateful_widget(list, list_area, &mut state);
}

fn draw_inline_editor_pane(frame: &mut Frame, app: &mut App, area: Rect) {
    let Some(ed) = app.inline_editor.as_mut() else {
        return;
    };

    let dirty_mark = if ed.dirty { "● " } else { "" };
    let title = format!(
        " {dirty_mark}Editing {} (Ln {}, Col {}) · Ctrl+S Save · Esc Cancel ",
        ed.target_slug,
        ed.row + 1,
        ed.col + 1
    );

    let block = Block::default()
        .title(Span::styled(
            title,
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

    // Visual soft-wrapping so long markdown paragraphs never clip off the right edge
    const GUTTER_W: usize = 7; // "1234 │ "
    let text_w = (inner.width as usize).saturating_sub(GUTTER_W).max(8);

    let mut visual_lines: Vec<Line<'static>> = Vec::new();
    let mut cursor_visual_row: usize = 0;

    for (line_idx, line_text) in ed.lines.iter().enumerate() {
        let is_cursor_line = line_idx == ed.row;
        let chars: Vec<char> = line_text.chars().collect();
        let total_chars = chars.len();
        let cursor_col = ed.col.min(total_chars);

        // Split logical line into wrapped chunks of `text_w` chars (always at least 1 chunk)
        let mut chunk_start = 0usize;
        let mut chunk_idx = 0usize;
        loop {
            let chunk_end = (chunk_start + text_w).min(total_chars);
            let is_last_chunk = chunk_end == total_chars;

            let gutter_str = if chunk_idx == 0 {
                format!("{:>4} │ ", line_idx + 1)
            } else {
                "     │ ".to_string()
            };
            let gutter_style = if is_cursor_line {
                Style::default()
                    .fg(Mocha::PEACH)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Mocha::SURFACE2)
            };

            let mut spans = vec![Span::styled(gutter_str, gutter_style)];

            let cursor_in_chunk = is_cursor_line
                && cursor_col >= chunk_start
                && (cursor_col < chunk_end || (is_last_chunk && cursor_col == chunk_end));

            if cursor_in_chunk {
                cursor_visual_row = visual_lines.len();
                let rel = cursor_col - chunk_start;
                let before: String = chars[chunk_start..chunk_start + rel].iter().collect();
                let cursor_char = chars
                    .get(chunk_start + rel)
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| " ".to_string());
                let after: String = if chunk_start + rel < chunk_end {
                    chars[chunk_start + rel + 1..chunk_end].iter().collect()
                } else {
                    String::new()
                };

                spans.push(Span::styled(
                    before,
                    Style::default().fg(Mocha::TEXT).bg(Mocha::SURFACE0),
                ));
                spans.push(Span::styled(
                    cursor_char,
                    Style::default().fg(Mocha::CRUST).bg(Mocha::PEACH),
                ));
                spans.push(Span::styled(
                    after,
                    Style::default().fg(Mocha::TEXT).bg(Mocha::SURFACE0),
                ));
            } else {
                let seg: String = chars[chunk_start..chunk_end].iter().collect();
                let seg_style = if is_cursor_line {
                    Style::default().fg(Mocha::TEXT).bg(Mocha::SURFACE0)
                } else {
                    Style::default().fg(Mocha::TEXT)
                };
                spans.push(Span::styled(seg, seg_style));
            }

            visual_lines.push(Line::from(spans));

            if is_last_chunk {
                break;
            }
            chunk_start = chunk_end;
            chunk_idx += 1;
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
        frame.render_widget(
            Paragraph::new("Select or create a post ([n]) to preview it here.")
                .style(theme::muted()),
            inner,
        );
        return;
    };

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
                    Span::styled(line.to_string(), Style::default().fg(Mocha::TEXT)),
                ])
            })
            .collect();

        let para = Paragraph::new(Text::from(raw_lines))
            .wrap(Wrap { trim: false })
            .scroll((app.preview_scroll, 0));
        frame.render_widget(para, inner);
        return;
    }

    // Rendered mode: compact frontmatter header card + rendered markdown body
    let has_desc = !post.description().trim().is_empty();
    let has_tags = !post.tags().is_empty();
    let meta_height = 2 + u16::from(has_desc) + u16::from(has_tags) + 1;

    let split = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(meta_height), Constraint::Min(3)])
        .split(inner);

    let mut meta_lines = vec![
        Line::from(Span::styled(
            post.title(),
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
            post.description(),
            Style::default()
                .fg(Mocha::SUBTEXT1)
                .add_modifier(Modifier::ITALIC),
        )));
    }

    if has_tags {
        let mut tag_spans = Vec::new();
        for tag in post.tags() {
            tag_spans.push(Span::styled(format!(" #{tag} "), theme::tag_chip()));
            tag_spans.push(Span::raw(" "));
        }
        meta_lines.push(Line::from(tag_spans));
    }

    meta_lines.push(Line::from(Span::styled(
        "─".repeat(split[0].width.saturating_sub(1) as usize),
        Style::default().fg(Mocha::SURFACE1),
    )));

    frame.render_widget(
        Paragraph::new(Text::from(meta_lines)).wrap(Wrap { trim: true }),
        split[0],
    );

    let rendered = render_markdown(&post.body);
    let body_para = Paragraph::new(rendered)
        .wrap(Wrap { trim: false })
        .scroll((app.preview_scroll, 0));
    frame.render_widget(body_para, split[1]);
}

fn draw_chat_drawer(frame: &mut Frame, app: &App, area: Rect) {
    let focused = app.focus == FocusPane::Chat && app.inline_editor.is_none();
    let block = Block::default()
        .title(Span::styled(
            format!(" AI ({}) ", app.project.config.ai.harness),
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

    let perm_height = if !app.pending_permissions.is_empty() {
        4
    } else {
        0
    };
    let layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(4),              // Transcript
            Constraint::Length(perm_height), // Permission bar (if any)
            Constraint::Length(3),           // Input box
        ])
        .split(inner);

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
                    let md = render_markdown(&msg.content);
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
                        Span::styled("⚙ ", Style::default().fg(status_color)),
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
            Span::styled(format!("{spin} "), Style::default().fg(Mocha::PEACH)),
            Span::styled(
                detail,
                Style::default()
                    .fg(Mocha::OVERLAY1)
                    .add_modifier(Modifier::ITALIC),
            ),
        ]));
    }

    let total_lines = word_wrapped_line_count(&lines, layout[0].width.max(1));
    let transcript = Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false });
    let max_scroll = total_lines
        .saturating_sub(layout[0].height as usize)
        .min(u16::MAX as usize) as u16;
    app.last_chat_max_scroll.set(max_scroll);

    let scroll = if app.chat_auto_scroll {
        max_scroll
    } else {
        app.chat_scroll.min(max_scroll)
    };

    frame.render_widget(transcript.scroll((scroll, 0)), layout[0]);

    if let Some(perm) = app.pending_permissions.front() {
        let queue_suffix = if app.pending_permissions.len() > 1 {
            format!(" (+{} more)", app.pending_permissions.len() - 1)
        } else {
            String::new()
        };
        let perm_block = Block::default()
            .title(Span::styled(
                format!(" Permission Required{queue_suffix} "),
                theme::warning_style(),
            ))
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Mocha::PEACH))
            .style(Style::default().bg(Mocha::MANTLE));

        let allow_once_label = perm
            .options
            .iter()
            .find(|o| o.kind == "allow_once")
            .map(|o| o.name.as_str())
            .unwrap_or("Allow once");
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

        let perm_text = vec![
            Line::from(Span::styled(
                format!("{} ({})", perm.title, perm.kind),
                Style::default().fg(Mocha::TEXT),
            )),
            Line::from(vec![
                Span::styled("[y] ", theme::success_style()),
                Span::styled(
                    format!("{allow_once_label}  "),
                    Style::default().fg(Mocha::SUBTEXT1),
                ),
                Span::styled(
                    "[a] ",
                    Style::default()
                        .fg(Mocha::BLUE)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("{allow_always_label}  "),
                    Style::default().fg(Mocha::SUBTEXT1),
                ),
                Span::styled("[n] ", theme::error_style()),
                Span::styled(reject_label.to_string(), Style::default().fg(Mocha::SUBTEXT1)),
            ]),
        ];
        frame.render_widget(Paragraph::new(perm_text).block(perm_block), layout[1]);
    }

    let cursor = if focused && app.pending_permissions.is_empty() {
        "▌"
    } else {
        ""
    };
    let input_block = Block::default()
        .title(Span::styled(
            " Prompt (Enter send · Ctrl+r reset · F5 reconnect) ",
            theme::muted(),
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(if focused {
            Style::default().fg(Mocha::LAVENDER)
        } else {
            theme::border_unfocused()
        })
        .style(Style::default().bg(Mocha::MANTLE));

    frame.render_widget(
        Paragraph::new(format!("{}{cursor}", app.chat_input))
            .style(Style::default().fg(Mocha::TEXT))
            .wrap(Wrap { trim: false })
            .block(input_block),
        layout[2],
    );
}

fn draw_form_modal(frame: &mut Frame, app: &App, area: Rect) {
    let Some(form) = &app.form else {
        return;
    };

    let popup = centered_rect(66, 76, area);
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

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(4), Constraint::Length(2)])
        .split(inner);

    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut focused_line_y: usize = 0;

    for (idx, field) in form.fields.iter().enumerate() {
        let active = idx == form.focused;
        if active {
            focused_line_y = lines.len();
        }
        let req = if field.spec.required { "*" } else { "" };
        let label_style = if active {
            Style::default()
                .fg(Mocha::MAUVE)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Mocha::SUBTEXT0)
        };

        lines.push(Line::from(Span::styled(
            format!("{}{req}", field.spec.name),
            label_style,
        )));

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
        lines.push(Line::from(Span::styled(val_display, box_style)));

        if active && field.spec.kind == FieldKind::List {
            let suggestions = form.tag_suggestions(&app.all_tags);
            if !suggestions.is_empty() {
                let hint = if form.has_active_tag_fragment() {
                    " Tab/→ insert: "
                } else {
                    " → insert: "
                };
                let mut spans = vec![Span::styled(hint, theme::muted())];
                for (si, s) in suggestions.iter().enumerate() {
                    let chip_style = if si == 0 {
                        theme::pill(Mocha::TEAL)
                    } else {
                        theme::tag_chip()
                    };
                    spans.push(Span::styled(format!(" {s} "), chip_style));
                    spans.push(Span::raw(" "));
                }
                lines.push(Line::from(spans));
            }
        }
        lines.push(Line::default());
    }

    if form.mode == FormMode::NewPost {
        let active = form.is_on_slug();
        if active {
            focused_line_y = lines.len();
        }
        let label_style = if active {
            Style::default()
                .fg(Mocha::MAUVE)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Mocha::SUBTEXT0)
        };
        lines.push(Line::from(Span::styled("slug (filename)", label_style)));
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
        lines.push(Line::from(Span::styled(
            format!(
                " {}{cursor}.{}",
                preview_slug, app.project.config.site.extension
            ),
            box_style,
        )));
    }

    if let Some(err) = &form.error {
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            format!(" ✕ {err}"),
            theme::error_style(),
        )));
    }

    // Keep focused field scrolled into view on shorter terminals
    let view_h = chunks[0].height as usize;
    let form_scroll = if focused_line_y + 3 > view_h {
        (focused_line_y + 3 - view_h).min(u16::MAX as usize) as u16
    } else {
        0
    };

    frame.render_widget(
        Paragraph::new(Text::from(lines))
            .wrap(Wrap { trim: false })
            .scroll((form_scroll, 0)),
        chunks[0],
    );

    let footer = Line::from(vec![
        Span::styled(" Ctrl+S ", theme::key_hint()),
        Span::styled(" Save   ", theme::subtext()),
        Span::styled(" Ctrl+E ", theme::key_hint()),
        Span::styled(" Save & $EDITOR   ", theme::subtext()),
        Span::styled(" Esc ", theme::key_hint()),
        Span::styled(" Cancel", theme::subtext()),
    ]);
    frame.render_widget(Paragraph::new(footer), chunks[1]);
}

fn draw_diff_modal(frame: &mut Frame, app: &App, scroll: u16, area: Rect) {
    let popup = centered_rect(84, 84, area);
    frame.render_widget(Clear, popup);

    let block = Block::default()
        .title(Span::styled(
            " AI Edit Diff  ([u] Revert · [j/k] Scroll · [Esc] Close) ",
            theme::title_focused(),
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Mocha::TEAL))
        .style(Style::default().bg(Mocha::MANTLE));

    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let (Some(post), Some(snap)) = (app.selected_post(), app.selected_snapshot()) else {
        frame.render_widget(
            Paragraph::new("No diff available.").style(theme::muted()),
            inner,
        );
        return;
    };

    let diff_lines = compute_diff_hunks(&snap.before_raw, &post.raw);
    if diff_lines.is_empty() {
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
                format!("+ {}", d.content),
                Style::default().fg(Mocha::GREEN).bg(Mocha::SURFACE0),
            )),
            DiffTag::Delete => Line::from(Span::styled(
                format!("- {}", d.content),
                Style::default().fg(Mocha::RED).bg(Mocha::SURFACE0),
            )),
            DiffTag::Equal => Line::from(Span::styled(
                format!("  {}", d.content),
                Style::default().fg(Mocha::OVERLAY1),
            )),
        })
        .collect();

    frame.render_widget(
        Paragraph::new(Text::from(rendered))
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0)),
        inner,
    );
}

fn draw_logs_modal(frame: &mut Frame, app: &App, scroll: u16, area: Rect) {
    let popup = centered_rect(80, 75, area);
    frame.render_widget(Clear, popup);

    let block = Block::default()
        .title(Span::styled(
            " Preview Server Logs  ([j/k] Scroll · [Esc] Close) ",
            theme::title_focused(),
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Mocha::BLUE))
        .style(Style::default().bg(Mocha::MANTLE));

    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    if app.preview.logs.is_empty() {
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

    frame.render_widget(
        Paragraph::new(Text::from(lines))
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0)),
        inner,
    );
}

fn draw_delete_modal(frame: &mut Frame, slug: &str, title: &str, area: Rect) {
    let popup = centered_fixed_height(56, 9, area);
    frame.render_widget(Clear, popup);

    let block = Block::default()
        .title(Span::styled(" Move Post to Trash ", theme::error_style()))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Mocha::RED))
        .style(Style::default().bg(Mocha::MANTLE));

    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let lines = vec![
        Line::default(),
        Line::from(Span::styled(
            format!("Move \"{title}\" ({slug}) to .galley/trash/?"),
            Style::default()
                .fg(Mocha::TEXT)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(
            "You can recover it later from .galley/trash/.",
            theme::muted(),
        )),
        Line::default(),
        Line::from(vec![
            Span::styled(" [y] ", theme::pill(Mocha::RED)),
            Span::styled(" Move to trash   ", theme::subtext()),
            Span::styled(" [n / Esc] ", theme::key_hint()),
            Span::styled(" Cancel", theme::subtext()),
        ]),
    ];

    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), inner);
}

fn draw_revert_modal(frame: &mut Frame, slug: &str, edited_after_ai: bool, area: Rect) {
    let popup = centered_fixed_height(60, 10, area);
    frame.render_widget(Clear, popup);

    let block = Block::default()
        .title(Span::styled(" Confirm Revert ", theme::warning_style()))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Mocha::PEACH))
        .style(Style::default().bg(Mocha::MANTLE));

    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let mut lines = vec![
        Line::default(),
        Line::from(Span::styled(
            format!("Revert \"{slug}\" to the snapshot taken before the last AI turn?"),
            Style::default()
                .fg(Mocha::TEXT)
                .add_modifier(Modifier::BOLD),
        )),
    ];

    if edited_after_ai {
        lines.push(Line::from(Span::styled(
            "⚠ Warning: this file was manually edited AFTER the AI turn. Reverting will discard those manual edits!",
            theme::error_style(),
        )));
    } else {
        lines.push(Line::from(Span::styled(
            "This restores the exact file content from before the AI turn.",
            theme::muted(),
        )));
    }

    lines.push(Line::default());
    lines.push(Line::from(vec![
        Span::styled(" [y] ", theme::pill(Mocha::PEACH)),
        Span::styled(" Revert   ", theme::subtext()),
        Span::styled(" [n / Esc] ", theme::key_hint()),
        Span::styled(" Cancel", theme::subtext()),
    ]));

    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), inner);
}

fn draw_discard_inline_modal(frame: &mut Frame, quit_after: bool, area: Rect) {
    let popup = centered_fixed_height(52, 8, area);
    frame.render_widget(Clear, popup);

    let block = Block::default()
        .title(Span::styled(" Unsaved Inline Edits ", theme::warning_style()))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Mocha::PEACH))
        .style(Style::default().bg(Mocha::MANTLE));

    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let prompt = if quit_after {
        "Discard unsaved inline edits and quit?"
    } else {
        "Discard unsaved inline edits?"
    };
    let action_label = if quit_after {
        " Discard & quit   "
    } else {
        " Discard   "
    };

    let lines = vec![
        Line::default(),
        Line::from(Span::styled(
            prompt,
            Style::default()
                .fg(Mocha::TEXT)
                .add_modifier(Modifier::BOLD),
        )),
        Line::default(),
        Line::from(vec![
            Span::styled(" [y] ", theme::pill(Mocha::RED)),
            Span::styled(action_label, theme::subtext()),
            Span::styled(" [n / Esc] ", theme::key_hint()),
            Span::styled(" Keep editing", theme::subtext()),
        ]),
    ];

    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), inner);
}

fn draw_help_modal(frame: &mut Frame, area: Rect) {
    let popup = centered_rect(70, 80, area);
    frame.render_widget(Clear, popup);

    let block = Block::default()
        .title(Span::styled(" Galley Keybindings ", theme::title_focused()))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme::border_focused())
        .style(Style::default().bg(Mocha::MANTLE));

    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let bindings = [
        ("Navigation", ""),
        ("j / k / ↑ / ↓", "Move selection or scroll preview"),
        ("PgUp / PgDn / g", "Scroll preview by page / jump to top"),
        ("Ctrl+d / Ctrl+u", "Scroll preview down / up faster"),
        ("Tab / Shift+Tab", "Cycle pane focus (Devlogs → Preview → AI)"),
        ("/", "Filter devlogs by title, slug, or tag"),
        ("", ""),
        ("Writing & Metadata", ""),
        ("n", "Create new post (schema form + template)"),
        ("m", "Edit frontmatter metadata (Ctrl+S save, Ctrl+E save+$EDITOR)"),
        ("i", "Edit post inline inside Galley (Ctrl+S save, Esc cancel)"),
        ("e / Enter", "Open selected post in $EDITOR (Neovim/etc.)"),
        ("r", "Toggle Rendered Markdown / Raw Markdown"),
        ("d", "Move selected post to .galley/trash/"),
        ("R", "Reload posts from disk"),
        ("", ""),
        ("Browser Preview", ""),
        ("o", "Open post in default browser (auto-starts dev server)"),
        ("p", "Start / stop local dev server"),
        ("L", "Inspect preview server logs"),
        ("", ""),
        ("AI Assistant (ACP)", ""),
        ("a", "Toggle & focus AI chat drawer"),
        ("v", "Inspect unified diff hunks of AI edits"),
        ("u", "Revert last AI turn (with confirmation)"),
        ("Ctrl+r (in chat)", "Start a fresh AI session"),
        ("F5 (in chat)", "Reconnect to ACP harness"),
        ("Esc (in chat)", "Cancel streaming turn or return focus"),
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
                        format!("{k:<18}"),
                        Style::default()
                            .fg(Mocha::LAVENDER)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled((*desc).to_string(), Style::default().fg(Mocha::TEXT)),
                ])
            }
        })
        .collect();

    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

fn draw_footer(frame: &mut Frame, app: &App, area: Rect) {
    let hints = if app.inline_editor.is_some() {
        vec![
            ("Ctrl+s", "save"),
            ("Esc", "cancel"),
            ("Arrows", "move"),
            ("PgUp/Dn", "scroll"),
        ]
    } else if app.focus == FocusPane::Chat && app.chat_open {
        vec![
            ("Enter", "send"),
            ("Esc", "cancel/unfocus"),
            ("Ctrl+r", "reset"),
            ("F5", "reconnect"),
            ("Tab", "pane"),
        ]
    } else {
        vec![
            ("n", "new"),
            ("i", "inline"),
            ("e", "$EDITOR"),
            ("m", "meta"),
            ("o", "browser"),
            ("a", "AI"),
            ("?", "help"),
            ("q", "quit"),
        ]
    };

    let mut left = Vec::new();
    for (k, label) in hints {
        left.push(Span::styled(
            format!(" {k} "),
            Style::default()
                .fg(Mocha::CRUST)
                .bg(Mocha::SURFACE2)
                .add_modifier(Modifier::BOLD),
        ));
        left.push(Span::styled(
            format!(" {label} "),
            Style::default().fg(Mocha::SUBTEXT0),
        ));
    }

    let chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Min(30), Constraint::Percentage(40)])
        .split(area);

    frame.render_widget(
        Paragraph::new(Line::from(left)).style(theme::surface()),
        chunks[0],
    );

    if let Some(toast) = &app.toast {
        let style = match toast.kind {
            ToastKind::Info => Style::default().fg(Mocha::SAPPHIRE),
            ToastKind::Success => theme::success_style(),
            ToastKind::Warning => theme::warning_style(),
            ToastKind::Error => theme::error_style(),
        };
        frame.render_widget(
            Paragraph::new(Span::styled(format!("{} ", toast.text), style))
                .alignment(ratatui::layout::Alignment::Right)
                .style(theme::surface()),
            chunks[1],
        );
    } else {
        frame.render_widget(Paragraph::new("").style(theme::surface()), chunks[1]);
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

fn centered_fixed_height(percent_x: u16, height: u16, area: Rect) -> Rect {
    let h = height.min(area.height.saturating_sub(2)).max(1);
    let top_pad = area.height.saturating_sub(h) / 2;
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(top_pad),
            Constraint::Length(h),
            Constraint::Min(0),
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

fn short_agent_name(name: &str) -> String {
    let lower = name.to_lowercase();
    if lower.contains("antigravity") {
        "agy".to_string()
    } else {
        name.chars().take(12).collect()
    }
}

/// Count lines after word-boundary wrapping (matching ratatui's `Wrap { trim: false }`).
fn word_wrapped_line_count(lines: &[Line<'_>], width: u16) -> usize {
    let max_w = width.max(1) as usize;
    let mut total = 0usize;
    for line in lines {
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        if text.is_empty() {
            total += 1;
            continue;
        }
        let mut cur_w = 0usize;
        let mut line_rows = 1usize;
        for word in text.split_inclusive(char::is_whitespace) {
            let word_w = word.chars().count();
            if cur_w == 0 {
                if word_w > max_w {
                    let extra = (word_w - 1) / max_w;
                    line_rows += extra;
                    cur_w = word_w - extra * max_w;
                } else {
                    cur_w = word_w;
                }
            } else if cur_w + word_w <= max_w {
                cur_w += word_w;
            } else {
                line_rows += 1;
                if word_w > max_w {
                    let extra = (word_w - 1) / max_w;
                    line_rows += extra;
                    cur_w = word_w - extra * max_w;
                } else {
                    cur_w = word_w;
                }
            }
        }
        total += line_rows;
    }
    total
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
    async fn renders_workspace_chat_inline_editor_and_modals_without_panicking() {
        let cfg = detect_config(&PathBuf::from("/tmp/galley-ui-test-nonexistent"));
        let project = LoadedProject {
            root: PathBuf::from("/tmp/galley-ui-test-nonexistent"),
            config_path: PathBuf::from("/tmp/galley-ui-test-nonexistent/galley.toml"),
            config: cfg.clone(),
        };
        let (ptx, _prx) = mpsc::unbounded_channel();
        let (htx, _hrx) = mpsc::unbounded_channel();
        let mut app = App::new(project, ptx, htx).unwrap();

        let backend = TestBackend::new(120, 36);
        let mut terminal = Terminal::new(backend).unwrap();

        terminal.draw(|f| draw(f, &mut app)).unwrap();

        app.chat_open = true;
        terminal.draw(|f| draw(f, &mut app)).unwrap();

        app.modal = Modal::Help;
        terminal.draw(|f| draw(f, &mut app)).unwrap();

        app.modal = Modal::ConfirmRevert {
            slug: "demo".into(),
            edited_after_ai: true,
        };
        terminal.draw(|f| draw(f, &mut app)).unwrap();

        app.form = Some(PostForm::new_post(&cfg));
        app.modal = Modal::Form(crate::tui::app::FormModalState {
            open_editor_after: false,
        });
        terminal.draw(|f| draw(f, &mut app)).unwrap();

        // Short terminal safety check
        let small_backend = TestBackend::new(60, 14);
        let mut small_term = Terminal::new(small_backend).unwrap();
        app.modal = Modal::ConfirmDelete {
            slug: "demo".into(),
            title: "Demo".into(),
        };
        small_term.draw(|f| draw(f, &mut app)).unwrap();

        app.quit();
    }
}
