//! Shared actor for backends that run one CLI process per turn and stream NDJSON events.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::Value;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::time::timeout;

use super::process::{
    ProcessGroup, StreamMsg, push_stderr_line, spawn_stderr_reader, spawn_stdout_reader,
};
use super::{EventSender, HarnessCommand, HarnessStatus, PostContext, build_contextual_prompt};
use crate::config::{ResolvedProvider, is_command_on_path};

const WATCHDOG_INTERVAL: Duration = Duration::from_millis(250);
/// How long buffered stdout may keep draining towards EOF after the leader process exited.
const POST_EXIT_DRAIN: Duration = Duration::from_millis(1500);
const GRACEFUL_EXIT_WAIT: Duration = Duration::from_millis(300);
const KILL_GRACE: Duration = Duration::from_millis(120);

/// Everything specific to one CLI. The implementing type holds the parser state of a single turn.
pub trait CliTurn: Default + Send + Sync {
    /// Short name used in messages, e.g. "Claude".
    const LABEL: &str;
    /// Name of the product to install.
    const PRODUCT: &str;
    /// Dash in the spawn-failure message, which the providers punctuate differently.
    const SPAWN_ERROR_DASH: char;
    /// How to sign in; completed with ", then press F5 to reconnect."
    const SIGN_IN_STEP: &str;
    /// Lowercase fragments that identify an authentication failure.
    const AUTH_ERROR_MARKERS: &[&str];

    /// Append this CLI's arguments, resuming `session_id` when given.
    fn add_args(cmd: &mut Command, provider: &ResolvedProvider, session_id: Option<&str>);

    /// Handle one stdout event. Returns `true` once the turn's terminal event has been handled.
    fn handle_event(
        &mut self,
        event: &Value,
        session_id: &mut Option<String>,
        events: &EventSender,
    ) -> bool;

    /// Error reported on stdout by a turn that ended without a terminal event.
    fn into_last_error(self) -> Option<String> {
        None
    }

    /// The `AuthRequired` status for `message`, if it describes an authentication failure.
    fn auth_required(message: &str) -> Option<HarnessStatus> {
        let lower = message.to_lowercase();
        Self::AUTH_ERROR_MARKERS
            .iter()
            .any(|marker| lower.contains(marker))
            .then(|| {
                HarnessStatus::AuthRequired(format!(
                    "{message}\n{}, then press F5 to reconnect.",
                    Self::SIGN_IN_STEP
                ))
            })
    }

    /// Report why a completed turn failed and leave the matching status behind.
    fn report_failure(message: String, events: &EventSender) {
        if let Some(status) = Self::auth_required(&message) {
            events.status(status);
        } else {
            events.error(message);
            events.ready();
        }
    }
}

struct RunningTurn<T> {
    id: u64,
    process: ProcessGroup,
    parser: T,
    /// Set once the leader process has exited; lets buffered stdout drain until EOF before timing out.
    exited_at: Option<(Instant, Option<i32>)>,
}

struct CliActor<T> {
    cwd: PathBuf,
    provider: ResolvedProvider,
    events: EventSender,
    out_tx: UnboundedSender<(u64, StreamMsg)>,
    err_tx: UnboundedSender<(u64, String)>,

    session_id: Option<String>,
    active_path: Option<PathBuf>,
    running: Option<RunningTurn<T>>,
    next_turn_id: u64,
    stderr_tail: Vec<String>,
}

pub async fn run_cli_actor<T: CliTurn>(
    cwd: PathBuf,
    provider: ResolvedProvider,
    mut cmd_rx: UnboundedReceiver<HarnessCommand>,
    events: EventSender,
) {
    let (out_tx, mut out_rx) = mpsc::unbounded_channel();
    let (err_tx, mut err_rx) = mpsc::unbounded_channel();
    let mut actor = CliActor::<T> {
        cwd,
        provider,
        events,
        out_tx,
        err_tx,
        session_id: None,
        active_path: None,
        running: None,
        next_turn_id: 1,
        stderr_tail: Vec::new(),
    };
    let mut watchdog = tokio::time::interval(WATCHDOG_INTERVAL);

    loop {
        tokio::select! {
            _ = watchdog.tick() => actor.check_exited(&mut out_rx, &mut err_rx).await,
            Some((id, line)) = err_rx.recv() => {
                if actor.running.as_ref().is_some_and(|turn| turn.id == id) {
                    push_stderr_line(&mut actor.stderr_tail, line);
                }
            }
            maybe_cmd = cmd_rx.recv() => match maybe_cmd {
                None | Some(HarnessCommand::Shutdown) => break,
                Some(cmd) => actor.handle_command(cmd).await,
            },
            Some((id, msg)) = out_rx.recv() => actor.handle_stdout(id, msg, &mut err_rx).await,
        }
    }
    actor.stop_turn().await;
}

