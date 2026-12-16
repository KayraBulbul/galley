use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span, Text};

use crate::theme::Mocha;

/// Render Markdown into Catppuccin Mocha styled ratatui `Text`, sized to `max_width` so rules & borders never overflow.
pub fn render_markdown(input: &str, max_width: u16) -> Text<'static> {
    let expanded = input.replace('\t', "    ");
    let avail = max_width.saturating_sub(2).max(12) as usize;

    let mut options = Options::empty();
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TASKLISTS);
    options.insert(Options::ENABLE_TABLES);

    let parser = Parser::new_ext(&expanded, options);

    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut current_spans: Vec<Span<'static>> = Vec::new();
    let mut style_stack: Vec<Style> = vec![Style::default().fg(Mocha::TEXT)];
    let mut list_stack: Vec<Option<u64>> = Vec::new();
    let mut blockquote_depth: usize = 0;
    let mut in_code_block = false;
    let mut code_buffer = String::new();
    let mut code_lang = String::new();
    let mut active_heading: Option<HeadingLevel> = None;
    let mut link_dest: Option<String> = None;
    let mut active_image: Option<(String, String)> = None;
    let mut in_table_head = false;
    let mut table_row_cells: Vec<String> = Vec::new();
    let mut current_cell: Option<String> = None;

    let flush_line = |lines: &mut Vec<Line<'static>>,
                      spans: &mut Vec<Span<'static>>,
                      bq_depth: usize| {
        if spans.is_empty() {
            return;
        }
        let mut out = Vec::new();
        for _ in 0..bq_depth {
            out.push(Span::styled("▎ ", Style::default().fg(Mocha::LAVENDER)));
        }
        out.append(spans);
        lines.push(Line::from(out));
    };

    for event in parser {
        match event {
            Event::Start(tag) => match tag {
                Tag::Heading { level, .. } => {
                    flush_line(&mut lines, &mut current_spans, blockquote_depth);
                    if !lines.is_empty() {
                        lines.push(Line::default());
                    }
                    active_heading = Some(level);
                    let (prefix, color) = match level {
                        HeadingLevel::H1 => ("# ", Mocha::MAUVE),
                        HeadingLevel::H2 => ("## ", Mocha::BLUE),
                        HeadingLevel::H3 => ("### ", Mocha::TEAL),
                        HeadingLevel::H4 => ("#### ", Mocha::PEACH),
                        _ => ("##### ", Mocha::LAVENDER),
                    };
                    let heading_style = Style::default().fg(color).add_modifier(Modifier::BOLD);
                    current_spans.push(Span::styled(
                        prefix.to_string(),
                        Style::default().fg(Mocha::SURFACE2),
                    ));
                    style_stack.push(heading_style);
                }
                Tag::Paragraph => {}
                Tag::BlockQuote(_) => {
                    flush_line(&mut lines, &mut current_spans, blockquote_depth);
                    blockquote_depth += 1;
                    style_stack.push(
                        Style::default()
                            .fg(Mocha::SUBTEXT1)
                            .add_modifier(Modifier::ITALIC),
                    );
                }
                Tag::CodeBlock(kind) => {
                    flush_line(&mut lines, &mut current_spans, blockquote_depth);
                    in_code_block = true;
                    code_buffer.clear();
                    code_lang = match kind {
                        CodeBlockKind::Fenced(lang) => lang.trim().to_string(),
                        CodeBlockKind::Indented => String::new(),
                    };
                }
                Tag::List(start) => {
                    flush_line(&mut lines, &mut current_spans, blockquote_depth);
                    list_stack.push(start);
                }
                Tag::Item => {
                    flush_line(&mut lines, &mut current_spans, blockquote_depth);
                    let depth = list_stack.len().saturating_sub(1);
                    let indent = "  ".repeat(depth);
                    let bullet = match list_stack.last_mut() {
                        Some(Some(num)) => {
                            let b = format!("{indent}{num}. ");
                            *num += 1;
                            b
                        }
                        _ => format!("{indent}• "),
                    };
                    current_spans.push(Span::styled(bullet, Style::default().fg(Mocha::MAUVE)));
                }
                Tag::Table(_) => {
                    flush_line(&mut lines, &mut current_spans, blockquote_depth);
                }
                Tag::TableHead => {
                    in_table_head = true;
                    table_row_cells.clear();
                }
                Tag::TableRow => {
                    table_row_cells.clear();
                }
                Tag::TableCell => {
                    current_cell = Some(String::new());
                }
                Tag::Emphasis => {
                    let next = top_style(&style_stack).add_modifier(Modifier::ITALIC);
                    style_stack.push(next);
                }
                Tag::Strong => {
                    let next = top_style(&style_stack)
                        .fg(Mocha::ROSEWATER)
                        .add_modifier(Modifier::BOLD);
                    style_stack.push(next);
                }
                Tag::Strikethrough => {
                    let next = top_style(&style_stack)
                        .fg(Mocha::OVERLAY1)
                        .add_modifier(Modifier::CROSSED_OUT);
                    style_stack.push(next);
                }
                Tag::Link { dest_url, .. } => {
                    link_dest = Some(dest_url.to_string());
                    let next = Style::default()
                        .fg(Mocha::SAPPHIRE)
                        .add_modifier(Modifier::UNDERLINED);
                    style_stack.push(next);
                }
                Tag::Image { dest_url, .. } => {
                    active_image = Some((dest_url.to_string(), String::new()));
                }
                _ => {}
            },
            Event::End(tag_end) => match tag_end {
                TagEnd::Heading(_) => {
                    style_stack.pop();
                    flush_line(&mut lines, &mut current_spans, blockquote_depth);
                    if matches!(active_heading, Some(HeadingLevel::H1 | HeadingLevel::H2)) {
                        let rule_color = if active_heading == Some(HeadingLevel::H1) {
                            Mocha::MAUVE
                        } else {
                            Mocha::SURFACE1
                        };
                        let rule_len = avail.min(48);
                        lines.push(Line::from(Span::styled(
                            "─".repeat(rule_len),
                            Style::default().fg(rule_color),
                        )));
                    }
                    active_heading = None;
                    lines.push(Line::default());
                }
                TagEnd::Paragraph => {
                    flush_line(&mut lines, &mut current_spans, blockquote_depth);
                    if list_stack.is_empty() {
                        lines.push(Line::default());
                    }
                }
                TagEnd::BlockQuote(_) => {
                    flush_line(&mut lines, &mut current_spans, blockquote_depth);
                    blockquote_depth = blockquote_depth.saturating_sub(1);
                    style_stack.pop();
                    if blockquote_depth == 0 {
                        lines.push(Line::default());
                    }
                }
                TagEnd::CodeBlock => {
                    in_code_block = false;
                    let box_w = avail.min(44);
                    let label = if code_lang.is_empty() {
                        "code"
                    } else {
                        code_lang.as_str()
                    };
                    let prefix = format!("┌─ {label} ");
                    let fill = box_w.saturating_sub(prefix.chars().count());
                    let header = format!("{prefix}{}", "─".repeat(fill));
                    lines.push(Line::from(Span::styled(
                        header,
                        Style::default().fg(Mocha::SAPPHIRE),
                    )));
                    for code_line in code_buffer.lines() {
                        lines.push(Line::from(vec![
                            Span::styled("│ ", Style::default().fg(Mocha::SURFACE2)),
                            Span::styled(
                                code_line.to_string(),
                                Style::default().fg(Mocha::GREEN).bg(Mocha::SURFACE0),
                            ),
                        ]));
                    }
                    lines.push(Line::from(Span::styled(
                        format!("└{}", "─".repeat(box_w.saturating_sub(1))),
                        Style::default().fg(Mocha::SURFACE2),
                    )));
                    lines.push(Line::default());
                }
                TagEnd::List(_) => {
                    flush_line(&mut lines, &mut current_spans, blockquote_depth);
                    list_stack.pop();
                    if list_stack.is_empty() {
                        lines.push(Line::default());
                    }
                }
                TagEnd::Item => {
                    flush_line(&mut lines, &mut current_spans, blockquote_depth);
                }
                TagEnd::TableCell => {
                    if let Some(cell) = current_cell.take() {
                        table_row_cells.push(cell.trim().to_string());
                    }
                }
                TagEnd::TableHead => {
                    let cols = table_row_cells.len().max(1);
                    let col_w = (avail.saturating_sub((cols - 1) * 3) / cols).clamp(6, 18);
                    lines.push(render_table_row(&table_row_cells, col_w, true));
                    lines.push(Line::from(Span::styled(
                        "─".repeat(avail.min(cols * (col_w + 3))),
                        Style::default().fg(Mocha::SURFACE2),
                    )));
                    table_row_cells.clear();
                    in_table_head = false;
                }
                TagEnd::TableRow => {
                    if !in_table_head {
                        let cols = table_row_cells.len().max(1);
                        let col_w = (avail.saturating_sub((cols - 1) * 3) / cols).clamp(6, 18);
                        lines.push(render_table_row(&table_row_cells, col_w, false));
                        table_row_cells.clear();
                    }
                }
                TagEnd::Table => {
                    lines.push(Line::default());
                }
                TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => {
                    style_stack.pop();
                }
                TagEnd::Link => {
                    style_stack.pop();
                    if let Some(dest) = link_dest.take() {
                        current_spans.push(Span::styled(
                            format!(" ({dest})"),
                            Style::default().fg(Mocha::OVERLAY1),
                        ));
                    }
                }
                TagEnd::Image => {
                    if let Some((url, alt)) = active_image.take() {
                        let label = if alt.trim().is_empty() {
                            format!("[image: {url}]")
                        } else {
                            format!("[image: {} ({url})]", alt.trim())
                        };
                        current_spans.push(Span::styled(label, Style::default().fg(Mocha::PINK)));
                    }
                }
                _ => {}
            },
            Event::Text(text) => {
                if let Some((_, alt_buf)) = active_image.as_mut() {
                    alt_buf.push_str(&text);
                } else if let Some(cell) = current_cell.as_mut() {
                    cell.push_str(&text);
                } else if in_code_block {
                    code_buffer.push_str(&text);
                } else {
                    current_spans.push(Span::styled(text.to_string(), top_style(&style_stack)));
                }
            }
            Event::Code(code) => {
                if let Some((_, alt_buf)) = active_image.as_mut() {
                    alt_buf.push_str(&code);
                } else if let Some(cell) = current_cell.as_mut() {
                    cell.push_str(&code);
                } else {
                    current_spans.push(Span::styled(
                        format!(" {code} "),
                        Style::default().fg(Mocha::PEACH).bg(Mocha::SURFACE0),
                    ));
                }
            }
            Event::Html(html) | Event::InlineHtml(html) => {
                let clean = html.trim();
                if !clean.is_empty() {
                    current_spans.push(Span::styled(
                        clean.to_string(),
                        Style::default().fg(Mocha::OVERLAY1),
                    ));
                }
            }
            Event::SoftBreak => {
                if in_code_block {
                    code_buffer.push('\n');
                } else if let Some(cell) = current_cell.as_mut() {
                    cell.push(' ');
                } else {
                    current_spans.push(Span::raw(" "));
                }
            }
            Event::HardBreak => {
                flush_line(&mut lines, &mut current_spans, blockquote_depth);
            }
            Event::Rule => {
                flush_line(&mut lines, &mut current_spans, blockquote_depth);
                lines.push(Line::from(Span::styled(
                    "━".repeat(avail.min(48)),
                    Style::default().fg(Mocha::SURFACE2),
                )));
                lines.push(Line::default());
            }
            Event::TaskListMarker(checked) => {
                let (marker, color) = if checked {
                    ("[✓] ", Mocha::GREEN)
                } else {
                    ("[ ] ", Mocha::OVERLAY1)
                };
                current_spans.push(Span::styled(
                    marker.to_string(),
                    Style::default().fg(color),
                ));
            }
            _ => {}
        }
    }

    flush_line(&mut lines, &mut current_spans, blockquote_depth);
    Text::from(lines)
}

