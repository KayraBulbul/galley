# galley

A keyboard-first Rust TUI publishing studio for local Markdown blogs and devlogs, themed in **Catppuccin Mocha**, with live browser preview and **Agent Client Protocol (ACP)** AI editing.

> In publishing, a *galley* is the proof you inspect, revise, and polish before going to press.

## Features

- **Config-driven for any static site** — works with Vite/React, Astro, Hugo, Next.js/MDX, Zola, Eleventy, or any folder of Markdown files via `galley.toml`.
- **Auto-detecting `galley init`** — inspects your repository to detect content directories, frontmatter fields, list styles, dev command, port, and URL routes.
- **Schema-driven metadata forms** — auto-fills today's date, generates clean slugs, and scrapes existing posts for tab-completable tag suggestions.
- **`$EDITOR` handoff** — press `e` or `Enter` to suspend the TUI and write in Neovim (or `$VISUAL`/`$EDITOR`), automatically reloading on save.
- **Rendered & Raw Markdown preview** — styled Catppuccin Mocha Markdown preview (headings, code blocks, blockquotes, lists, links, task lists) with a one-key `r` raw toggle.
- **Managed live browser preview** — press `o` to auto-start your site's dev server, detect the bound localhost port, and open the exact post URL in your default browser. Dev server output is inspectable with `L`, and the process group shuts down cleanly on exit.
- **ACP-powered AI assistant drawer** — press `a` to chat with `agy acp` (or any ACP-compatible harness like `opencode acp`). Streams responses and tool calls live, surfaces inline permission prompts (`[y]` allow once / `[a]` always / `[n]` reject), snapshots your post before every AI turn, and lets you inspect a unified diff (`v`) or revert (`u`) in one keystroke.

## Quick Start

```bash
# Install from source
cargo install --path .

# Initialize inside your blog / portfolio repository
cd ~/Work/portfolio-website
galley init

# Launch the TUI
galley
```

### AI Harness Setup (`agy`)

`galley` defaults to Antigravity's ACP stdio server (`agy acp --stdio`). If `agy acp` asks for authentication on first connect, run:

```bash
agy acp --login
```

Then press `R` inside the AI drawer to reconnect.

To use another ACP-compatible harness (such as `opencode`), update `[ai]` in `galley.toml`:

```toml
[ai]
harness = "opencode"
# Or override command/args explicitly:
# command = "opencode"
# args = ["acp"]
auto_approve = false
system_prompt = "Keep my casual, direct engineering voice."
```

## Keybindings

| Key | Action |
| --- | --- |
| `j` / `k` / `↑` / `↓` | Move selection or scroll preview |
| `Tab` / `Shift+Tab` | Cycle focus (Posts → Preview → AI) |
| `/` | Filter posts by title, slug, or tag |
| `n` | New post (schema-driven form + starter template) |
| `m` | Edit frontmatter metadata |
| `e` / `Enter` | Open post in `$EDITOR` |
| `r` | Toggle Rendered / Raw Markdown |
| `o` | Open current post in default browser (auto-starts dev server) |
| `p` | Start / stop local dev server |
| `L` | View dev server logs |
| `a` | Toggle & focus AI chat drawer |
| `v` | View unified diff of AI edits |
| `u` | Revert post to pre-AI snapshot |
| `d` | Delete selected post (with confirmation) |
| `?` | Show keybinding help |
| `q` / `Ctrl+c` | Quit cleanly |

## License

MIT
