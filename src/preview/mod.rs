use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use anyhow::{Context, Result};
use regex::Regex;
use tokio::io::{AsyncRead, AsyncReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;

use crate::config::PreviewConfig;

/// Strip CSI (including colon-separated SGR & private params) and OSC escape sequences.
static ANSI_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\x1b(?:\[[0-9:;<=>?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\))")
        .expect("valid ANSI/OSC regex")
});

/// Loopback / bind-address URLs (localhost, 127.0.0.1, 0.0.0.0, [::1], [::]) with clean port boundary.
static LOOPBACK_PORT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"https?://(?:localhost|127\.0\.0\.1|0\.0\.0\.0|\[::1\]|\[::\]):(\d{1,5})(?:$|[/?#\s,)\]])")
        .expect("valid loopback port regex")
});

const MAX_LINE_BYTES: usize = 8192;

#[derive(Debug, Clone)]
pub enum PreviewEvent {
    Log(u64, String),
    PortDetected(u64, u16),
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
    /// Retained while any group member is alive so surviving grandchildren are still killed.
    pgid: Option<u32>,
    /// Process groups currently in their SIGTERM grace window; pruned as soon as each drain finishes.
    draining_pgids: Arc<Mutex<Vec<u32>>>,
    pub generation: u64,
    pub status: PreviewStatus,
    pub logs: Vec<String>,
}

impl PreviewServer {
    pub fn new() -> Self {
        Self {
            child: None,
            pgid: None,
            draining_pgids: Arc::new(Mutex::new(Vec::new())),
            generation: 0,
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
        self.generation = self.generation.wrapping_add(1);
        let gen_id = self.generation;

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

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => {
                self.status = PreviewStatus::Failed(err.to_string());
                return Err(err).with_context(|| {
                    format!("Failed to launch preview command '{}'", cfg.command)
                });
            }
        };

        self.status = PreviewStatus::Starting;
        self.pgid = child.id();
        let port_found = Arc::new(AtomicBool::new(false));

        if let Some(stdout) = child.stdout.take() {
            spawn_chunked_reader(
                stdout,
                gen_id,
                tx.clone(),
                port_regex.clone(),
                Arc::clone(&port_found),
            );
        }

        if let Some(stderr) = child.stderr.take() {
            spawn_chunked_reader(stderr, gen_id, tx, port_regex, port_found);
        }

        self.child = Some(child);
        self.push_log(format!("$ {} (cwd: {})", cfg.command, cwd.display()));
        Ok(())
    }

    /// Poll child exit without blocking. Prunes `pgid` once the entire process group is empty.
    pub fn poll_exit(&mut self) -> Option<Option<i32>> {
        let child = self.child.as_mut()?;
        match child.try_wait() {
            Ok(Some(status)) => {
                let code = status.code();
                self.child = None;
                if let Some(pgid) = self.pgid
                    && !process_group_alive(pgid)
                {
                    self.pgid = None;
                }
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
        self.generation = self.generation.wrapping_add(1);
        let pgid = self.pgid.take();
        let child = self.child.take();

        if let Some(pgid) = pgid {
            signal_process_group(pgid, false);
            if let Ok(mut guard) = self.draining_pgids.lock() {
                guard.push(pgid);
            }
            let draining = Arc::clone(&self.draining_pgids);
            tokio::spawn(async move {
                if let Some(mut c) = child {
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_millis(600),
                        c.wait(),
                    )
                    .await;
                    let _ = c.kill().await;
                } else {
                    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
                }
                if process_group_alive(pgid) {
                    signal_process_group(pgid, true);
                }
                // Prune PGID once drained so a recycled PGID is never signalled later on quit!
                if let Ok(mut guard) = draining.lock() {
                    guard.retain(|&p| p != pgid);
                }
            });
        } else if let Some(mut child) = child {
            let _ = child.start_kill();
        }
        self.status = PreviewStatus::Stopped;
    }

    /// Synchronous cleanup safe to invoke from Drop / shutdown paths (always escalates to SIGKILL for any surviving group member).
    pub fn stop_sync(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        let mut pgids = self
            .draining_pgids
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default();
        if let Some(pgid) = self.pgid.take() {
            pgids.push(pgid);
        }

        for &pgid in &pgids {
            signal_process_group(pgid, false);
        }
        if !pgids.is_empty() {
            std::thread::sleep(std::time::Duration::from_millis(150));
            for &pgid in &pgids {
                if process_group_alive(pgid) {
                    signal_process_group(pgid, true);
                }
            }
        }
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
            let _ = child.try_wait();
        }
        self.status = PreviewStatus::Stopped;
    }
}

impl Drop for PreviewServer {
    fn drop(&mut self) {
        self.stop_sync();
    }
}

