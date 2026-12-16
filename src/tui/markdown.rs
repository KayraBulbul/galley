use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span, Text};

use crate::theme::Mocha;

/// Render Markdown into Catppuccin Mocha styled ratatui `Text`.
pub fn render_markdown(input: &str) -> Text<'static> {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TASKLISTS);
    options.insert(Options::ENABLE_TABLES);

    let parser = Parser::new_ext(input, options);

    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut current_spans: Vec<Span<'static>> = Vec::new();
    let mut style_stack: Vec<Style> = vec![Style::default().fg(Mocha::TEXT)];
    let mut list_stack: Vec<Option<u64>> = Vec::new();
    let mut in_blockquote = false;
    let mut in_code_block = false;
    let mut code_buffer = String::new();
    let mut code_lang = String::new();
    let mut active_heading: Option<HeadingLevel> = None;
    let mut link_dest: Option<String> = None;

    let flush_line = |lines: &mut Vec<Line<'static>>,
                      spans: &mut Vec<Span<'static>>,
                      blockquote: bool| {
        if spans.is_empty() {
            return;
        }
        let mut out = Vec::new();
        if blockquote {
            out.push(Span::styled("▎ ", Style::default().fg(Mocha::LAVENDER)));
        }
        out.append(spans);
        lines.push(Line::from(out));
    };

    for event in parser {
        match event {
            Event::Start(tag) => match tag {
                Tag::Heading { level, .. } => {
                    flush_line(&mut lines, &mut current_spans, in_blockquote);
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
                    flush_line(&mut lines, &mut current_spans, in_blockquote);
                    in_blockquote = true;
                    style_stack.push(
                        Style::default()
                            .fg(Mocha::SUBTEXT1)
                            .add_modifier(Modifier::ITALIC),
                    );
                }
                Tag::CodeBlock(kind) => {
                    flush_line(&mut lines, &mut current_spans, in_blockquote);
                    in_code_block = true;
                    code_buffer.clear();
                    code_lang = match kind {
                        CodeBlockKind::Fenced(lang) => lang.trim().to_string(),
                        CodeBlockKind::Indented => String::new(),
                    };
                }
                Tag::List(start) => {
                    flush_line(&mut lines, &mut current_spans, in_blockquote);
                    list_stack.push(start);
                }
                Tag::Item => {
                    flush_line(&mut lines, &mut current_spans, in_blockquote);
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
                    current_spans.push(Span::styled(
                        format!("[image: {dest_url}]"),
                        Style::default().fg(Mocha::PINK),
                    ));
                }
                _ => {}
            },
            Event::End(tag_end) => match tag_end {
                TagEnd::Heading(_) => {
                    style_stack.pop();
                    flush_line(&mut lines, &mut current_spans, in_blockquote);
                    if matches!(active_heading, Some(HeadingLevel::H1 | HeadingLevel::H2)) {
                        let rule_color = if active_heading == Some(HeadingLevel::H1) {
                            Mocha::MAUVE
                        } else {
                            Mocha::SURFACE1
                        };
                        lines.push(Line::from(Span::styled(
                            "─".repeat(48),
                            Style::default().fg(rule_color),
                        )));
                    }
                    active_heading = None;
                    lines.push(Line::default());
                }
                TagEnd::Paragraph => {
                    flush_line(&mut lines, &mut current_spans, in_blockquote);
                    if list_stack.is_empty() {
                        lines.push(Line::default());
                    }
                }
                TagEnd::BlockQuote(_) => {
                    flush_line(&mut lines, &mut current_spans, in_blockquote);
                    in_blockquote = false;
                    style_stack.pop();
                    lines.push(Line::default());
                }
                TagEnd::CodeBlock => {
                    in_code_block = false;
                    let header = if code_lang.is_empty() {
                        "┌─ code ─────────────────────────────".to_string()
                    } else {
                        format!("┌─ {code_lang} ─────────────────────────────")
                    };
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
                        "└────────────────────────────────────",
                        Style::default().fg(Mocha::SURFACE2),
                    )));
                    lines.push(Line::default());
                }
                TagEnd::List(_) => {
                    flush_line(&mut lines, &mut current_spans, in_blockquote);
                    list_stack.pop();
                    if list_stack.is_empty() {
                        lines.push(Line::default());
                    }
                }
                TagEnd::Item => {
                    flush_line(&mut lines, &mut current_spans, in_blockquote);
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
                _ => {}
            },
            Event::Text(text) => {
                if in_code_block {
                    code_buffer.push_str(&text);
                } else {
                    current_spans.push(Span::styled(text.to_string(), top_style(&style_stack)));
                }
            }
            Event::Code(code) => {
                current_spans.push(Span::styled(
                    format!(" {code} "),
                    Style::default().fg(Mocha::PEACH).bg(Mocha::SURFACE0),
                ));
            }
            Event::SoftBreak => {
                if in_code_block {
                    code_buffer.push('\n');
                } else {
                    current_spans.push(Span::raw(" "));
                }
            }
            Event::HardBreak => {
                flush_line(&mut lines, &mut current_spans, in_blockquote);
            }
            Event::Rule => {
                flush_line(&mut lines, &mut current_spans, in_blockquote);
                lines.push(Line::from(Span::styled(
                    "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━",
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
                current_spans.push(Span::styled(marker.to_string(), Style::default().fg(color)));
            }
            _ => {}
        }
    }

    flush_line(&mut lines, &mut current_spans, in_blockquote);
    Text::from(lines)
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
    fn renders_headings_lists_and_code_blocks() {
        let md = "# Title\n\nSome **bold** and `code`.\n\n- one\n- two\n\n```rust\nfn main() {}\n```\n";
        let text = render_markdown(md);
        assert!(text.lines.len() >= 8);
    }
}
