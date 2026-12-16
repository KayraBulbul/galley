use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap,
};

use crate::config::FieldKind;
use crate::content::{DiffTag, compute_diff};
use crate::harness::HarnessStatus;
use crate::preview::PreviewStatus;
use crate::theme::{self, Mocha};
use crate::tui::app::{App, ChatRole, FocusPane, Modal, ToastKind};
use crate::tui::form::FormMode;
use crate::tui::markdown::render_markdown;

const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub fn draw(frame: &mut Frame, app: &App) {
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
    match &app.modal {
        Modal::None => {}
        Modal::Form(_) => draw_form_modal(frame, app, area),
        Modal::ConfirmDelete { slug, title } => draw_delete_modal(frame, slug, title, area),
        Modal::Diff { scroll } => draw_diff_modal(frame, app, *scroll, area),
        Modal::ServerLogs { scroll } => draw_logs_modal(frame, app, *scroll, area),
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

    if let Some(post) = app.selected_post()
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

fn draw_workspace(frame: &mut Frame, app: &App, area: Rect) {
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
    draw_preview_pane(frame, app, columns[1]);
    if app.chat_open && columns.len() > 2 {
        draw_chat_drawer(frame, app, columns[2]);
    }
}

fn draw_posts_sidebar(frame: &mut Frame, app: &App, area: Rect) {
    let focused = app.focus == FocusPane::Posts;
    let block = Block::default()
        .title(Span::styled(
            " Posts ",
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
            Span::styled(" / ", Style::default().fg(Mocha::MAUVE).add_modifier(Modifier::BOLD)),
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

fn draw_preview_pane(frame: &mut Frame, app: &App, area: Rect) {
    let focused = app.focus == FocusPane::Preview;
    let mode_label = if app.raw_markdown { " Raw Markdown " } else { " Preview " };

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
    let focused = app.focus == FocusPane::Chat;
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

    let perm_height = if app.pending_permission.is_some() { 4 } else { 0 };
    let layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(4),              // Transcript
            Constraint::Length(perm_height), // Permission bar (if any)
            Constraint::Length(3),           // Input box
        ])
        .split(inner);

    // Build chat transcript lines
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
            "Pre-edit snapshots are saved automatically ([v] diff, [u] undo).",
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
            Span::styled(detail, Style::default().fg(Mocha::OVERLAY1).add_modifier(Modifier::ITALIC)),
        ]));
    }

    let approx_lines = estimate_wrapped_lines(&lines, layout[0].width.max(1));
    let scroll = if app.chat_auto_scroll {
        approx_lines.saturating_sub(layout[0].height)
    } else {
        app.chat_scroll
    };

    frame.render_widget(
        Paragraph::new(Text::from(lines))
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0)),
        layout[0],
    );

    if let Some(perm) = &app.pending_permission {
        let perm_block = Block::default()
            .title(Span::styled(" Permission Required ", theme::warning_style()))
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Mocha::PEACH))
            .style(Style::default().bg(Mocha::MANTLE));
        let perm_text = vec![
            Line::from(Span::styled(
                format!("{} ({})", perm.title, perm.kind),
                Style::default().fg(Mocha::TEXT),
            )),
            Line::from(vec![
                Span::styled("[y] ", theme::success_style()),
                Span::styled("Allow once  ", Style::default().fg(Mocha::SUBTEXT1)),
                Span::styled("[a] ", Style::default().fg(Mocha::BLUE).add_modifier(Modifier::BOLD)),
                Span::styled("Always  ", Style::default().fg(Mocha::SUBTEXT1)),
                Span::styled("[n] ", theme::error_style()),
                Span::styled("Reject", Style::default().fg(Mocha::SUBTEXT1)),
            ]),
        ];
        frame.render_widget(Paragraph::new(perm_text).block(perm_block), layout[1]);
    }

    let cursor = if focused && app.pending_permission.is_none() {
        "▌"
    } else {
        ""
    };
    let input_block = Block::default()
        .title(Span::styled(
            " Prompt (Enter send · Ctrl+r reset · R reconnect) ",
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

    let popup = centered_rect(64, 70, area);
    frame.render_widget(Clear, popup);

    let title = match form.mode {
        FormMode::NewPost => " New Post ",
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

    let mut lines: Vec<Line<'static>> = Vec::new();
    for (idx, field) in form.fields.iter().enumerate() {
        let active = idx == form.focused;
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
            let check = if field.bool_val { "[x] true" } else { "[ ] false" };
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
                let mut spans = vec![Span::styled(" Tab to insert: ", theme::muted())];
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
        lines.push(Line::default());
    }

    if let Some(err) = &form.error {
        lines.push(Line::from(Span::styled(
            format!(" ✕ {err}"),
            theme::error_style(),
        )));
        lines.push(Line::default());
    }

    lines.push(Line::from(vec![
        Span::styled(" Ctrl+S ", theme::key_hint()),
        Span::styled(" Save   ", theme::subtext()),
        Span::styled(" Ctrl+E ", theme::key_hint()),
        Span::styled(" Save & $EDITOR   ", theme::subtext()),
        Span::styled(" Esc ", theme::key_hint()),
        Span::styled(" Cancel", theme::subtext()),
    ]));

    frame.render_widget(Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false }), inner);
}

