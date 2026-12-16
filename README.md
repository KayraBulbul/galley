# galley

A keyboard-first Rust TUI publishing studio for local Markdown blogs and devlogs, themed in **Catppuccin Mocha**, with live browser preview and multi-provider AI editing.

> In publishing, a *galley* is the proof you inspect, revise, and polish before going to press.

## Features

- **Config-driven for static sites.** Supports YAML (`---`) and TOML (`+++`) frontmatter, flat files, nested folders, and page bundles (`slug/index.md`) via `galley.toml`.
- **Surgical frontmatter round-tripping.** Edits only the schema keys you change, preserving comments, nested tables or mappings, custom fields, and key order.
- **Auto-detecting `galley init`.** Inspects your repository to detect content directories, frontmatter fields, quoting style, dev server command, port, and routes.
- **Browse, search, and edit all devlogs.** Filterable sidebar, rendered and raw Markdown preview (headings, code blocks, tables, blockquotes, lists, links, task lists), **inline TUI editor (`i`)**, and **`$EDITOR` handoff (`e`)**.
- **Managed live browser preview.** Press `o` to start your site's dev server, detect the bound localhost port, and open the exact post URL in your default browser. View logs with `L`. Child process groups are cleaned up on exit or signal.
- **Multi-provider AI assistant drawer.** Press `a` to chat with **Antigravity (`agy`)**, **Claude Code (`claude`)**, **Codex (`codex`)**, **OpenCode (`opencode`)**, or any custom ACP server. Press `P` (or `Ctrl+p` from anywhere) to switch providers and set a model override at runtime. Responses and tool calls stream live, per-turn snapshots are stored on disk, and you can inspect unified diff hunks (`v`) or revert (`u`) with confirmation.

## Quick start

```bash
# Install from source (requires Rust 1.88+)
cargo install --path .

# Initialize inside your site repository
cd /path/to/your-site
galley init

# Launch the studio
galley

# Override provider or model for a single session
galley --provider claude --model sonnet
galley --provider codex --model o4-mini
```

### AI provider setup

`galley` ships with four built-in providers and detects which CLIs are on your `PATH`:

| Provider | Config key | Protocol | Auth / login |
| --- | --- | --- | --- |
| Antigravity | `agy` (default) | ACP (`agy acp --stdio`) | `agy acp --login` |
| Claude Code | `claude` | Claude `stream-json` (`claude -p`) | `claude auth login` |
| Codex | `codex` | Codex `exec --json` | `codex login` |
| OpenCode | `opencode` | ACP (`opencode acp`) | `opencode auth login` |

Press `P` in normal mode (or `Ctrl+p` from any pane, including the AI drawer) to open the provider picker. Select a provider, press `Tab` to edit an optional model override, press `Enter` to switch for the current session, or press `Ctrl+s` to save that provider and model as the default in `galley.toml`.

If an ACP provider requires authentication on first connect, run its login command in your terminal and press `F5` inside the AI drawer to reconnect.

To configure defaults, per-provider overrides, or custom ACP servers in `galley.toml`:

```toml
[ai]
harness = "claude"
model = "sonnet"
# WARNING: setting auto_approve = true approves ALL agent actions, including file edits and shell commands.
auto_approve = false
system_prompt = "Keep a clear, direct engineering voice."

[ai.providers.codex]
model = "o4-mini"

[ai.providers.my-agent]
protocol = "acp"
command = "my-acp-cli"
args = ["--stdio"]
```

For `claude`, setting `auto_approve = false` uses `--permission-mode acceptEdits`, while `auto_approve = true` uses `--permission-mode bypassPermissions`. For `codex`, `auto_approve = false` uses `--sandbox workspace-write`, while `auto_approve = true` passes `--dangerously-bypass-approvals-and-sandbox`. ACP providers (`agy`, `opencode`, and custom ACP servers) surface interactive permission prompts (`[y]` allow once, `[a]` always, `[n]` reject) when `auto_approve = false`.

## Keybindings

| Key | Action |
| --- | --- |
| `j` / `k` / `↑` / `↓` | Move selection or scroll preview |
| `PgUp` / `PgDn` / `g` | Page scroll preview or jump to top |
| `Tab` / `Shift+Tab` | Cycle focus across Devlogs, Preview, and AI |
| `/` | Filter devlogs by title, slug, or tag |
| `n` | New post (schema form and starter template) |
| `m` | Edit frontmatter metadata (`Ctrl+s` save, `Ctrl+e` save and open `$EDITOR`) |
| `i` | Edit post inline inside Galley (`Ctrl+s` save, `Esc` cancel) |
| `e` / `Enter` | Open post in `$EDITOR` |
| `r` | Toggle Rendered / Raw Markdown |
| `o` | Open current post in default browser (auto-starts dev server) |
| `p` | Start or stop local dev server |
| `L` | View dev server logs |
| `a` | Toggle and focus AI chat drawer |
| `P` / `Ctrl+p` | Open AI provider and model picker |
| `v` | View unified diff hunks of AI edits |
| `u` | Revert last AI turn (with confirmation) |
| `Ctrl+r` / `F5` (in chat) | Reset AI session or reconnect provider |
| `d` | Move selected post to `.galley/trash/` |
| `?` | Show keybinding help |
| `q` / `Ctrl+c` | Quit cleanly |

## License

[MIT](LICENSE)
