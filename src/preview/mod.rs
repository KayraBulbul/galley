use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

use anyhow::{Context, Result};
use regex::Regex;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;

use crate::config::PreviewConfig;

static ANSI_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1b\[[0-9;?]*[A-Za-z]").expect("valid ANSI regex"));

static DEFAULT_PORT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"https?://(?:localhost|127\.0\.0\.1|0\.0\.0\.0|\[::1\]|[a-zA-Z0-9.-]+):(\d{2,5})")
        .expect("valid default port regex")
});

#[derive(Debug, Clone)]
pub enum PreviewEvent {
    Log(String),
    PortDetected(u16),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviewStatus {
    Stopped,
    Starting,
    Running { port: u16 },
    Failed(String),
}

pub struct PreviewServer {
    child: Option<Child>,
    pid: Option<u32>,
    pub status: PreviewStatus,
    pub logs: Vec<String>,
}

impl PreviewServer {
    pub fn new() -> Self {
        Self {
            child: None,
            pid: None,
            status: PreviewStatus::Stopped,
            logs: Vec::new(),
        }
    }

    pub fn is_active(&self) -> bool {
        matches!(
            self.status,
            PreviewStatus::Starting | PreviewStatus::Running { .. }
        )
    }

    pub fn active_port(&self, fallback: u16) -> u16 {
        match self.status {
            PreviewStatus::Running { port } => port,
            _ => fallback,
        }
    }

    pub fn push_log(&mut self, line: String) {
        const MAX_LOGS: usize = 400;
        if self.logs.len() >= MAX_LOGS {
            self.logs.drain(0..self.logs.len() - MAX_LOGS + 1);
        }
        self.logs.push(line);
    }

    pub fn start(
        &mut self,
        cwd: PathBuf,
        cfg: &PreviewConfig,
        tx: mpsc::UnboundedSender<PreviewEvent>,
    ) -> Result<()> {
        self.stop();
        self.logs.clear();
        self.status = PreviewStatus::Starting;

        let port_regex = match &cfg.port_regex {
            Some(custom) => Some(Regex::new(custom).context("Invalid preview.port_regex")?),
            None => None,
        };

        let mut cmd = build_shell_command(&cfg.command);
        cmd.current_dir(&cwd)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(Stdio::null())
            .kill_on_drop(true);

        #[cfg(unix)]
        cmd.process_group(0);

        let mut child = cmd
            .spawn()
            .with_context(|| format!("Failed to launch preview command '{}'", cfg.command))?;

        self.pid = child.id();
        let port_found = Arc::new(AtomicBool::new(false));

        if let Some(stdout) = child.stdout.take() {
            spawn_lossy_reader(stdout, tx.clone(), port_regex.clone(), Arc::clone(&port_found));
        }

        if let Some(stderr) = child.stderr.take() {
            spawn_lossy_reader(stderr, tx, port_regex, port_found);
        }

        self.child = Some(child);
        self.push_log(format!("$ {} (cwd: {})", cfg.command, cwd.display()));
        Ok(())
    }

    /// Poll child exit without blocking.
    pub fn poll_exit(&mut self) -> Option<Option<i32>> {
        let child = self.child.as_mut()?;
        match child.try_wait() {
            Ok(Some(status)) => {
                let code = status.code();
                self.child = None;
                self.pid = None;
                self.status = if status.success() {
                    PreviewStatus::Stopped
                } else {
                    PreviewStatus::Failed(format!("Exited with code {:?}", code))
                };
                Some(code)
            }
            _ => None,
        }
    }

    pub fn stop(&mut self) {
        // Check first if child already exited so we never signal a reused PID
        if let Some(child) = self.child.as_mut()
            && let Ok(Some(_)) = child.try_wait()
        {
            self.child = None;
            self.pid = None;
            self.status = PreviewStatus::Stopped;
            return;
        }

        if let Some(pid) = self.pid.take() {
            signal_process_group(pid, false);
            if let Some(mut child) = self.child.take() {
                // Escalate to SIGKILL after a brief grace window in a background task if still alive
                tokio::spawn(async move {
                    if tokio::time::timeout(
                        std::time::Duration::from_millis(700),
                        child.wait(),
                    )
                    .await
                    .is_err()
                    {
                        signal_process_group(pid, true);
                        let _ = child.kill().await;
                    }
                });
            }
        } else if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
        }
        self.status = PreviewStatus::Stopped;
    }

