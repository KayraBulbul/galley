use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::process::Command;

const GIT_LOCAL_TIMEOUT: Duration = Duration::from_secs(10);
const GIT_NETWORK_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GitFileKind {
    Modified,
    Added,
    Deleted,
    Renamed,
    Untracked,
    Unmerged,
}

impl GitFileKind {
    pub fn badge(self) -> &'static str {
        match self {
            GitFileKind::Modified => "M",
            GitFileKind::Added => "A",
            GitFileKind::Deleted => "D",
            GitFileKind::Renamed => "R",
            GitFileKind::Untracked => "?",
            GitFileKind::Unmerged => "U",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitChangedFile {
    pub path: String,
    pub orig_path: Option<String>,
    pub kind: GitFileKind,
    pub is_content: bool,
    pub is_galley_internal: bool,
    pub selected: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitRepoStatus {
    pub repo_root: PathBuf,
    pub content_rel_prefix: Option<String>,
    pub branch: String,
    pub is_detached: bool,
    pub is_unborn: bool,
    pub upstream: Option<String>,
    pub upstream_remote: Option<String>,
    pub upstream_merge: Option<String>,
    pub default_remote: Option<String>,
    pub ahead: usize,
    pub behind: usize,
    pub files: Vec<GitChangedFile>,
    pub has_unmerged: bool,
    pub in_merge_or_rebase: bool,
}

impl GitRepoStatus {
    /// True when the local branch has commits that can be pushed without making a new commit.
    pub fn can_push_existing_commits(&self) -> bool {
        !self.is_detached
            && !self.is_unborn
            && (self.ahead > 0 || (self.upstream.is_none() && self.default_remote.is_some()))
    }
}

#[derive(Debug, Clone)]
pub enum GitEvent {
    StatusLoaded(Result<GitRepoStatus, String>),
    ActionFinished {
        committed: bool,
        pushed: bool,
        summary: String,
        refreshed: Option<GitRepoStatus>,
        error: Option<String>,
    },
}

/// Inspect the git repository containing `project_root`.
pub async fn load_status(project_root: &Path, content_path: &Path) -> Result<GitRepoStatus> {
    let rev = run_git(
        project_root,
        &["rev-parse", "--show-toplevel", "--git-dir"],
        GIT_LOCAL_TIMEOUT,
    )
    .await
    .map_err(|err| {
        if err.to_string().to_lowercase().contains("not a git repository") {
            anyhow::anyhow!("This site directory is not inside a git repository.")
        } else {
            err
        }
    })?;

    let mut rev_lines = rev.lines().map(str::trim).filter(|l| !l.is_empty());
    let repo_root_str = rev_lines
        .next()
        .context("Failed to determine git repository root")?;
    let git_dir_str = rev_lines.next().unwrap_or(".git");
    let repo_root = PathBuf::from(repo_root_str);
    let git_dir_path = {
        let p = PathBuf::from(git_dir_str);
        if p.is_absolute() {
            p
        } else {
            project_root.join(p)
        }
    };

    let in_merge_or_rebase = git_dir_path.join("MERGE_HEAD").exists()
        || git_dir_path.join("REBASE_HEAD").exists()
        || git_dir_path.join("CHERRY_PICK_HEAD").exists()
        || git_dir_path.join("rebase-merge").exists()
        || git_dir_path.join("rebase-apply").exists();

    let content_rel_prefix = compute_repo_relative_prefix(&repo_root, content_path);

    let raw_bytes = run_git_bytes(
        &repo_root,
        &["status", "--porcelain=v2", "--branch", "-z", "-uall"],
        GIT_LOCAL_TIMEOUT,
    )
    .await?;

    let mut status = parse_porcelain_v2_z(
        &raw_bytes,
        repo_root.clone(),
        content_rel_prefix,
        in_merge_or_rebase,
    );

    if status.upstream.is_some() && !status.is_detached {
        let remote_key = format!("branch.{}.remote", status.branch);
        let merge_key = format!("branch.{}.merge", status.branch);
        if let Ok(rem) = run_git(&repo_root, &["config", "--get", &remote_key], GIT_LOCAL_TIMEOUT).await
        {
            let trimmed = rem.trim();
            if !trimmed.is_empty() {
                status.upstream_remote = Some(trimmed.to_string());
            }
        }
        if let Ok(mrg) = run_git(&repo_root, &["config", "--get", &merge_key], GIT_LOCAL_TIMEOUT).await
        {
            let trimmed = mrg.trim();
            if !trimmed.is_empty() {
                status.upstream_merge = Some(trimmed.to_string());
            }
        }
    }

    if (status.upstream.is_none() || status.upstream_remote.is_none())
        && let Ok(remotes_out) = run_git(&repo_root, &["remote"], GIT_LOCAL_TIMEOUT).await
    {
        let remotes: Vec<&str> = remotes_out
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        status.default_remote = if remotes.contains(&"origin") {
            Some("origin".to_string())
        } else {
            remotes.first().map(|r| (*r).to_string())
        };
    }

    Ok(status)
}

/// Commit only the selected files without clobbering unrelated staged or unstaged changes.
pub async fn commit_files(
    repo_root: &Path,
    all_files: &[GitChangedFile],
    selected_files: &[GitChangedFile],
    message: &str,
) -> Result<String> {
    let trimmed = message.trim();
    if trimmed.is_empty() {
        bail!("Commit message cannot be empty.");
    }
    if selected_files.is_empty() {
        bail!("Select at least one file to commit.");
    }
    if selected_files.iter().any(|f| f.kind == GitFileKind::Unmerged) {
        bail!("Resolve merge conflicts before committing.");
    }

    // Guard against committing unchecked untracked files that share a path with a staged deletion
    // or a rename's original path (`git commit --only` would otherwise commit the untracked file).
    let unchecked_untracked: std::collections::HashSet<&str> = all_files
        .iter()
        .filter(|f| f.kind == GitFileKind::Untracked && !f.selected)
        .map(|f| f.path.as_str())
        .collect();
    for f in selected_files {
        if f.kind == GitFileKind::Deleted && unchecked_untracked.contains(f.path.as_str()) {
            bail!(
                "Cannot commit deletion of '{}' while an unchecked untracked file exists at the same path.",
                f.path
            );
        }
        if f.kind == GitFileKind::Renamed
            && let Some(orig) = f.orig_path.as_deref()
            && unchecked_untracked.contains(orig)
        {
            bail!(
                "Cannot commit rename '{}' while unchecked untracked file '{}' exists at the old path.",
                f.path,
                orig
            );
        }
    }

    let untracked: Vec<&str> = selected_files
        .iter()
        .filter(|f| f.kind == GitFileKind::Untracked)
        .map(|f| f.path.as_str())
        .collect();

    if !untracked.is_empty() {
        let mut args = vec!["add", "-N", "--"];
        args.extend(untracked.iter().copied());
        run_git(repo_root, &args, GIT_LOCAL_TIMEOUT)
            .await
            .context("Failed to mark untracked files for commit")?;
    }

    let mut commit_args: Vec<&str> = vec!["commit", "--only", "-m", trimmed, "--"];
    for f in selected_files {
        commit_args.push(f.path.as_str());
        if let Some(orig) = f.orig_path.as_deref() {
            commit_args.push(orig);
        }
    }

    let commit_res = run_git(repo_root, &commit_args, GIT_LOCAL_TIMEOUT).await;
    if let Err(err) = commit_res {
        // Roll back intent-to-add entries so a failed commit leaves the index untouched.
        if !untracked.is_empty() {
            let mut reset_args = vec!["reset", "-q", "--"];
            reset_args.extend(untracked.iter().copied());
            let _ = run_git(repo_root, &reset_args, GIT_LOCAL_TIMEOUT).await;
        }
        return Err(err);
    }

    let short_sha = run_git(repo_root, &["rev-parse", "--short", "HEAD"], GIT_LOCAL_TIMEOUT)
        .await
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    Ok(short_sha)
}

/// Push the current branch explicitly using `--` and fully-qualified refspecs (never force-pushes).
pub async fn push_branch(status: &GitRepoStatus) -> Result<String> {
    if status.is_detached {
        bail!("Cannot push from a detached HEAD. Check out a branch first.");
    }
    if status.is_unborn {
        bail!("Cannot push before creating an initial commit.");
    }

    let src_ref = format!("refs/heads/{}", status.branch);
    let (args, target_label): (Vec<String>, String) =
        if let (Some(remote), Some(merge_ref)) = (&status.upstream_remote, &status.upstream_merge) {
            let refspec = format!("{src_ref}:{merge_ref}");
            let label = status
                .upstream
                .clone()
                .unwrap_or_else(|| format!("{remote}/{}", merge_ref.trim_start_matches("refs/heads/")));
            (
                vec!["push".into(), "--".into(), remote.clone(), refspec],
                label,
            )
        } else if let Some(remote) = status
            .upstream_remote
            .as_ref()
            .or(status.default_remote.as_ref())
        {
            let refspec = format!("{src_ref}:{src_ref}");
            (
                vec![
                    "push".into(),
                    "-u".into(),
                    "--".into(),
                    remote.clone(),
                    refspec,
                ],
                format!("{remote}/{}", status.branch),
            )
        } else {
            bail!("No git remote configured. Add a remote (such as `origin`) first.");
        };

    let has_custom_ssh = std::env::var_os("GIT_SSH_COMMAND").is_some()
        || std::env::var_os("GIT_SSH").is_some()
        || run_git(
            &status.repo_root,
            &["config", "--get", "core.sshCommand"],
            GIT_LOCAL_TIMEOUT,
        )
        .await
        .is_ok_and(|s| !s.trim().is_empty());

    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    run_git_bytes_opts(
        &status.repo_root,
        &arg_refs,
        GIT_NETWORK_TIMEOUT,
        !has_custom_ssh,
    )
    .await?;
    Ok(target_label)
}

/// Build an editable default commit message from the currently checked files.
pub fn suggest_commit_message(files: &[GitChangedFile], content_rel_prefix: Option<&str>) -> String {
    let checked: Vec<&GitChangedFile> = files.iter().filter(|f| f.selected).collect();
    if checked.is_empty() {
        return String::new();
    }

    if checked.len() == 1 {
        let f = checked[0];
        let label = if f.is_content {
            content_item_label(&f.path, content_rel_prefix)
        } else {
            Path::new(&f.path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&f.path)
                .to_string()
        };
        let verb = match f.kind {
            GitFileKind::Untracked | GitFileKind::Added => {
                if f.is_content {
                    "publish"
                } else {
                    "add"
                }
            }
            GitFileKind::Deleted => "remove",
            GitFileKind::Modified | GitFileKind::Renamed | GitFileKind::Unmerged => "update",
        };
        return format!("{verb}: {label}");
    }

    let all_content = checked.iter().all(|f| f.is_content);
    if all_content {
        format!("publish: update {} posts", checked.len())
    } else {
        format!("update: {} files", checked.len())
    }
}

fn content_item_label(repo_rel_path: &str, content_rel_prefix: Option<&str>) -> String {
    let trimmed = match content_rel_prefix {
        Some(prefix) if !prefix.is_empty() => repo_rel_path
            .strip_prefix(&format!("{prefix}/"))
            .unwrap_or(repo_rel_path),
        _ => repo_rel_path,
    };
    let p = Path::new(trimmed);
    if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
        if stem.eq_ignore_ascii_case("index")
            && let Some(parent_name) = p
                .parent()
                .and_then(|d| d.file_name())
                .and_then(|n| n.to_str())
            && !parent_name.is_empty()
        {
            return parent_name.to_string();
        }
        return stem.to_string();
    }
    trimmed.to_string()
}

fn compute_repo_relative_prefix(repo_root: &Path, content_path: &Path) -> Option<String> {
    let canon_root = std::fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let canon_content =
        std::fs::canonicalize(content_path).unwrap_or_else(|_| content_path.to_path_buf());
    let rel = canon_content.strip_prefix(&canon_root).ok()?;
    let rel_str = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/");
    Some(rel_str)
}

fn is_under_prefix(path: &str, prefix: Option<&str>) -> bool {
    match prefix {
        Some("") => true,
        Some(p) => path == p || path.starts_with(&format!("{p}/")),
        None => false,
    }
}

fn is_galley_internal_path(path: &str) -> bool {
    path == ".galley" || path.starts_with(".galley/") || path.contains("/.galley/")
}

fn parse_porcelain_v2_z(
    bytes: &[u8],
    repo_root: PathBuf,
    content_rel_prefix: Option<String>,
    in_merge_or_rebase: bool,
) -> GitRepoStatus {
    let mut branch = String::from("HEAD");
    let mut is_detached = false;
    let mut is_unborn = false;
    let mut upstream = None;
    let mut ahead = 0usize;
    let mut behind = 0usize;
    let mut files: Vec<GitChangedFile> = Vec::new();
    let mut has_unmerged = false;

    let records: Vec<&[u8]> = bytes.split(|&b| b == 0).collect();
    let mut idx = 0usize;
    while idx < records.len() {
        let rec = records[idx];
        idx += 1;
        if rec.is_empty() {
            continue;
        }
        let line = String::from_utf8_lossy(rec);

        if let Some(rest) = line.strip_prefix("# ") {
            if let Some(oid) = rest.strip_prefix("branch.oid ") {
                if oid == "(initial)" {
                    is_unborn = true;
                }
            } else if let Some(head) = rest.strip_prefix("branch.head ") {
                if head == "(detached)" {
                    is_detached = true;
                }
                branch = head.to_string();
            } else if let Some(up) = rest.strip_prefix("branch.upstream ") {
                upstream = Some(up.to_string());
            } else if let Some(ab) = rest.strip_prefix("branch.ab ") {
                let mut parts = ab.split_whitespace();
                if let Some(a) = parts.next().and_then(|s| s.strip_prefix('+')) {
                    ahead = a.parse().unwrap_or(0);
                }
                if let Some(b) = parts.next().and_then(|s| s.strip_prefix('-')) {
                    behind = b.parse().unwrap_or(0);
                }
            }
            continue;
        }

        if let Some(path) = line.strip_prefix("? ") {
            push_file(
                &mut files,
                path.to_string(),
                None,
                GitFileKind::Untracked,
                content_rel_prefix.as_deref(),
            );
            continue;
        }

        if line.starts_with("1 ") {
            // `1 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <path>` (8 fixed fields before path)
            let parts: Vec<&str> = line.splitn(9, ' ').collect();
            if parts.len() == 9 {
                // Skip uncommittable dirty-only worktree submodules (no staged change and no new
                // submodule commit `SC..`) and `AD` entries (added to index then deleted on disk).
                if (parts[1] == ".M" && parts[2].starts_with('S') && !parts[2].starts_with("SC"))
                    || parts[1] == "AD"
                {
                    continue;
                }
                let kind = classify_xy(parts[1]);
                push_file(
                    &mut files,
                    parts[8].to_string(),
                    None,
                    kind,
                    content_rel_prefix.as_deref(),
                );
            }
            continue;
        }

        if line.starts_with("2 ") {
            // `2 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <X><score> <path>\0<origPath>`
            let parts: Vec<&str> = line.splitn(10, ' ').collect();
            let orig_path = if idx < records.len() && !records[idx].is_empty() {
                let s = String::from_utf8_lossy(records[idx]).into_owned();
                idx += 1;
                Some(s)
            } else {
                None
            };
            if parts.len() == 10 {
                // Copies (`C<score>`) must NOT include `orig_path` when committing, otherwise
                // unchecked modifications to the copy source would be committed too.
                if parts[8].starts_with('C') {
                    push_file(
                        &mut files,
                        parts[9].to_string(),
                        None,
                        GitFileKind::Added,
                        content_rel_prefix.as_deref(),
                    );
                } else {
                    push_file(
                        &mut files,
                        parts[9].to_string(),
                        orig_path,
                        GitFileKind::Renamed,
                        content_rel_prefix.as_deref(),
                    );
                }
            }
            continue;
        }

        if line.starts_with("u ") {
            // `u <XY> <sub> <m1> <m2> <m3> <mW> <h1> <h2> <h3> <path>` (10 fixed fields before path)
            let parts: Vec<&str> = line.splitn(11, ' ').collect();
            if parts.len() == 11 {
                has_unmerged = true;
                push_file(
                    &mut files,
                    parts[10].to_string(),
                    None,
                    GitFileKind::Unmerged,
                    content_rel_prefix.as_deref(),
                );
            }
        }
    }

    // Show content files first so publishing posts is always at the top of the list.
    files.sort_by(|a, b| {
        b.is_content
            .cmp(&a.is_content)
            .then_with(|| a.is_galley_internal.cmp(&b.is_galley_internal))
            .then_with(|| a.path.cmp(&b.path))
    });

    GitRepoStatus {
        repo_root,
        content_rel_prefix,
        branch,
        is_detached,
        is_unborn,
        upstream,
        upstream_remote: None,
        upstream_merge: None,
        default_remote: None,
        ahead,
        behind,
        files,
        has_unmerged,
        in_merge_or_rebase,
    }
}

fn push_file(
    files: &mut Vec<GitChangedFile>,
    path: String,
    orig_path: Option<String>,
    kind: GitFileKind,
    content_rel_prefix: Option<&str>,
) {
    let is_galley_internal = is_galley_internal_path(&path);
    let is_content = !is_galley_internal && is_under_prefix(&path, content_rel_prefix);
    let selected = is_content && kind != GitFileKind::Unmerged;
    files.push(GitChangedFile {
        path,
        orig_path,
        kind,
        is_content,
        is_galley_internal,
        selected,
    });
}

fn classify_xy(xy: &str) -> GitFileKind {
    let bytes = xy.as_bytes();
    let x = bytes.first().copied().unwrap_or(b'.');
    let y = bytes.get(1).copied().unwrap_or(b'.');
    if x == b'D' || y == b'D' {
        GitFileKind::Deleted
    } else if x == b'A' || y == b'A' {
        GitFileKind::Added
    } else if x == b'R' || y == b'R' {
        GitFileKind::Renamed
    } else {
        GitFileKind::Modified
    }
}

async fn run_git(cwd: &Path, args: &[&str], timeout: Duration) -> Result<String> {
    let out = run_git_bytes(cwd, args, timeout).await?;
    Ok(String::from_utf8_lossy(&out).into_owned())
}

async fn run_git_bytes(cwd: &Path, args: &[&str], timeout: Duration) -> Result<Vec<u8>> {
    run_git_bytes_opts(cwd, args, timeout, false).await
}

async fn run_git_bytes_opts(
    cwd: &Path,
    args: &[&str],
    timeout: Duration,
    use_batch_ssh: bool,
) -> Result<Vec<u8>> {
    let mut cmd = Command::new("git");
    cmd.args(args)
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("SSH_ASKPASS_REQUIRE", "never")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    if use_batch_ssh {
        cmd.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes");
    }

    // Run in a new session & process group on Unix so grandchildren (ssh, hooks) cannot
    // open /dev/tty to corrupt the TUI and can all be killed cleanly on timeout.
    #[cfg(unix)]
    unsafe {
        cmd.pre_exec(|| {
            let _ = libc::setsid();
            Ok(())
        });
    }

    let child = cmd
        .spawn()
        .context("Failed to run `git`. Is git installed and on PATH?")?;
    let pgid = child.id();

    let output = match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(res) => res.context("Failed while waiting for git command")?,
        Err(_) => {
            if let Some(pgid) = pgid {
                crate::preview::signal_process_group(pgid, true);
            }
            bail!(
                "`git {}` timed out after {}s",
                args.first().copied().unwrap_or(""),
                timeout.as_secs()
            );
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let detail = if !stderr.trim().is_empty() {
            summarize_git_error(&stderr)
        } else if !stdout.trim().is_empty() {
            summarize_git_error(&stdout)
        } else {
            format!("git exited with status {}", output.status)
        };
        bail!("{detail}");
    }

    Ok(output.stdout)
}

/// Extract a concise, single-line summary from multiline git stderr/stdout (stripping control chars).
pub fn summarize_git_error(raw: &str) -> String {
    let lines: Vec<String> = raw
        .replace('\r', "\n")
        .lines()
        .map(strip_control_and_ansi)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if lines.is_empty() {
        return "git command failed".to_string();
    }

    let prioritized: Vec<&str> = lines
        .iter()
        .map(String::as_str)
        .filter(|l| {
            l.starts_with("fatal:")
                || l.starts_with("error:")
                || l.contains("! [rejected]")
                || l.contains("! [remote rejected]")
                || l.contains("Permission denied")
                || l.contains("Host key verification failed")
        })
        .take(2)
        .collect();

    if !prioritized.is_empty() {
        prioritized.join(" | ")
    } else {
        lines.into_iter().take(2).collect::<Vec<_>>().join(" | ")
    }
}

fn strip_control_and_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                let _ = chars.next();
                for ch in chars.by_ref() {
                    if ('@'..='~').contains(&ch) {
                        break;
                    }
                }
            }
            continue;
        }
        if c == '\t' {
            out.push(' ');
        } else if !c.is_control() {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command as StdCommand;

    fn git_sync(cwd: &Path, args: &[&str]) {
        let out = StdCommand::new("git")
            .args(args)
            .current_dir(cwd)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[tokio::test]
    async fn status_commit_selected_only_and_push_to_bare_remote() {
        let base = std::env::temp_dir().join(format!(
            "galley-git-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let remote_dir = base.join("remote.git");
        let work_dir = base.join("site");
        let posts_dir = work_dir.join("src/content/posts");
        fs::create_dir_all(&remote_dir).unwrap();
        fs::create_dir_all(&posts_dir).unwrap();

        git_sync(&remote_dir, &["init", "--bare", "-b", "main"]);
        git_sync(&work_dir, &["init", "-b", "main"]);
        git_sync(&work_dir, &["config", "user.name", "Galley Test"]);
        git_sync(&work_dir, &["config", "user.email", "test@galley.local"]);
        git_sync(
            &work_dir,
            &["remote", "add", "origin", remote_dir.to_str().unwrap()],
        );

        fs::write(posts_dir.join("first.md"), "# First\n").unwrap();
        fs::write(work_dir.join("index.ts"), "export const x = 1;\n").unwrap();
        git_sync(&work_dir, &["add", "."]);
        git_sync(&work_dir, &["commit", "-m", "initial"]);
        git_sync(&work_dir, &["push", "-u", "origin", "main"]);

        // Create: new post (spaces in filename), modified site file, and internal .galley file
        fs::write(posts_dir.join("my new post.md"), "# New\n").unwrap();
        fs::write(work_dir.join("index.ts"), "export const x = 2;\n").unwrap();
        fs::create_dir_all(work_dir.join(".galley")).unwrap();
        fs::write(work_dir.join(".galley/snap.txt"), "snap").unwrap();

        let status = load_status(&work_dir, &posts_dir).await.unwrap();
        assert_eq!(status.branch, "main");
        assert_eq!(status.upstream.as_deref(), Some("origin/main"));
        assert_eq!(status.ahead, 0);
        assert_eq!(status.files.len(), 3);

        // Content file must be sorted first and pre-selected; non-content and .galley must be unchecked.
        assert_eq!(status.files[0].path, "src/content/posts/my new post.md");
        assert!(status.files[0].is_content);
        assert!(status.files[0].selected);
        assert_eq!(
            suggest_commit_message(&status.files, status.content_rel_prefix.as_deref()),
            "publish: my new post"
        );

        let non_content = status.files.iter().find(|f| f.path == "index.ts").unwrap();
        assert!(!non_content.is_content);
        assert!(!non_content.selected);

        let internal = status
            .files
            .iter()
            .find(|f| f.path == ".galley/snap.txt")
            .unwrap();
        assert!(internal.is_galley_internal);
        assert!(!internal.selected);

        // Commit ONLY the pre-selected content file
        let selected: Vec<GitChangedFile> =
            status.files.iter().filter(|f| f.selected).cloned().collect();
        let sha = commit_files(
            &status.repo_root,
            &status.files,
            &selected,
            "publish: my new post",
        )
        .await
        .unwrap();
        assert!(!sha.is_empty());

        // Refresh: ahead == 1, index.ts and .galley/snap.txt still untouched
        let after_commit = load_status(&work_dir, &posts_dir).await.unwrap();
        assert_eq!(after_commit.ahead, 1);
        assert_eq!(after_commit.files.len(), 2);
        assert!(after_commit.files.iter().any(|f| f.path == "index.ts"));

        // Push to bare remote
        let target = push_branch(&after_commit).await.unwrap();
        assert_eq!(target, "origin/main");

        let after_push = load_status(&work_dir, &posts_dir).await.unwrap();
        assert_eq!(after_push.ahead, 0);

        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn failed_commit_rolls_back_intent_to_add_and_push_rejects_non_ff() {
        let base = std::env::temp_dir().join(format!(
            "galley-git-edge-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let remote_dir = base.join("remote.git");
        let work_a = base.join("site-a");
        let work_b = base.join("site-b");
        fs::create_dir_all(&remote_dir).unwrap();
        fs::create_dir_all(&work_a).unwrap();

        git_sync(&remote_dir, &["init", "--bare", "-b", "main"]);
        git_sync(&work_a, &["init", "-b", "main"]);
        git_sync(&work_a, &["config", "user.name", "Galley Test"]);
        git_sync(&work_a, &["config", "user.email", "test@galley.local"]);
        git_sync(
            &work_a,
            &["remote", "add", "origin", remote_dir.to_str().unwrap()],
        );
        fs::write(work_a.join("a.md"), "v1\n").unwrap();
        git_sync(&work_a, &["add", "."]);
        git_sync(&work_a, &["commit", "-m", "init"]);
        git_sync(&work_a, &["push", "-u", "origin", "main"]);

        // Clone work_b and push a competing commit so work_a is behind remote
        git_sync(&base, &["clone", remote_dir.to_str().unwrap(), "site-b"]);
        git_sync(&work_b, &["config", "user.name", "Other"]);
        git_sync(&work_b, &["config", "user.email", "other@galley.local"]);
        fs::write(work_b.join("a.md"), "v2 from b\n").unwrap();
        git_sync(&work_b, &["add", "."]);
        git_sync(&work_b, &["commit", "-m", "remote change"]);
        git_sync(&work_b, &["push"]);

        // Install a failing pre-commit hook in work_a and verify untracked rollback
        let hook_path = work_a.join(".git/hooks/pre-commit");
        fs::write(&hook_path, "#!/bin/sh\necho 'hook blocked' >&2\nexit 1\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&hook_path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::write(work_a.join("untracked.md"), "hello\n").unwrap();
        let st = load_status(&work_a, &work_a).await.unwrap();
        let untracked_file = st
            .files
            .iter()
            .find(|f| f.path == "untracked.md")
            .cloned()
            .unwrap();
        assert_eq!(untracked_file.kind, GitFileKind::Untracked);
        let err = commit_files(&st.repo_root, &st.files, &[untracked_file], "should fail")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("hook blocked"));

        // Must still be untracked (not left as intent-to-add in the index)
        let st_after = load_status(&work_a, &work_a).await.unwrap();
        let f_after = st_after
            .files
            .iter()
            .find(|f| f.path == "untracked.md")
            .unwrap();
        assert_eq!(f_after.kind, GitFileKind::Untracked);

        // Remove hook, commit locally, and confirm non-fast-forward push returns error
        fs::remove_file(&hook_path).unwrap();
        commit_files(
            &st_after.repo_root,
            &st_after.files,
            std::slice::from_ref(f_after),
            "local commit",
        )
        .await
        .unwrap();
        let st_ahead = load_status(&work_a, &work_a).await.unwrap();
        assert_eq!(st_ahead.ahead, 1);
        let push_err = push_branch(&st_ahead).await.unwrap_err();
        assert!(
            push_err.to_string().contains("rejected") || push_err.to_string().contains("failed to push"),
            "unexpected push error: {push_err}"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn push_safely_handles_flag_named_branch_and_mismatched_upstream() {
        let base = std::env::temp_dir().join(format!(
            "galley-git-refspec-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let remote_dir = base.join("remote.git");
        let work_dir = base.join("site");
        fs::create_dir_all(&remote_dir).unwrap();
        fs::create_dir_all(&work_dir).unwrap();

        git_sync(&remote_dir, &["init", "--bare", "-b", "main"]);
        git_sync(&work_dir, &["init", "-b", "main"]);
        git_sync(&work_dir, &["config", "user.name", "Galley Test"]);
        git_sync(&work_dir, &["config", "user.email", "test@galley.local"]);
        git_sync(
            &work_dir,
            &["remote", "add", "origin", remote_dir.to_str().unwrap()],
        );
        fs::write(work_dir.join("a.md"), "v1\n").unwrap();
        git_sync(&work_dir, &["add", "."]);
        git_sync(&work_dir, &["commit", "-m", "init"]);
        git_sync(&work_dir, &["push", "-u", "origin", "main"]);

        // C1: branch named `--force` (created via update-ref) with no upstream must push refspec
        // safely (not inject `--force`), and branch sharing a tag name (`release`) must push cleanly.
        git_sync(&work_dir, &["update-ref", "refs/heads/--force", "HEAD"]);
        git_sync(&work_dir, &["symbolic-ref", "HEAD", "refs/heads/--force"]);
        fs::write(work_dir.join("b.md"), "branch file\n").unwrap();
        git_sync(&work_dir, &["add", "b.md"]);
        git_sync(&work_dir, &["commit", "-m", "flag branch"]);
        let st_flag = load_status(&work_dir, &work_dir).await.unwrap();
        assert_eq!(st_flag.branch, "--force");
        let pushed = push_branch(&st_flag).await.unwrap();
        assert_eq!(pushed, "origin/--force");

        git_sync(&work_dir, &["checkout", "-b", "release", "main"]);
        git_sync(&work_dir, &["tag", "release"]);
        let st_tag = load_status(&work_dir, &work_dir).await.unwrap();
        assert_eq!(push_branch(&st_tag).await.unwrap(), "origin/release");

        // M7: local branch `feat/post` tracking `origin/main` pushes cleanly under push.default=simple
        git_sync(&work_dir, &["checkout", "-b", "feat/post", "--track", "origin/main"]);
        fs::write(work_dir.join("c.md"), "tracked\n").unwrap();
        git_sync(&work_dir, &["add", "c.md"]);
        git_sync(&work_dir, &["commit", "-m", "tracked commit"]);
        let st_tracked = load_status(&work_dir, &work_dir).await.unwrap();
        assert_eq!(st_tracked.upstream.as_deref(), Some("origin/main"));
        let dest = push_branch(&st_tracked).await.unwrap();
        assert_eq!(dest, "origin/main");

        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn refuses_commit_when_recreated_untracked_file_collides_with_deleted_or_renamed() {
        let base = std::env::temp_dir().join(format!(
            "galley-git-collide-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&base).unwrap();
        git_sync(&base, &["init", "-b", "main"]);
        git_sync(&base, &["config", "user.name", "Galley Test"]);
        git_sync(&base, &["config", "user.email", "test@galley.local"]);
        fs::write(base.join("old.md"), "v1\n").unwrap();
        git_sync(&base, &["add", "old.md"]);
        git_sync(&base, &["commit", "-m", "init"]);

        // Stage rename old.md -> new.md, then create an unchecked untracked old.md
        git_sync(&base, &["mv", "old.md", "new.md"]);
        fs::write(base.join("old.md"), "unchecked secret\n").unwrap();

        let mut st = load_status(&base, &base).await.unwrap();
        for f in &mut st.files {
            f.selected = f.path == "new.md";
        }
        let selected: Vec<GitChangedFile> =
            st.files.iter().filter(|f| f.selected).cloned().collect();
        let err = commit_files(&st.repo_root, &st.files, &selected, "rename only")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("old.md"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn porcelain_parser_handles_submodules_copies_and_ad_entries() {
        let mut raw = Vec::new();
        for rec in [
            "# branch.head main",
            // Committable staged submodule add (must keep)
            "1 A. S... 000000 160000 160000 0000000 1111111 sub-added",
            // Committable staged submodule bump with untracked inside (must keep)
            "1 MM S..U 160000 160000 160000 1111111 2222222 sub-bumped",
            // Uncommittable dirty-only worktree submodule (must skip)
            "1 .M S.M. 160000 160000 160000 1111111 1111111 sub-dirty",
            // Uncommittable AD entry (must skip)
            "1 AD N... 000000 100644 000000 0000000 1111111 gone.md",
            // Copy entry (`2 C100`) must become Added with orig_path = None
            "2 C. N... 100644 100644 100644 1111111 1111111 C100 copy.md",
            "src.md",
        ] {
            raw.extend_from_slice(rec.as_bytes());
            raw.push(0);
        }

        let st = parse_porcelain_v2_z(&raw, PathBuf::from("/tmp/repo"), None, false);
        let paths: Vec<&str> = st.files.iter().map(|f| f.path.as_str()).collect();
        assert!(paths.contains(&"sub-added"));
        assert!(paths.contains(&"sub-bumped"));
        assert!(!paths.contains(&"sub-dirty"));
        assert!(!paths.contains(&"gone.md"));
        let copy = st.files.iter().find(|f| f.path == "copy.md").unwrap();
        assert_eq!(copy.kind, GitFileKind::Added);
        assert!(copy.orig_path.is_none());
    }

    #[tokio::test]
    async fn fails_cleanly_outside_git_repo() {
        let dir = std::env::temp_dir().join(format!(
            "galley-nogit-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let err = load_status(&dir, &dir).await.unwrap_err();
        assert!(err.to_string().contains("not inside a git repository"));
        let _ = fs::remove_dir_all(&dir);
    }
}