impl<T: CliTurn> CliActor<T> {
    /// Kill the running turn, if any. Returns whether there was one.
    async fn stop_turn(&mut self) -> bool {
        let Some(mut turn) = self.running.take() else {
            return false;
        };
        turn.process.kill(KILL_GRACE).await;
        true
    }

    async fn handle_command(&mut self, cmd: HarnessCommand) {
        match cmd {
            HarnessCommand::Connect => {
                self.stop_turn().await;
                if is_command_on_path(&self.provider.command) {
                    self.events.ready();
                } else {
                    self.events.status(HarnessStatus::Error(format!(
                        "{} CLI '{}' not found on PATH. Install {} or switch providers with Ctrl+P.",
                        T::LABEL,
                        self.provider.command,
                        T::PRODUCT
                    )));
                }
            }
            HarnessCommand::ResetSession => {
                if self.stop_turn().await {
                    self.events.turn_complete(None);
                }
                self.session_id = None;
                self.active_path = None;
                self.events.ready();
            }
            HarnessCommand::Cancel => {
                if self.stop_turn().await {
                    self.events.turn_complete(Some("cancelled".to_string()));
                    self.events.ready();
                }
            }
            // Read when the next turn is spawned; a running turn keeps the flags it started with.
            HarnessCommand::SetAutoApprove(enabled) => self.provider.auto_approve = enabled,
            HarnessCommand::SendPrompt { text, context } => self.start_turn(text, context).await,
            // Permissions are fixed by CLI flags, and the actor loop itself handles `Shutdown`.
            HarnessCommand::RespondPermission { .. } | HarnessCommand::Shutdown => {}
        }
    }

    async fn start_turn(&mut self, text: String, context: PostContext) {
        if self.running.is_some() {
            self.events.error(format!(
                "A {} turn is already running. Wait for completion or press Ctrl+X to stop.",
                T::LABEL
            ));
            return;
        }

        if self.active_path.as_ref() != Some(&context.path) {
            self.session_id = None;
            self.active_path = Some(context.path.clone());
        }
        let prompt = if self.session_id.is_none() {
            build_contextual_prompt(&text, &context)
        } else {
            text
        };

        self.stderr_tail.clear();
        let turn_id = self.next_turn_id;
        self.next_turn_id += 1;

        self.events.status(HarnessStatus::Thinking);
        match self.spawn_turn(turn_id, &prompt).await {
            Ok(turn) => self.running = Some(turn),
            Err(err) => {
                self.events.error(err.to_string());
                self.events.turn_complete(None);
                self.events.status(HarnessStatus::Error(err.to_string()));
            }
        }
    }

    async fn spawn_turn(&self, id: u64, prompt: &str) -> Result<RunningTurn<T>> {
        let mut cmd = Command::new(&self.provider.command);
        cmd.args(&self.provider.args);
        T::add_args(&mut cmd, &self.provider, self.session_id.as_deref());
        let mut process = ProcessGroup::spawn(&mut cmd, &self.cwd).with_context(|| {
            format!(
                "Failed to spawn {} CLI '{}' {} is {} installed and on PATH?",
                T::LABEL,
                self.provider.command,
                T::SPAWN_ERROR_DASH,
                T::PRODUCT
            )
        })?;

        if let Some(mut stdin) = process.child.stdin.take() {
            if let Err(err) = stdin.write_all(prompt.as_bytes()).await {
                process.kill(KILL_GRACE).await;
                return Err(err)
                    .with_context(|| format!("Failed to write prompt to {} stdin", T::LABEL));
            }
            stdin.shutdown().await.ok();
        }

        let Some(stdout) = process.child.stdout.take() else {
            process.kill(KILL_GRACE).await;
            anyhow::bail!("{} child missing stdout", T::LABEL);
        };
        spawn_stdout_reader(stdout, id, self.out_tx.clone());
        if let Some(stderr) = process.child.stderr.take() {
            spawn_stderr_reader(stderr, id, self.err_tx.clone());
        }

        Ok(RunningTurn {
            id,
            process,
            parser: T::default(),
            exited_at: None,
        })
    }