    /// Synchronous cleanup safe to invoke from Drop / shutdown paths.
    pub fn stop_sync(&mut self) {
        if let Some(child) = self.child.as_mut()
            && let Ok(Some(_)) = child.try_wait()
        {
            self.child = None;
            self.pid = None;
            self.status = PreviewStatus::Stopped;
            return;
        }
        if let Some(pid) = self.pid.take() {
            signal_process_group(pid, false);
            std::thread::sleep(std::time::Duration::from_millis(120));
            if let Some(child) = self.child.as_mut()
                && !matches!(child.try_wait(), Ok(Some(_)))
            {
                signal_process_group(pid, true);
                let _ = child.start_kill();
            }
        }
        self.child = None;
        self.status = PreviewStatus::Stopped;
    }
}

impl Drop for PreviewServer {
    fn drop(&mut self) {
        self.stop_sync();
    }
}

/// Drain a child pipe using `read_until(b'\n')` + UTF-8 lossy decoding so invalid bytes never stall the pipe.
fn spawn_lossy_reader<R: AsyncRead + Unpin + Send + 'static>(
    stream: R,
    tx: mpsc::UnboundedSender<PreviewEvent>,
    port_regex: Option<Regex>,
    port_found: Arc<AtomicBool>,
) {
    tokio::spawn(async move {
        let mut reader = BufReader::new(stream);
        let mut buf = Vec::with_capacity(512);
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let raw = String::from_utf8_lossy(&buf);
                    let trimmed = raw.trim_end_matches(['\r', '\n']);
                    let clean = strip_ansi(trimmed);
                    if !port_found.load(Ordering::Relaxed)
                        && let Some(port) = extract_port(&clean, port_regex.as_ref())
                        && !port_found.swap(true, Ordering::SeqCst)
                    {
                        let _ = tx.send(PreviewEvent::PortDetected(port));
                    }
                    let _ = tx.send(PreviewEvent::Log(clean));
                }
            }
        }
    });
}

fn build_shell_command(command: &str) -> Command {
    #[cfg(unix)]
    {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(command);
        cmd
    }
    #[cfg(windows)]
    {
        let mut cmd = Command::new("cmd");
        cmd.arg("/C").arg(command);
        cmd
    }
}

pub fn signal_process_group(pid: u32, force_kill: bool) {
    #[cfg(unix)]
    {
        let sig = if force_kill {
            libc::SIGKILL
        } else {
            libc::SIGTERM
        };
        // SAFETY: `killpg` sends a POSIX signal to the process group we explicitly created via `process_group(0)`.
        unsafe {
            libc::killpg(pid as libc::pid_t, sig);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (pid, force_kill);
    }
}

pub fn open_in_browser(url: &str) -> Result<()> {
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = std::process::Command::new("open");
        c.arg(url);
        c
    };

    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = std::process::Command::new("cmd");
        c.args(["/C", "start", "", url]);
        c
    };

    #[cfg(all(unix, not(target_os = "macos")))]
    let mut cmd = {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(url);
        c
    };

    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("Failed to open browser for {url}"))?;

    // Reap the launcher process on a background thread so we never accumulate zombies.
    std::thread::spawn(move || {
        let _ = child.wait();
    });

    Ok(())
}

pub fn strip_ansi(input: &str) -> String {
    ANSI_RE.replace_all(input, "").to_string()
}

pub fn extract_port(line: &str, custom_regex: Option<&Regex>) -> Option<u16> {
    let re = custom_regex.unwrap_or(&DEFAULT_PORT_RE);
    re.captures(line)
        .and_then(|caps| caps.get(1))
        .and_then(|m| m.as_str().parse::<u16>().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_ansi_and_detects_vite_port() {
        let vite_line =
            "  \x1b[32m➜\x1b[0m  \x1b[1mLocal\x1b[0m:   \x1b[36mhttp://localhost:5173/\x1b[0m";
        let clean = strip_ansi(vite_line);
        assert_eq!(extract_port(&clean, None), Some(5173));
    }

    #[test]
    fn detects_ipv4_ipv6_and_wildcard_hosts() {
        assert_eq!(
            extract_port("Listening on http://127.0.0.1:4321/", None),
            Some(4321)
        );
        assert_eq!(extract_port("Ready at http://[::1]:3000", None), Some(3000));
        assert_eq!(
            extract_port("Server running at http://0.0.0.0:1313/", None),
            Some(1313)
        );
    }
}
