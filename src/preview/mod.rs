use std::path::PathBuf;
use std::process::Stdio;
use std::sync::LazyLock;

use anyhow::{Context, Result};
use regex::Regex;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;

use crate::config::PreviewConfig;

static ANSI_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1b\[[0-9;?]*[A-Za-z]").expect("valid ANSI regex"));

static DEFAULT_PORT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"https?://(?:localhost|127\.0\.0\.1|\[::1\]):(\d{2,5})")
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

        let pid = child.id();
        self.pid = pid;

        if let Some(stdout) = child.stdout.take() {
            let tx_out = tx.clone();
            let re_out = port_regex.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::new(stdout).lines();
                let mut detected = false;
                while let Ok(Some(raw_line)) = reader.next_line().await {
                    let clean = strip_ansi(&raw_line);
                    if !detected
                        && let Some(port) = extract_port(&clean, re_out.as_ref())
                    {
                        detected = true;
                        let _ = tx_out.send(PreviewEvent::PortDetected(port));
                    }
                    let _ = tx_out.send(PreviewEvent::Log(clean));
                }
            });
        }

        if let Some(stderr) = child.stderr.take() {
            let tx_err = tx.clone();
            let re_err = port_regex;
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr).lines();
                let mut detected = false;
                while let Ok(Some(raw_line)) = reader.next_line().await {
                    let clean = strip_ansi(&raw_line);
                    if !detected
                        && let Some(port) = extract_port(&clean, re_err.as_ref())
                    {
                        detected = true;
                        let _ = tx_err.send(PreviewEvent::PortDetected(port));
                    }
                    let _ = tx_err.send(PreviewEvent::Log(clean));
                }
            });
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
        if let Some(pid) = self.pid.take() {
            terminate_process_group(pid);
        }
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
        }
        self.status = PreviewStatus::Stopped;
    }
}

impl Drop for PreviewServer {
    fn drop(&mut self) {
        self.stop();
    }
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

fn terminate_process_group(pid: u32) {
    #[cfg(unix)]
    {
        // Send SIGTERM to the process group (-pid) so npm/vite child processes exit cleanly.
        let _ = std::process::Command::new("kill")
            .args(["-TERM", &format!("-{pid}")])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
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

    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("Failed to open browser for {url}"))?;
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
        let vite_line = "  \x1b[32m➜\x1b[0m  \x1b[1mLocal\x1b[0m:   \x1b[36mhttp://localhost:5173/\x1b[0m";
        let clean = strip_ansi(vite_line);
        assert_eq!(extract_port(&clean, None), Some(5173));
    }

    #[test]
    fn detects_ipv4_and_ipv6_ports() {
        assert_eq!(extract_port("Listening on http://127.0.0.1:4321/", None), Some(4321));
        assert_eq!(extract_port("Ready at http://[::1]:3000", None), Some(3000));
    }
}
