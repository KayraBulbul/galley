# galley

A keyboard-first Rust TUI publishing studio for local Markdown blogs and devlogs, themed in **Catppuccin Mocha**, with live browser preview and multi-provider AI editing.

> In publishing, a *galley* is the proof you inspect, revise, and polish before going to press.

## Features

- **Config-driven for static sites.** Supports YAML (`---`) and TOML (`+++`) frontmatter, flat files, nested folders, and page bundles (`slug/index.md`) via `galley.toml`.
- **Several collections per site.** Keep devlogs and projects (or notes, talks and so on) in one `galley.toml`, each with its own folder, schema, template and preview URL, and press `s` to switch between them.
- **Surgical frontmatter round-tripping.** Edits only the schema keys you change, preserving comments, nested tables or mappings, custom fields, and key order.
- **Auto-detecting `galley init`.** Inspects your repository to detect content directories, frontmatter fields, quoting style, dev server command, port, and routes.
- **Browse, search, and edit all devlogs.** Filterable sidebar, rendered and raw Markdown preview (headings, code blocks, tables, blockquotes, lists, links, task lists), **inline TUI editor (`i`)**, **`$EDITOR` handoff (`e`)**, and a **Trash manager (`T`)** to preview, restore, or permanently delete trashed posts from `.galley/trash/`.
- **Managed live browser preview.** Press `o` to start your site's dev server, detect the bound localhost port, and open the exact post URL in your default browser. View logs with `L`. Child process groups are cleaned up on exit or signal.
- **Git commit and push from the TUI.** Press `c` to open the Git Publish modal. Changed files inside your `content_dir` are pre-selected while other repository changes stay unchecked until you toggle them with `Space` or `a`. Edit the suggested commit message with `Tab`, press `Enter` to commit and push (or push unpushed commits when the working tree is clean), or press `Ctrl+s` to commit locally without pushing. Unchecked staged or unstaged changes in your repository are left untouched.
- **Multi-provider AI assistant drawer.** Press `a` to chat with **Antigravity (`agy`)**, **Claude Code (`claude`)**, **Codex (`codex`)**, **OpenCode (`opencode`)**, or any custom ACP server. Press `P` in normal mode (or `Ctrl+p` from the main view or AI drawer) to switch providers and set a model override at runtime. Responses and tool calls stream live, per-turn snapshots are stored on disk, and you can inspect unified diff hunks (`v`) or revert (`u`) with confirmation.

## Quick start

```bash
# Install from source (requires Rust 1.88+)
cargo install --path .

# Initialize inside your site repository
cd /path/to/your-site
galley init

# Launch the studio
galley

# Override provider, model, or enable auto-approve for a single session
galley --provider claude --model sonnet
galley --provider codex --model o4-mini
galley --auto
```

### Collections

`galley init` sets up one content folder. To edit another one, such as the projects on a portfolio, add a `[[collections]]` entry to `galley.toml` and press `s` to switch:

```toml
[site]
label = "Devlogs" # name of the main collection in the sidebar

[[collections]]
name = "Projects"
content_dir = "src/content/projects"
sort_by = "order"
sort_desc = false
url = "http://localhost:{port}/projects/{slug}"
template = "## What I built\n"
fields = [
  { name = "title", required = true },
  { name = "technologies", kind = "list" },
  { name = "featured", kind = "bool", default = "false" },
  { name = "order", kind = "number" },
]
```

Field kinds are `string` (the default), `date`, `number`, `list` and `bool`. Collections share the site's file extension, frontmatter format, quoting, dev server and AI settings. Git Publish pre-selects changes in the collection you are viewing, and restoring from the trash puts a file back in the collection it came from. `galley new` always creates in the main collection.

### AI provider setup

`galley` ships with four built-in providers and detects which CLIs are on your `PATH`:

| Provider | Config key | Protocol | Auth / login |
| --- | --- | --- | --- |
| Antigravity | `agy` (default) | ACP (`agy acp --stdio`) | `agy acp --login` |
| Claude Code | `claude` | Claude `stream-json` (`claude -p`) | `claude auth login` |
| Codex | `codex` | Codex `exec --json` | `codex login` |
| OpenCode | `opencode` | ACP (`opencode acp`) | `opencode auth login` |