    async fn handle_stdout(
        &mut self,
        turn_id: u64,
        msg: StreamMsg,
        err_rx: &mut UnboundedReceiver<(u64, String)>,
    ) {
        let Some(turn) = self.running.as_mut().filter(|turn| turn.id == turn_id) else {
            return;
        };
        match msg {
            StreamMsg::Event(event) => {
                if turn
                    .parser
                    .handle_event(&event, &mut self.session_id, &self.events)
                {
                    // Wait briefly for graceful exit, then clean up process group
                    let _ = timeout(GRACEFUL_EXIT_WAIT, turn.process.child.wait()).await;
                    self.stop_turn().await;
                }
            }
            StreamMsg::Eof => {
                let code = match turn.exited_at {
                    Some((_, code)) => code,
                    None => match timeout(GRACEFUL_EXIT_WAIT, turn.process.child.wait()).await {
                        Ok(Ok(status)) => status.code(),
                        _ => None,
                    },
                };
                self.drain_stderr(turn_id, err_rx);
                self.finish_from_exit(code).await;
            }
            StreamMsg::Err(err) => {
                self.stop_turn().await;
                self.events
                    .error(format!("{} stdout read error: {err}", T::LABEL));
                self.events.turn_complete(None);
                self.events.ready();
            }
        }
    }

    /// Watchdog: finish a turn whose leader exited but whose stdout never reached EOF, because a
    /// stuck grandchild still holds it open.
    async fn check_exited(
        &mut self,
        out_rx: &mut UnboundedReceiver<(u64, StreamMsg)>,
        err_rx: &mut UnboundedReceiver<(u64, String)>,
    ) {
        let Some(turn) = self.running.as_mut() else {
            return;
        };
        if turn.exited_at.is_none()
            && let Ok(Some(status)) = turn.process.child.try_wait()
        {
            turn.exited_at = Some((Instant::now(), status.code()));
        }
        let (turn_id, exited_at) = (turn.id, turn.exited_at);
        let Some((_, code)) = exited_at.filter(|(at, _)| at.elapsed() >= POST_EXIT_DRAIN) else {
            return;
        };

        // Drain any buffered stdout/stderr lines before tearing down a stuck grandchild.
        self.drain_stderr(turn_id, err_rx);
        while let Ok((id, msg)) = out_rx.try_recv() {
            let Some(turn) = self.running.as_mut().filter(|turn| turn.id == id) else {
                continue;
            };
            match msg {
                StreamMsg::Event(event) => {
                    if turn
                        .parser
                        .handle_event(&event, &mut self.session_id, &self.events)
                    {
                        self.stop_turn().await;
                        return;
                    }
                }
                StreamMsg::Eof => break,
                StreamMsg::Err(_) => {}
            }
        }
        self.finish_from_exit(code).await;
    }

    fn drain_stderr(&mut self, turn_id: u64, err_rx: &mut UnboundedReceiver<(u64, String)>) {
        while let Ok((id, line)) = err_rx.try_recv() {
            if id == turn_id {
                push_stderr_line(&mut self.stderr_tail, line);
            }
        }
    }

    /// Finish a turn that ended without a terminal event, judging it by its exit code.
    async fn finish_from_exit(&mut self, code: Option<i32>) {
        let Some(mut turn) = self.running.take() else {
            return;
        };
        turn.process.kill(KILL_GRACE).await;
        self.events.turn_complete(None);

        let last_error = turn.parser.into_last_error();
        if code == Some(0) && last_error.is_none() {
            self.events.ready();
            return;
        }
        let last_stderr = || {
            self.stderr_tail
                .iter()
                .rfind(|line| !line.trim().is_empty())
        };
        let detail = last_error
            .or_else(|| last_stderr().cloned())
            .unwrap_or_else(|| format!("{} exited unexpectedly (code: {code:?})", T::LABEL));
        T::report_failure(detail, &self.events);
    }
}