fn draw_diff_modal(frame: &mut Frame, app: &App, scroll: u16, area: Rect) {
    let popup = centered_rect(82, 82, area);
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

    let (Some(post), Some(before)) = (app.selected_post(), app.selected_snapshot()) else {
        frame.render_widget(
            Paragraph::new("No diff available.").style(theme::muted()),
            inner,
        );
        return;
    };

    let diff_lines = compute_diff(before, &post.raw);
    let rendered: Vec<Line<'static>> = diff_lines
        .into_iter()
        .map(|d| match d.tag {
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
    let popup = centered_rect(50, 22, area);
    frame.render_widget(Clear, popup);

    let block = Block::default()
        .title(Span::styled(" Delete Post ", theme::error_style()))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Mocha::RED))
        .style(Style::default().bg(Mocha::MANTLE));

    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let lines = vec![
        Line::default(),
        Line::from(Span::styled(
            format!("Delete \"{title}\" ({slug})?"),
            Style::default()
                .fg(Mocha::TEXT)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(
            "This removes the markdown file from disk.",
            theme::muted(),
        )),
        Line::default(),
        Line::from(vec![
            Span::styled(" [y] ", theme::pill(Mocha::RED)),
            Span::styled(" Delete   ", theme::subtext()),
            Span::styled(" [n / Esc] ", theme::key_hint()),
            Span::styled(" Cancel", theme::subtext()),
        ]),
    ];

    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), inner);
}

fn draw_help_modal(frame: &mut Frame, area: Rect) {
    let popup = centered_rect(66, 72, area);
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
        ("Tab / Shift+Tab", "Cycle pane focus (Posts → Preview → AI)"),
        ("/", "Filter posts by title, slug, or tag"),
        ("Ctrl+d / Ctrl+u", "Scroll preview down / up faster"),
        ("", ""),
        ("Writing & Metadata", ""),
        ("n", "Create new post (schema-driven form + template)"),
        ("m", "Edit frontmatter metadata of selected post"),
        ("e / Enter", "Open selected post in $EDITOR (Neovim/etc.)"),
        ("r", "Toggle Rendered Markdown / Raw Markdown"),
        ("d", "Delete selected post (with confirmation)"),
        ("R", "Reload posts from disk"),
        ("", ""),
        ("Browser Preview", ""),
        ("o", "Open post in default browser (auto-starts server)"),
        ("p", "Start / stop local dev server"),
        ("L", "Inspect preview server logs"),
        ("", ""),
        ("AI Assistant (ACP)", ""),
        ("a", "Toggle & focus AI chat drawer"),
        ("v", "Inspect diff of AI changes to current post"),
        ("u", "Undo / revert current post to pre-AI snapshot"),
        ("Ctrl+r (in chat)", "Start a fresh AI session"),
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
    let hints = if app.focus == FocusPane::Chat && app.chat_open {
        vec![
            ("Enter", "send"),
            ("Esc", "cancel/unfocus"),
            ("Ctrl+r", "reset"),
            ("v", "diff"),
            ("u", "undo"),
        ]
    } else {
        vec![
            ("n", "new"),
            ("e", "edit"),
            ("m", "meta"),
            ("r", "raw"),
            ("o", "browser"),
            ("p", "server"),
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
        .constraints([Constraint::Min(30), Constraint::Percentage(42)])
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

fn short_agent_name(name: &str) -> String {
    let lower = name.to_lowercase();
    if lower.contains("antigravity") {
        "agy".to_string()
    } else {
        name.chars().take(12).collect()
    }
}

fn estimate_wrapped_lines(lines: &[Line<'_>], width: u16) -> u16 {
    let w = width.max(1) as usize;
    let total: usize = lines
        .iter()
        .map(|l| {
            let len = l.width();
            if len == 0 { 1 } else { len.div_ceil(w) }
        })
        .sum();
    total.min(u16::MAX as usize) as u16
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
    async fn renders_workspace_chat_and_modals_without_panicking() {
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

        // Standard layout
        terminal.draw(|f| draw(f, &app)).unwrap();

        // With AI drawer open
        app.chat_open = true;
        terminal.draw(|f| draw(f, &app)).unwrap();

        // Help modal
        app.modal = Modal::Help;
        terminal.draw(|f| draw(f, &app)).unwrap();

        // New post form modal
        app.form = Some(PostForm::new_post(&cfg));
        app.modal = Modal::Form(crate::tui::app::FormModalState {
            open_editor_after: false,
        });
        terminal.draw(|f| draw(f, &app)).unwrap();

        // Small terminal safety check
        let small_backend = TestBackend::new(60, 18);
        let mut small_term = Terminal::new(small_backend).unwrap();
        app.modal = Modal::None;
        small_term.draw(|f| draw(f, &app)).unwrap();

        app.quit();
    }
}
