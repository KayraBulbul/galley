use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::process::Command;

use crate::content::{canonicalize_or_keep, slash_path};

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

    /// Where a push would go: the upstream, else `<default remote>/<branch>`.
    pub fn push_target(&self) -> String {
        self.upstream
            .clone()
            .or_else(|| {
                self.default_remote
                    .as_ref()
                    .map(|remote| format!("{remote}/{}", self.branch))
            })
            .unwrap_or_else(|| "remote".to_string())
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
    let rev = run_git(project_root, &["rev-parse", "--show-toplevel", "--git-dir"])
    .await
    .map_err(|err| {
        if err.to_string().to_lowercase().contains("not a git repository") {
            anyhow::anyhow!("This site directory is not inside a git repository.")
        } else {
            err
        }
    })?;

    let mut rev_lines = non_empty_lines(&rev);
    let repo_root = PathBuf::from(
        rev_lines
            .next()
            .context("Failed to determine git repository root")?,
    );
    // `--git-dir` may be relative to the directory git ran in (`join` keeps absolute paths as is).
    let git_dir = project_root.join(rev_lines.next().unwrap_or(".git"));

    let in_merge_or_rebase = [
        "MERGE_HEAD",
        "REBASE_HEAD",
        "CHERRY_PICK_HEAD",
        "rebase-merge",
        "rebase-apply",
    ]
    .iter()
    .any(|marker| git_dir.join(marker).exists());

    let content_rel_prefix = compute_repo_relative_prefix(&repo_root, content_path);

    let raw_bytes = exec_git(
        &repo_root,
        &["status", "--porcelain=v2", "--branch", "-z", "-uall"],
        GIT_LOCAL_TIMEOUT,
        false,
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
        (status.upstream_remote, status.upstream_merge) = tokio::join!(
            git_config(&repo_root, &remote_key),
            git_config(&repo_root, &merge_key),
        );
    }

    if (status.upstream.is_none() || status.upstream_remote.is_none())
        && let Ok(remotes_out) = run_git(&repo_root, &["remote"]).await
    {
        let remotes: Vec<&str> = non_empty_lines(&remotes_out).collect();
        status.default_remote = remotes
            .iter()
            .find(|remote| **remote == "origin")
            .or(remotes.first())
            .map(|remote| remote.to_string());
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
        let add_args = [&["add", "-N", "--"], untracked.as_slice()].concat();
        run_git(repo_root, &add_args)
            .await
            .context("Failed to mark untracked files for commit")?;
    }

    let mut commit_args: Vec<&str> = vec!["commit", "--only", "-m", trimmed, "--"];
    for f in selected_files {
        commit_args.push(&f.path);
        commit_args.extend(f.orig_path.as_deref());
    }

    if let Err(err) = run_git(repo_root, &commit_args).await {
        // Roll back intent-to-add entries so a failed commit leaves the index untouched.
        if !untracked.is_empty() {
            let reset_args = [&["reset", "-q", "--"], untracked.as_slice()].concat();
            let _ = run_git(repo_root, &reset_args).await;
        }
        return Err(err);
    }

    let short_sha = run_git(repo_root, &["rev-parse", "--short", "HEAD"]).await;
    Ok(short_sha.map(|s| s.trim().to_string()).unwrap_or_default())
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
    let (flags, remote, dst_ref, target_label): (&[&str], _, _, _) =
        if let (Some(remote), Some(merge_ref)) = (&status.upstream_remote, &status.upstream_merge) {
            let label = status
                .upstream
                .clone()
                .unwrap_or_else(|| format!("{remote}/{}", merge_ref.trim_start_matches("refs/heads/")));
            (&["push", "--"], remote, merge_ref, label)
        } else if let Some(remote) = status
            .upstream_remote
            .as_ref()
            .or(status.default_remote.as_ref())
        {
            let label = format!("{remote}/{}", status.branch);
            (&["push", "-u", "--"], remote, &src_ref, label)
        } else {
            bail!("No git remote configured. Add a remote (such as `origin`) first.");
        };
    let refspec = format!("{src_ref}:{dst_ref}");
    let args = [flags, &[remote.as_str(), refspec.as_str()]].concat();

    let has_custom_ssh = std::env::var_os("GIT_SSH_COMMAND").is_some()
        || std::env::var_os("GIT_SSH").is_some()
        || git_config(&status.repo_root, "core.sshCommand").await.is_some();

    exec_git(&status.repo_root, &args, GIT_NETWORK_TIMEOUT, !has_custom_ssh).await?;
    Ok(target_label)
}

