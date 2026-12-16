# galley

A keyboard-first Rust TUI publishing studio for local Markdown blogs and devlogs, themed in **Catppuccin Mocha**, with live browser preview and **Agent Client Protocol (ACP)** AI editing.

> In publishing, a *galley* is the proof you inspect, revise, and polish before going to press.

## Features

- **Config-driven for static sites** — supports YAML (`---`) and TOML (`+++`) frontmatter, flat files, nested folders, and page bundles (`slug/index.md`) via `galley.toml`.
- **Surgical frontmatter round-tripping** — edits only the schema keys you change, preserving comments, nested tables/mappings, custom fields, and key order.
- **Auto-detecting `galley init`** — inspects your repository to detect content directories, frontmatter fields, quoting style, dev server command, port, and routes.
- **Browse, search, and edit all devlogs** — filterable sidebar, rendered & raw Markdown preview (headings, code blocks, tables, blockquotes, lists, links, task lists), **inline TUI editor (`i`)**, and **`$EDITOR` handoff (`e`)**.
- **Managed live browser preview** — press `o` to auto-start your site's dev server, detect the bound localhost port, and open the exact post URL in your default browser. View logs with `L`; child process groups are cleaned up on exit or signal.
- **ACP-powered AI assistant drawer** — press `a` to chat with `agy acp` (or any ACP-compatible harness like `opencode acp`). Streams responses and tool calls live, surfaces inline permission prompts (`[y]` allow once / `[a]` always / `[n]` reject), keeps a per-turn snapshot stack on disk, and lets you inspect unified diff hunks (`v`) or revert (`u`) with confirmation.

## Quick Start

```bash
# Install from source (requires Rust 1.88+)
cargo install --path .

# Initialize inside your site repository
cd /path/to/your-site
galley init

# Launch the studio
galley
```

### AI Harness Setup

`galley` defaults to Antigravity's ACP stdio server (`agy acp --stdio`). If your harness requires authentication on first connect, follow the status prompt (for `agy`, run `agy acp --login` in your terminal) and press `F5` inside the AI drawer to reconnect.

To configure another ACP-compatible harness, update `[ai]` in `galley.toml`:

```toml
[ai]
harness = "opencode"
# Optional overrides:
# command = "opencode"
# args = ["acp"]
# WARNING: setting auto_approve = true approves ALL agent actions, including file edits and shell commands.
auto_approve = false
system_prompt = "Keep a clear, direct engineering voice."
```

## Keybindings

| Key | Action |
| --- | --- |
| `j` / `k` / `↑` / `↓` | Move selection or scroll preview |
| `PgUp` / `PgDn` / `g` | Page scroll preview / jump to top |
| `Tab` / `Shift+Tab` | Cycle focus (Devlogs → Preview → AI) |
| `/` | Filter devlogs by title, slug, or tag |
| `n` | New post (schema form + starter template) |
| `m` | Edit frontmatter metadata (`Ctrl+S` save, `Ctrl+E` save & `$EDITOR`) |
| `i` | Edit post inline inside Galley (`Ctrl+S` save, `Esc` cancel) |
| `e` / `Enter` | Open post in `$EDITOR` |
| `r` | Toggle Rendered / Raw Markdown |
| `o` | Open current post in default browser (auto-starts dev server) |
| `p` | Start / stop local dev server |
| `L` | View dev server logs |
| `a` | Toggle & focus AI chat drawer |
| `v` | View unified diff hunks of AI edits |
| `u` | Revert last AI turn (with confirmation) |
| `Ctrl+r` / `F5` (in chat) | Reset AI session / reconnect ACP |
| `d` | Move selected post to `.galley/trash/` |
| `?` | Show keybinding help |
| `q` / `Ctrl+c` | Quit cleanly |

## License

[MIT](LICENSE)