fn render_table_row(cells: &[String], col_w: usize, is_header: bool) -> Line<'static> {
    let style = if is_header {
        Style::default()
            .fg(Mocha::LAVENDER)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Mocha::TEXT)
    };
    let mut spans = Vec::new();
    for (idx, cell) in cells.iter().enumerate() {
        if idx > 0 {
            spans.push(Span::styled(" │ ", Style::default().fg(Mocha::SURFACE2)));
        }
        spans.push(Span::styled(format!("{cell:<col_w$}"), style));
    }
    Line::from(spans)
}

fn top_style(stack: &[Style]) -> Style {
    stack
        .last()
        .copied()
        .unwrap_or_else(|| Style::default().fg(Mocha::TEXT))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_headings_lists_code_tables_and_images_fitting_narrow_width() {
        let md = "# Title\n\nSome **bold** and `code`.\n\n![alt text](/img.png)\n\n| A | B |\n|---|---|\n| 1 | 2 |\n\n> outer\n>> inner\n\n```rust\n\tfn main() {}\n```\n";
        let text = render_markdown(md, 30);
        let joined: String = text
            .lines
            .iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("[image: alt text (/img.png)]"));
        assert!(joined.contains("    fn main() {}"));
        assert!(joined.contains("▎ ▎ "));
        assert!(joined.contains("│"));
        // Heading underline must not exceed narrow pane width
        for line in &text.lines {
            let s = line.to_string();
            if s.starts_with('─') {
                assert!(s.chars().count() <= 30);
            }
        }
    }
}