/// Build an editable default commit message from the currently checked files.
pub fn suggest_commit_message(files: &[GitChangedFile], content_rel_prefix: Option<&str>) -> String {
    let checked: Vec<&GitChangedFile> = files.iter().filter(|f| f.selected).collect();
    if checked.is_empty() {
        return String::new();
    }

    if let [f] = checked[..] {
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
            GitFileKind::Untracked | GitFileKind::Added if f.is_content => "publish",
            GitFileKind::Untracked | GitFileKind::Added => "add",
            GitFileKind::Deleted => "remove",
            GitFileKind::Modified | GitFileKind::Renamed | GitFileKind::Unmerged => "update",
        };
        return format!("{verb}: {label}");
    }

    if checked.iter().all(|f| f.is_content) {
        // A plural folder name such as `projects` says what the files are.
        let noun = content_rel_prefix
            .and_then(|prefix| prefix.rsplit('/').next())
            .map(|dir| dir.trim_start_matches('_'))
            .filter(|dir| dir.ends_with('s'))
            .unwrap_or("posts");
        format!("publish: update {} {noun}", checked.len())
    } else {
        format!("update: {} files", checked.len())
    }
}

fn content_item_label(repo_rel_path: &str, content_rel_prefix: Option<&str>) -> String {
    let rel_path = content_rel_prefix
        .filter(|prefix| !prefix.is_empty())
        .and_then(|prefix| strip_dir_prefix(repo_rel_path, prefix))
        .unwrap_or(repo_rel_path);
    let p = Path::new(rel_path);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or(rel_path);
    // Page bundles (`my-post/index.md`) are named after their directory
    let bundle_name = p
        .parent()
        .and_then(|d| d.file_name())
        .and_then(|n| n.to_str())
        .filter(|_| stem.eq_ignore_ascii_case("index"));
    bundle_name.unwrap_or(stem).to_string()
}

fn compute_repo_relative_prefix(repo_root: &Path, content_path: &Path) -> Option<String> {
    canonicalize_or_keep(content_path)
        .strip_prefix(canonicalize_or_keep(repo_root))
        .ok()
        .map(slash_path)
}

/// Strip a leading `<dir>/` (`None` if `path` is not inside `dir`).
fn strip_dir_prefix<'a>(path: &'a str, dir: &str) -> Option<&'a str> {
    path.strip_prefix(dir)?.strip_prefix('/')
}

fn is_under_prefix(path: &str, prefix: Option<&str>) -> bool {
    prefix.is_some_and(|p| p.is_empty() || path == p || strip_dir_prefix(path, p).is_some())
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
    let mut status = GitRepoStatus {
        repo_root,
        content_rel_prefix,
        branch: String::from("HEAD"),
        is_detached: false,
        is_unborn: false,
        upstream: None,
        upstream_remote: None,
        upstream_merge: None,
        default_remote: None,
        ahead: 0,
        behind: 0,
        files: Vec::new(),
        has_unmerged: false,
        in_merge_or_rebase,
    };

    let mut records = bytes.split(|&b| b == 0).map(String::from_utf8_lossy);
    while let Some(record) = records.next() {
        let Some((record_type, rest)) = record.split_once(' ') else {
            continue;
        };
        match record_type {
            "#" => parse_branch_header(rest, &mut status),
            "?" => push_file(&mut status, rest, None, GitFileKind::Untracked),
            "1" => {
                // `1 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <path>`
                let fields: Vec<&str> = rest.splitn(8, ' ').collect();
                let [xy, submodule, _, _, _, _, _, path] = fields[..] else {
                    continue;
                };
                // Skip uncommittable dirty-only worktree submodules (no staged change and no new
                // submodule commit `SC..`) and `AD` entries (added to index then deleted on disk).
                let dirty_only_submodule =
                    xy == ".M" && submodule.starts_with('S') && !submodule.starts_with("SC");
                if !dirty_only_submodule && xy != "AD" {
                    push_file(&mut status, path, None, classify_xy(xy));
                }
            }
            "2" => {
                // `2 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <X><score> <path>\0<origPath>`
                let orig_path = records.next().filter(|orig| !orig.is_empty());
                let fields: Vec<&str> = rest.splitn(9, ' ').collect();
                let [_, _, _, _, _, _, _, score, path] = fields[..] else {
                    continue;
                };
                // Copies (`C<score>`) must NOT include `orig_path` when committing, otherwise
                // unchecked modifications to the copy source would be committed too.
                if score.starts_with('C') {
                    push_file(&mut status, path, None, GitFileKind::Added);
                } else {
                    let orig_path = orig_path.map(|orig| orig.into_owned());
                    push_file(&mut status, path, orig_path, GitFileKind::Renamed);
                }
            }
            "u" => {
                // `u <XY> <sub> <m1> <m2> <m3> <mW> <h1> <h2> <h3> <path>`
                if let Some(path) = rest.splitn(10, ' ').nth(9) {
                    status.has_unmerged = true;
                    push_file(&mut status, path, None, GitFileKind::Unmerged);
                }
            }
            _ => {}
        }
    }

    // Show content files first so publishing posts is always at the top of the list.
    status.files.sort_by(|a, b| {
        b.is_content
            .cmp(&a.is_content)
            .then_with(|| a.is_galley_internal.cmp(&b.is_galley_internal))
            .then_with(|| a.path.cmp(&b.path))
    });

    status
}