Press `P` in normal mode (or `Ctrl+p` from the main view or AI drawer; ignored inside forms, modals, and the inline editor) to open the provider picker. Move across providers and press `Space` (or `Ctrl+y`, which also works while editing the model) to mark or unmark **Auto-approve** on multiple providers, or press `a` to toggle Auto-approve for all providers at once. Press `Tab` to edit an optional model override (`Ctrl+u` clears, arrow keys move cursor), press `Enter` to apply for the current session, or press `Ctrl+s` to save the active provider, model, and all toggled auto-approve settings to `galley.toml` at once while keeping your comments and formatting intact.

You can also toggle **Auto mode** live for the active provider at any time with `Ctrl+y` (from the main workspace or AI chat drawer), or press `A` directly on an interactive permission prompt to turn Auto mode on and approve pending requests immediately. Launching with `galley --auto` (or `--auto-approve`) enables Auto mode for all providers for the current session only without modifying `galley.toml`.

If an ACP provider requires authentication on first connect, run its login command in your terminal and press `F5` inside the AI drawer to reconnect. ACP providers apply model overrides via `session/set_config_option` (falling back to `session/set_model`), and surface a notice if the server rejects or does not support the override.

To configure defaults, per-provider overrides, or custom ACP servers in `galley.toml`:

```toml
[ai]
harness = "claude"
model = "sonnet"
# WARNING: top-level auto_approve = true applies to ALL providers unless overridden per provider,
# including bypassing Claude permission prompts and the Codex sandbox.
auto_approve = false
system_prompt = "Keep a clear, direct engineering voice."

[ai.providers.codex]
model = "o4-mini"
auto_approve = false

[ai.providers.my-agent]
protocol = "acp"
command = "my-acp-cli"
args = ["--stdio"]
```

Galley's Auto mode (`auto_approve = true`) means full auto-approval (distinct from provider-specific classifier modes such as Claude's `--permission-mode auto`). For `claude`, setting `auto_approve = false` uses `--permission-mode acceptEdits`, while `auto_approve = true` uses `--permission-mode bypassPermissions`. For `codex`, `auto_approve = false` uses `--sandbox workspace-write` on the first turn and `-c sandbox_mode="workspace-write"` on resumed turns, while `auto_approve = true` passes `--dangerously-bypass-approvals-and-sandbox`. ACP providers (`agy`, `opencode`, and custom ACP servers) surface interactive permission prompts (`[y]` allow once, `[a]` always if offered, `[A]` turn on Auto mode, `[n]` reject) when `auto_approve = false`, and auto-approve every request when `auto_approve = true`. Setting `[ai.providers.<name>].auto_approve` overrides the top-level setting for that provider.

## Keybindings

| Key | Action |
| --- | --- |
| `j` / `k` / `↑` / `↓` | Move selection or scroll preview |
| `PgUp` / `PgDn` / `g` | Page scroll preview or jump to top |
| `Tab` / `Shift+Tab` | Cycle focus across Posts, Preview, and AI |
| `s` | Switch to the next collection |
| `/` | Filter posts by title, slug, or tag |
| `n` | New post (schema form and starter template) |
| `m` | Edit frontmatter metadata (`Ctrl+s` save, `Ctrl+e` save and open `$EDITOR`) |
| `i` | Edit post inline inside Galley (`Ctrl+s` save, `Esc` cancel) |
| `e` / `Enter` | Open post in `$EDITOR` |
| `r` | Toggle Rendered / Raw Markdown |
| `o` | Open current post in default browser (auto-starts dev server) |
| `p` | Start or stop local dev server |
| `L` | View dev server logs |
| `c` | Open Git Publish modal (`Space` toggle files, `r` refresh, `Tab` edit message, `Enter` commit and push, `Ctrl+s` commit only) |
| `a` | Toggle and focus AI chat drawer (`Esc` closes even while thinking) |
| `Ctrl+y` | Toggle AI Auto mode for the active provider (`A` also works on permission prompts) |
| `Ctrl+x` (in chat) | Stop an active AI turn |
| `P` / `Ctrl+p` | Open AI provider, model, and auto-approve picker (`Space` marks providers, `a` toggles all, `Ctrl+s` saves all) |
| `v` | View unified diff hunks of AI edits |
| `u` | Revert last AI turn (with confirmation) |
| `Ctrl+r` / `F5` (in chat) | Reset AI session or reconnect provider |
| `d` | Move selected post to `.galley/trash/` |
| `T` | Open Trash manager (`Enter`/`r` restore, `d` delete forever, `X` empty trash) |
| `?` | Show keybinding help |
| `q` / `Ctrl+c` | Quit cleanly |

## License

[MIT](LICENSE)