/// Drain a child pipe splitting on BOTH `\n` and `\r`, capping line length at `MAX_LINE_BYTES`,
/// and decoding UTF-8 lossily so progress bars, huge blobs, and invalid bytes never stall or OOM.
fn spawn_chunked_reader<R: AsyncRead + Unpin + Send + 'static>(
    stream: R,
    gen_id: u64,
    tx: mpsc::UnboundedSender<PreviewEvent>,
    port_regex: Option<Regex>,
    port_found: Arc<AtomicBool>,
) {
    tokio::spawn(async move {
        let mut reader = BufReader::new(stream);
        let mut read_buf = [0u8; 4096];
        let mut line_buf: Vec<u8> = Vec::with_capacity(512);
        let mut truncated = false;

        let flush = |line_buf: &mut Vec<u8>, truncated: &mut bool| {
            if line_buf.is_empty() {
                *truncated = false;
                return;
            }
            let raw = String::from_utf8_lossy(line_buf);
            let mut clean = sanitize_log_line(&raw);
            if *truncated {
                clean.push_str(" …[truncated]");
            }
            if !port_found.load(Ordering::Relaxed)
                && let Some(port) = extract_port(&clean, port_regex.as_ref())
                && !port_found.swap(true, Ordering::SeqCst)
            {
                let _ = tx.send(PreviewEvent::PortDetected(gen_id, port));
            }
            if !clean.is_empty() {
                let _ = tx.send(PreviewEvent::Log(gen_id, clean));
            }
            line_buf.clear();
            *truncated = false;
        };

        loop {
            match reader.read(&mut read_buf).await {
                Ok(0) | Err(_) => {
                    flush(&mut line_buf, &mut truncated);
                    break;
                }
                Ok(n) => {
                    for &byte in &read_buf[..n] {
                        if byte == b'\n' || byte == b'\r' {
                            flush(&mut line_buf, &mut truncated);
                        } else if line_buf.len() < MAX_LINE_BYTES {
                            line_buf.push(byte);
                        } else {
                            truncated = true;
                        }
                    }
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

pub fn process_group_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // SAFETY: `killpg(pgid, 0)` only checks if any process remains in the group without sending a signal.
        unsafe { libc::killpg(pid as libc::pid_t, 0) == 0 }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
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

    std::thread::spawn(move || {
        let _ = child.wait();
    });

    Ok(())
}

pub fn sanitize_log_line(input: &str) -> String {
    let stripped = ANSI_RE.replace_all(input, "");
    stripped
        .chars()
        .filter(|&c| !c.is_control() || c == '\t')
        .collect::<String>()
        .replace('\t', "    ")
}

pub fn extract_port(line: &str, custom_regex: Option<&Regex>) -> Option<u16> {
    if let Some(re) = custom_regex {
        for caps in re.captures_iter(line) {
            for idx in 1..caps.len() {
                if let Some(m) = caps.get(idx)
                    && let Ok(port) = m.as_str().parse::<u16>()
                    && port > 0
                {
                    return Some(port);
                }
            }
        }
        return None;
    }

    for caps in LOOPBACK_PORT_RE.captures_iter(line) {
        if let Some(m) = caps.get(1)
            && let Ok(port) = m.as_str().parse::<u16>()
            && port > 0
        {
            return Some(port);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_ansi_osc_and_colon_sgr_and_detects_loopback_ports() {
        let vite_line =
            "  \x1b[32m➜\x1b[0m  \x1b[1mLocal\x1b[0m:   \x1b[38:5:208mhttp://localhost:5173/\x1b[0m";
        let clean = sanitize_log_line(vite_line);
        assert_eq!(extract_port(&clean, None), Some(5173));

        let osc_line = "\x1b]8;;http://localhost:4321/\x1b\\http://localhost:4321/\x1b]8;;\x1b\\";
        assert_eq!(extract_port(&sanitize_log_line(osc_line), None), Some(4321));
    }

    #[test]
    fn ignores_non_loopback_port_0_and_overflow_ports() {
        assert_eq!(extract_port("see http://example.com:8080/", None), None);
        assert_eq!(extract_port("http://localhost:0/", None), None);
        assert_eq!(extract_port("http://localhost:123456/", None), None);
        assert_eq!(
            extract_port("Proxy http://proxy.corp:3128 Local: http://localhost:5173/", None),
            Some(5173)
        );
        assert_eq!(
            extract_port("http://localhost:99999 http://[::]:4321/", None),
            Some(4321)
        );
    }

    #[test]
    fn custom_regex_supports_multiple_alternation_groups() {
        let re = Regex::new(r"(?:port (\d+))|(?:localhost:(\d+))").unwrap();
        assert_eq!(extract_port("listening on localhost:3000", Some(&re)), Some(3000));
        assert_eq!(extract_port("port 0 port 8080", Some(&re)), Some(8080));
    }
}