fn parse_branch_header(header: &str, status: &mut GitRepoStatus) {
    match header.split_once(' ') {
        Some(("branch.oid", oid)) => status.is_unborn |= oid == "(initial)",
        Some(("branch.head", head)) => {
            status.is_detached |= head == "(detached)";
            status.branch = head.to_string();
        }
        Some(("branch.upstream", upstream)) => status.upstream = Some(upstream.to_string()),
        Some(("branch.ab", ahead_behind)) => {
            let mut parts = ahead_behind.split_whitespace();
            if let Some(ahead) = parts.next().and_then(|s| s.strip_prefix('+')) {
                status.ahead = ahead.parse().unwrap_or(0);
            }
            if let Some(behind) = parts.next().and_then(|s| s.strip_prefix('-')) {
                status.behind = behind.parse().unwrap_or(0);
            }
        }
        _ => {}
    }
}

fn push_file(
    status: &mut GitRepoStatus,
    path: &str,
    orig_path: Option<String>,
    kind: GitFileKind,
) {
    let is_galley_internal = is_galley_internal_path(path);
    let is_content =
        !is_galley_internal && is_under_prefix(path, status.content_rel_prefix.as_deref());
    status.files.push(GitChangedFile {
        path: path.to_string(),
        orig_path,
        kind,
        is_content,
        is_galley_internal,
        selected: is_content && kind != GitFileKind::Unmerged,
    });
}

fn classify_xy(xy: &str) -> GitFileKind {
    let has = |status: u8| xy.bytes().take(2).any(|b| b == status);
    if has(b'D') {
        GitFileKind::Deleted
    } else if has(b'A') {
        GitFileKind::Added
    } else if has(b'R') {
        GitFileKind::Renamed
    } else {
        GitFileKind::Modified
    }
}

fn non_empty_lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines().map(str::trim).filter(|l| !l.is_empty())
}

/// Run a local (non-network) git command and return its stdout as text.
async fn run_git(cwd: &Path, args: &[&str]) -> Result<String> {
    let out = exec_git(cwd, args, GIT_LOCAL_TIMEOUT, false).await?;
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// Look up a git config value (`None` when unset, blank, or unreadable).
async fn git_config(repo_root: &Path, key: &str) -> Option<String> {
    let out = run_git(repo_root, &["config", "--get", key]).await.ok()?;
    Some(out.trim().to_string()).filter(|value| !value.is_empty())
}

async fn exec_git(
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
        let detail = [&output.stderr, &output.stdout]
            .into_iter()
            .map(|stream| String::from_utf8_lossy(stream))
            .find(|text| !text.trim().is_empty())
            .map(|text| summarize_git_error(&text))
            .unwrap_or_else(|| format!("git exited with status {}", output.status));
        bail!("{detail}");
    }

    Ok(output.stdout)
}

/// Extract a concise, single-line summary from multiline git stderr/stdout (stripping control chars).
pub fn summarize_git_error(raw: &str) -> String {
    let lines: Vec<String> = raw
        .split(['\r', '\n'])
        .map(strip_control_and_ansi)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if lines.is_empty() {
        return "git command failed".to_string();
    }

    let is_priority = |line: &&String| {
        line.starts_with("fatal:")
            || line.starts_with("error:")
            || line.contains("! [rejected]")
            || line.contains("! [remote rejected]")
            || line.contains("Permission denied")
            || line.contains("Host key verification failed")
    };
    let mut summary: Vec<String> = lines.iter().filter(is_priority).take(2).cloned().collect();
    if summary.is_empty() {
        summary = lines.into_iter().take(2).collect();
    }
    summary.join(" | ")
}

fn strip_control_and_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => {
                // Skip a whole CSI sequence up to its final byte
                if chars.next_if_eq(&'[').is_some() {
                    chars.by_ref().find(|ch| ('@'..='~').contains(ch));
                }
            }
            '\t' => out.push(' '),
            _ if !c.is_control() => out.push(c),
            _ => {}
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
