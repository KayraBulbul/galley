//! Child-process plumbing shared by every harness backend.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::io::BufReader;
use tokio::process::{Child, ChildStderr, ChildStdout, Command};
use tokio::sync::mpsc::UnboundedSender;

use super::{MAX_HARNESS_STDERR_LINE, MAX_HARNESS_STDOUT_LINE, read_capped_line};
use crate::preview::{process_group_alive, signal_process_group};

const DROP_KILL_GRACE: Duration = Duration::from_millis(80);
const STDERR_TAIL_LINES: usize = 20;

/// A child leading its own process group. Dropping it terminates the whole group.
pub struct ProcessGroup {
    pub child: Child,
    pgid: Option<u32>,
}

impl ProcessGroup {
    /// Spawn `cmd` in `cwd` as a new group leader with all three standard streams piped.
    pub fn spawn(cmd: &mut Command, cwd: &Path) -> std::io::Result<Self> {
        cmd.current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        #[cfg(unix)]
        cmd.process_group(0);

        let child = cmd.spawn()?;
        let pgid = child.id();
        Ok(Self { child, pgid })
    }

    /// SIGTERM the group, then SIGKILL whatever is still alive after `grace`.
    pub async fn kill(&mut self, grace: Duration) {
        let pgid = self.terminate();
        if pgid.is_some() {
            tokio::time::sleep(grace).await;
        }
        self.force_kill(pgid);
    }

    /// Returns the signalled group, or `None` if an earlier call already dealt with it.
    fn terminate(&mut self) -> Option<u32> {
        let _ = self.child.try_wait();
        let pgid = self.pgid.take()?;
        signal_process_group(pgid, false);
        Some(pgid)
    }

    fn force_kill(&mut self, pgid: Option<u32>) {
        if let Some(pgid) = pgid
            && process_group_alive(pgid)
        {
            signal_process_group(pgid, true);
        }
        let _ = self.child.start_kill();
        let _ = self.child.try_wait();
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        let pgid = self.terminate();
        if pgid.is_some() {
            std::thread::sleep(DROP_KILL_GRACE);
        }
        self.force_kill(pgid);
    }
}

/// One item read from a child's NDJSON stdout. Lines that are not valid JSON are skipped.
pub enum StreamMsg {
    Event(Value),
    Eof,
    Err(String),
}

/// Forward stdout events tagged with `source`, so readers of a replaced child can be told apart.
pub fn spawn_stdout_reader(
    stdout: ChildStdout,
    source: u64,
    tx: UnboundedSender<(u64, StreamMsg)>,
) {
    tokio::spawn(async move {
        let mut reader = BufReader::new(stdout);
        let mut buf = Vec::with_capacity(4096);
        loop {
            buf.clear();
            let msg = match read_capped_line(&mut reader, &mut buf, MAX_HARNESS_STDOUT_LINE).await {
                Ok(0) => StreamMsg::Eof,
                Ok(_) => match serde_json::from_str(String::from_utf8_lossy(&buf).trim()) {
                    Ok(event) => StreamMsg::Event(event),
                    Err(_) => continue,
                },
                Err(err) => StreamMsg::Err(err.to_string()),
            };
            let finished = !matches!(msg, StreamMsg::Event(_));
            if tx.send((source, msg)).is_err() || finished {
                break;
            }
        }
    });
}

/// Forward stderr lines tagged with `source`, without their line endings.
pub fn spawn_stderr_reader(stderr: ChildStderr, source: u64, tx: UnboundedSender<(u64, String)>) {
    tokio::spawn(async move {
        let mut reader = BufReader::new(stderr);
        let mut buf = Vec::with_capacity(512);
        while let Ok(1..) = read_capped_line(&mut reader, &mut buf, MAX_HARNESS_STDERR_LINE).await {
            let line = String::from_utf8_lossy(&buf);
            let _ = tx.send((source, line.trim_end_matches(['\r', '\n']).to_string()));
            buf.clear();
        }
    });
}

/// Append to the bounded stderr tail that is quoted when a child dies.
pub fn push_stderr_line(stderr_tail: &mut Vec<String>, line: String) {
    if stderr_tail.len() >= STDERR_TAIL_LINES {
        stderr_tail.remove(0);
    }
    stderr_tail.push(line);
}
