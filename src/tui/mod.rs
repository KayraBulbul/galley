pub mod app;
pub mod editor;
pub mod form;
pub mod markdown;
pub mod ui;

use std::io;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result};
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    EventStream, KeyEventKind,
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

fn restore_terminal_raw() {
    let _ = disable_raw_mode();
    let mut out = io::stdout();
    let _ = execute!(
        out,
        LeaveAlternateScreen,
        DisableMouseCapture,
        DisableBracketedPaste
    );
    let _ = execute!(out, crossterm::cursor::Show);
}

/// RAII guard that guarantees terminal restoration on any exit path, including early errors.
struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<io::Stdout>>,
}

impl TerminalGuard {
    fn enter() -> Result<Self> {
        enable_raw_mode().context("Failed to enable raw terminal mode")?;
        let mut stdout = io::stdout();
        if let Err(err) = execute!(
            stdout,
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste
        ) {
            let _ = disable_raw_mode();
            return Err(err.into());
        }
        let backend = CrosstermBackend::new(stdout);
        let mut terminal = match Terminal::new(backend) {
            Ok(t) => t,
            Err(err) => {
                restore_terminal_raw();
                return Err(err.into());
            }
        };
        terminal.clear()?;
        Ok(Self { terminal })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal_raw();
    }
}

/// Scope guard ensuring the TUI is ALWAYS re-entered after `$EDITOR`, even if spawning the editor fails.
struct EditorRestoreGuard;

impl Drop for EditorRestoreGuard {
    fn drop(&mut self) {
        let _ = enable_raw_mode();
        let mut out = io::stdout();
        let _ = execute!(
            out,
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste
        );
    }
}

pub async fn run(project: LoadedProject) -> Result<()> {
    let (preview_tx, mut preview_rx) = mpsc::unbounded_channel();
    let (harness_tx, mut harness_rx) = mpsc::unbounded_channel();
    let mut app = App::new(project, preview_tx, harness_tx)?;

    // Install panic hook so a panic never leaves the user's terminal corrupted
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal_raw();
        prev_hook(info);
    }));

    let mut guard = TerminalGuard::enter()?;
    let result = event_loop(&mut guard.terminal, &mut app, &mut preview_rx, &mut harness_rx).await;

    app.quit();
    drop(guard);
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

    #[cfg(unix)]
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    #[cfg(unix)]
    let mut sighup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;

    loop {
        terminal.draw(|frame| ui::draw(frame, app))?;

        if app.should_quit {
            break;
        }

        // Handle $EDITOR handoff cleanly by suspending TUI, running editor off the async worker, and always reloading
        if let Some(editor_path) = app.pending_editor.take() {
            drop(events);
            let editor_res = launch_editor(terminal, editor_path).await;
            // Always reload posts even if editor returned non-zero (e.g. `:w` then `:cq`)
            app.reload_posts(None);
            match editor_res {
                Ok(()) => app.set_toast("Returned from editor", ToastKind::Success),
                Err(err) => app.set_toast(format!("Editor error: {err}"), ToastKind::Error),
            }
            events = EventStream::new();
            continue;
        }

        #[cfg(unix)]
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                app.quit();
                break;
            }
            _ = sigterm.recv() => {
                app.quit();
                break;
            }
            _ = sighup.recv() => {
                app.quit();
                break;
            }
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
                if !dispatch_crossterm_event(app, maybe_event) {
                    break;
                }
            }
        }

        #[cfg(not(unix))]
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                app.quit();
                break;
            }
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
                if !dispatch_crossterm_event(app, maybe_event) {
                    break;
                }
            }
        }
    }

    Ok(())
}

fn dispatch_crossterm_event(
    app: &mut App,
    maybe_event: Option<Result<Event, io::Error>>,
) -> bool {
    match maybe_event {
        Some(Ok(Event::Key(key))) if key.kind == KeyEventKind::Press => {
            app.handle_key(key);
            true
        }
        Some(Ok(Event::Paste(text))) => {
            app.handle_paste(&text);
            true
        }
        Some(Ok(Event::Mouse(mouse))) => {
            app.handle_mouse(mouse);
            true
        }
        Some(Ok(Event::Resize(_, _))) => true,
        Some(Err(_)) | None => false,
        _ => true,
    }
}

async fn launch_editor(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    path: PathBuf,
) -> Result<()> {
    restore_terminal_raw();
    let _restore = EditorRestoreGuard;

    let editor = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| "nvim".to_string());

    let parts = split_shell_words(&editor);
    let bin = parts
        .first()
        .cloned()
        .unwrap_or_else(|| "nvim".to_string());
    let args: Vec<String> = parts.into_iter().skip(1).collect();

    let status = tokio::task::spawn_blocking(move || {
        Command::new(&bin)
            .args(&args)
            .arg(&path)
            .status()
            .with_context(|| format!("Failed to launch editor '{editor}'"))
    })
    .await
    .context("Editor task panicked")??;

    drop(_restore);
    terminal.clear()?;

    if !status.success() {
        anyhow::bail!("Editor exited with status {status}");
    }
    Ok(())
}

/// Minimal POSIX-style word splitter supporting single and double quotes for `$EDITOR`.
fn split_shell_words(input: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;

    for ch in input.chars() {
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            c if c.is_whitespace() && !in_single && !in_double => {
                if !cur.is_empty() {
                    words.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_quoted_editor_paths() {
        assert_eq!(
            split_shell_words("\"/Applications/Visual Studio Code.app/bin/code\" --wait"),
            vec![
                "/Applications/Visual Studio Code.app/bin/code",
                "--wait"
            ]
        );
        assert_eq!(split_shell_words("nvim -u NONE"), vec!["nvim", "-u", "NONE"]);
    }
}
