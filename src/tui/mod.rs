pub mod app;
pub mod form;
pub mod markdown;
pub mod ui;

use std::io;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result};
use crossterm::event::{
    DisableMouseCapture, EnableMouseCapture, Event, EventStream, KeyEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use futures::StreamExt;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use tokio::sync::mpsc;

use crate::config::LoadedProject;
use crate::tui::app::{App, ToastKind};

pub async fn run(project: LoadedProject) -> Result<()> {
    let (preview_tx, mut preview_rx) = mpsc::unbounded_channel();
    let (harness_tx, mut harness_rx) = mpsc::unbounded_channel();
    let mut app = App::new(project, preview_tx, harness_tx)?;

    enable_raw_mode().context("Failed to enable raw terminal mode")?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    let result = event_loop(&mut terminal, &mut app, &mut preview_rx, &mut harness_rx).await;

    // Always restore terminal state cleanly, even on error
    app.quit();
    disable_raw_mode().ok();
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    )
    .ok();
    terminal.show_cursor().ok();

    result
}

async fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
    preview_rx: &mut mpsc::UnboundedReceiver<crate::preview::PreviewEvent>,
    harness_rx: &mut mpsc::UnboundedReceiver<crate::harness::HarnessEvent>,
) -> Result<()> {
    let mut events = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(250));

    loop {
        terminal.draw(|frame| ui::draw(frame, app))?;

        if app.should_quit {
            break;
        }

        // Handle $EDITOR handoff cleanly by suspending the TUI and recreating EventStream
        if let Some(editor_path) = app.pending_editor.take() {
            drop(events);
            match launch_editor(terminal, &editor_path) {
                Ok(()) => {
                    app.reload_posts(None);
                    app.set_toast("Returned from editor", ToastKind::Success);
                }
                Err(err) => {
                    app.set_toast(format!("Editor error: {err}"), ToastKind::Error);
                }
            }
            events = EventStream::new();
            continue;
        }

        tokio::select! {
            _ = tick.tick() => {
                app.on_tick();
            }
            Some(ev) = preview_rx.recv() => {
                app.on_preview_event(ev);
            }
            Some(ev) = harness_rx.recv() => {
                app.on_harness_event(ev);
            }
            maybe_event = events.next() => {
                match maybe_event {
                    Some(Ok(Event::Key(key))) if key.kind == KeyEventKind::Press => {
                        app.handle_key(key);
                    }
                    Some(Ok(Event::Mouse(mouse))) => {
                        app.handle_mouse(mouse);
                    }
                    Some(Ok(Event::Resize(_, _))) => {}
                    Some(Err(_)) | None => break,
                    _ => {}
                }
            }
        }
    }

    Ok(())
}

fn launch_editor(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    path: &Path,
) -> Result<()> {
    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    )?;
    terminal.show_cursor()?;

    let editor = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| "nvim".to_string());

    let mut parts = editor.split_whitespace();
    let bin = parts.next().unwrap_or("nvim");
    let args: Vec<&str> = parts.collect();

    let status = Command::new(bin)
        .args(&args)
        .arg(path)
        .status()
        .with_context(|| format!("Failed to launch editor '{editor}'"))?;

    enable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        EnterAlternateScreen,
        EnableMouseCapture
    )?;
    terminal.clear()?;

    if !status.success() {
        anyhow::bail!("Editor exited with status {status}");
    }
    Ok(())
}
