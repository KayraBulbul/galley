use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

pub const CONFIG_FILENAME: &str = "galley.toml";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GalleyConfig {
    pub site: SiteConfig,
    #[serde(default)]
    pub frontmatter: FrontmatterConfig,
    #[serde(default)]
    pub template: TemplateConfig,
    #[serde(default)]
    pub preview: PreviewConfig,
    #[serde(default)]
    pub ai: AiConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SiteConfig {
    pub name: String,
    pub content_dir: String,
    #[serde(default = "default_extension")]
    pub extension: String,
    #[serde(default = "default_sort_by")]
    pub sort_by: String,
    #[serde(default = "default_true")]
    pub sort_desc: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrontmatterConfig {
    #[serde(default)]
    pub format: FrontmatterFormat,
    #[serde(default)]
    pub quote_strings: QuoteMode,
    #[serde(default = "default_fields")]
    pub fields: Vec<FieldSpec>,
}

impl Default for FrontmatterConfig {
    fn default() -> Self {
        Self {
            format: FrontmatterFormat::Yaml,
            quote_strings: QuoteMode::Auto,
            fields: default_fields(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FrontmatterFormat {
    #[default]
    Yaml,
    Toml,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QuoteMode {
    /// Quote YAML strings automatically when they contain YAML-special syntax.
    #[default]
    Auto,
    /// Never add quotes around YAML strings (for simple hand-rolled frontmatter parsers).
    Never,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FieldSpec {
    pub name: String,
    #[serde(default)]
    pub kind: FieldKind,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub default: Option<String>,
    #[serde(default)]
    pub style: ListStyle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FieldKind {
    #[default]
    String,
    Date,
    List,
    Bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ListStyle {
    #[default]
    Csv,
    YamlArray,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TemplateConfig {
    #[serde(default = "default_template_body")]
    pub body: String,
}

impl Default for TemplateConfig {
    fn default() -> Self {
        Self {
            body: default_template_body(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreviewConfig {
    #[serde(default = "default_preview_command")]
    pub command: String,
    #[serde(default = "default_preview_url")]
    pub url: String,
    #[serde(default = "default_port")]
    pub default_port: u16,
    #[serde(default)]
    pub port_regex: Option<String>,
}

impl Default for PreviewConfig {
    fn default() -> Self {
        Self {
            command: default_preview_command(),
            url: default_preview_url(),
            default_port: default_port(),
            port_regex: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderProtocol {
    #[default]
    Acp,
    ClaudeStreamJson,
    CodexJsonl,
}

impl ProviderProtocol {
    pub fn label(self) -> &'static str {
        match self {
            ProviderProtocol::Acp => "ACP",
            ProviderProtocol::ClaudeStreamJson => "stream-json",
            ProviderProtocol::CodexJsonl => "exec-jsonl",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderOverride {
    #[serde(default)]
    pub protocol: Option<ProviderProtocol>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Option<Vec<String>>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub auth_method: Option<String>,
    #[serde(default)]
    pub auto_approve: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct ResolvedProvider {
    pub id: String,
    pub display_name: String,
    pub protocol: ProviderProtocol,
    pub command: String,
    pub args: Vec<String>,
    pub model: Option<String>,
    pub auth_method: Option<String>,
    pub auto_approve: bool,
    pub system_prompt: Option<String>,
    pub installed: bool,
}

pub const BUILTIN_PROVIDERS: &[&str] = &["agy", "claude", "codex", "opencode"];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AiConfig {
    #[serde(default = "default_harness")]
    pub harness: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Option<Vec<String>>,
    /// Preferred ACP auth method ID (if omitted or unavailable, galley uses the first method offered by the agent).
    #[serde(default)]
    pub auth_method: Option<String>,
    /// When true, automatically approves ALL agent permission requests (including edits and shell commands).
    #[serde(default)]
    pub auto_approve: bool,
    #[serde(default)]
    pub system_prompt: Option<String>,
    /// Optional per-provider overrides keyed by provider ID (e.g. `[ai.providers.claude]`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub providers: BTreeMap<String, ProviderOverride>,
}

impl Default for AiConfig {
    fn default() -> Self {
        Self {
            harness: default_harness(),
            model: None,
            command: None,
            args: None,
            auth_method: None,
            auto_approve: false,
            system_prompt: None,
            providers: BTreeMap::new(),
        }
    }
}

impl AiConfig {
    /// Resolve the active configured provider into a concrete launch spec.
    pub fn active_provider(&self) -> ResolvedProvider {
        self.resolve_provider(&self.harness)
    }

    /// Resolve a specific provider ID (built-in or custom) merging defaults, top-level config, and per-provider overrides.
    pub fn resolve_provider(&self, id: &str) -> ResolvedProvider {
        let lower = id.to_lowercase();
        let canonical_id = match lower.as_str() {
            "antigravity" => "agy".to_string(),
            "claude-code" => "claude".to_string(),
            _ => lower.clone(),
        };

        let (display_name, default_proto, default_bin, default_args) = match canonical_id.as_str() {
            "agy" => (
                "Antigravity (agy)".to_string(),
                ProviderProtocol::Acp,
                "agy".to_string(),
                vec!["acp".to_string(), "--stdio".to_string()],
            ),
            "claude" => (
                "Claude Code".to_string(),
                ProviderProtocol::ClaudeStreamJson,
                "claude".to_string(),
                Vec::new(),
            ),
            "codex" => (
                "Codex".to_string(),
                ProviderProtocol::CodexJsonl,
                "codex".to_string(),
                Vec::new(),
            ),
            "opencode" => (
                "OpenCode".to_string(),
                ProviderProtocol::Acp,
                "opencode".to_string(),
                vec!["acp".to_string()],
            ),
            other => (
                other.to_string(),
                ProviderProtocol::Acp,
                other.to_string(),
                vec!["acp".to_string()],
            ),
        };

        let ov = self
            .providers
            .get(&canonical_id)
            .or_else(|| self.providers.get(id));
        let is_active = self.harness.eq_ignore_ascii_case(id)
            || self.harness.eq_ignore_ascii_case(&canonical_id);

        let protocol = ov.and_then(|o| o.protocol).unwrap_or(default_proto);
        let command = ov
            .and_then(|o| o.command.clone())
            .or_else(|| if is_active { self.command.clone() } else { None })
            .unwrap_or(default_bin);
        let args = ov
            .and_then(|o| o.args.clone())
            .or_else(|| if is_active { self.args.clone() } else { None })
            .unwrap_or(default_args);
        let model = ov
            .and_then(|o| o.model.clone())
            .or_else(|| if is_active { self.model.clone() } else { None })
            .filter(|m| !m.trim().is_empty());
        let auth_method = ov
            .and_then(|o| o.auth_method.clone())
            .or_else(|| self.auth_method.clone());
        let auto_approve = ov
            .and_then(|o| o.auto_approve)
            .unwrap_or(self.auto_approve);
        let installed = is_command_on_path(&command);

        ResolvedProvider {
            id: canonical_id,
            display_name,
            protocol,
            command,
            args,
            model,
            auth_method,
            auto_approve,
            system_prompt: self.system_prompt.clone(),
            installed,
        }
    }

    /// List all selectable providers (built-ins in order, plus any custom configured providers).
    pub fn list_providers(&self) -> Vec<ResolvedProvider> {
        let mut ids: Vec<String> = BUILTIN_PROVIDERS.iter().map(|s| (*s).to_string()).collect();
        for key in self.providers.keys() {
            let lower = key.to_lowercase();
            if !ids.iter().any(|existing| existing == &lower) {
                ids.push(key.clone());
            }
        }
        let active_lower = self.harness.to_lowercase();
        let active_canon = match active_lower.as_str() {
            "antigravity" => "agy".to_string(),
            "claude-code" => "claude".to_string(),
            other => other.to_string(),
        };
        if !ids.iter().any(|existing| existing == &active_canon) {
            ids.push(self.harness.clone());
        }
        ids.into_iter().map(|id| self.resolve_provider(&id)).collect()
    }

    /// Update the active provider and optional model override in-memory (and in `providers` map).
    pub fn set_active_provider(&mut self, id: &str, model: Option<String>) {
        let normalized = model
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty());
        self.harness = id.to_string();
        self.model = normalized.clone();
        // Clear top-level command/args if switching away from a custom top-level override
        if BUILTIN_PROVIDERS.contains(&id) {
            self.command = None;
            self.args = None;
        }
        if let Some(m) = normalized {
            self.providers.entry(id.to_string()).or_default().model = Some(m);
        } else if let Some(ov) = self.providers.get_mut(id) {
            ov.model = None;
        }
    }

    /// Legacy helper delegating to `active_provider()`.
    pub fn resolved_command(&self) -> (String, Vec<String>) {
        let p = self.active_provider();
        (p.command, p.args)
    }
}

/// Check whether an executable exists on `PATH` (or at an explicit path) without spawning a subprocess.
pub fn is_command_on_path(bin: &str) -> bool {
    let p = Path::new(bin);
    if p.components().count() > 1 {
        return is_executable_file(p);
    }
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(bin);
        if is_executable_file(&candidate) {
            return true;
        }
    }
    false
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn default_extension() -> String {
    "md".to_string()
}

fn default_sort_by() -> String {
    "date".to_string()
}

fn default_true() -> bool {
    true
}

fn default_preview_command() -> String {
    "npm run dev".to_string()
}

fn default_preview_url() -> String {
    "http://localhost:{port}/posts/{slug}".to_string()
}

fn default_port() -> u16 {
    5173
}

fn default_harness() -> String {
    "agy".to_string()
}

fn default_template_body() -> String {
    "## {title}\n\n## What I changed\n\n\n## What I learned\n\n\n## Next steps\n\n".to_string()
}

fn default_fields() -> Vec<FieldSpec> {
    vec![
        FieldSpec {
            name: "title".to_string(),
            kind: FieldKind::String,
            required: true,
            default: None,
            style: ListStyle::Csv,
        },
        FieldSpec {
            name: "date".to_string(),
            kind: FieldKind::Date,
            required: true,
            default: Some("today".to_string()),
            style: ListStyle::Csv,
        },
        FieldSpec {
            name: "description".to_string(),
            kind: FieldKind::String,
            required: false,
            default: None,
            style: ListStyle::Csv,
        },
        FieldSpec {
            name: "tags".to_string(),
            kind: FieldKind::List,
            required: false,
            default: None,
            style: ListStyle::Csv,
        },
    ]
}

#[derive(Debug, Clone)]
pub struct LoadedProject {
    pub root: PathBuf,
    #[allow(dead_code)]
    pub config_path: PathBuf,
    pub config: GalleyConfig,
}

impl LoadedProject {
    pub fn content_path(&self) -> PathBuf {
        self.root.join(&self.config.site.content_dir)
    }

    pub fn preview_url_for(&self, slug: &str, port: u16) -> String {
        self.config
            .preview
            .url
            .replace("{port}", &port.to_string())
            .replace("{slug}", slug)
    }
}

/// Walk up from `start_dir` looking for `galley.toml`.
pub fn find_config(start_dir: &Path) -> Option<PathBuf> {
    let mut current = fs::canonicalize(start_dir).unwrap_or_else(|_| start_dir.to_path_buf());
    loop {
        let candidate = current.join(CONFIG_FILENAME);
        if candidate.is_file() {
            return Some(candidate);
        }
        if !current.pop() {
            return None;
        }
    }
}

pub fn load_project(start_dir: &Path) -> Result<LoadedProject> {
    let config_path = find_config(start_dir).with_context(|| {
        format!(
            "No {CONFIG_FILENAME} found in {} or any parent directory.\nRun `galley init` in your site repository to generate one.",
            start_dir.display()
        )
    })?;

    let raw = fs::read_to_string(&config_path)
        .with_context(|| format!("Failed to read {}", config_path.display()))?;
    let config: GalleyConfig = toml::from_str(&raw)
        .with_context(|| format!("Failed to parse {}", config_path.display()))?;

    validate_config(&config)?;

    let root = config_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();

    Ok(LoadedProject {
        root,
        config_path,
        config,
    })
}

pub fn validate_config(config: &GalleyConfig) -> Result<()> {
    if config.site.content_dir.trim().is_empty() {
        bail!("site.content_dir cannot be empty");
    }
    let ext = config.site.extension.trim_start_matches('.');
    if ext.is_empty() || !ext.chars().all(|c| c.is_ascii_alphanumeric()) {
        bail!(
            "site.extension must be an alphanumeric file extension (e.g. 'md' or 'mdx'), got '{}'",
            config.site.extension
        );
    }
    let mut seen = BTreeSet::new();
    for field in &config.frontmatter.fields {
        let name = field.name.as_str();
        if name.trim().is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            bail!(
                "frontmatter field name '{}' must contain only ASCII letters, digits, '_' or '-'",
                field.name
            );
        }
        if !seen.insert(name) {
            bail!("duplicate frontmatter field: {}", field.name);
        }
    }
    if let Some(re) = &config.preview.port_regex {
        let compiled =
            regex::Regex::new(re).with_context(|| format!("invalid preview.port_regex: {re}"))?;
        if compiled.captures_len() < 2 {
            bail!(
                "preview.port_regex must contain a capture group for the port number, e.g. `localhost:(\\d+)`"
            );
        }
    }
    Ok(())
}

/// Inspect a site repository and synthesize a sensible `galley.toml`.
pub fn detect_config(root: &Path) -> GalleyConfig {
    let canonical = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let site_name = canonical
        .file_name()
        .and_then(|n| n.to_str())
        .map(title_case_slug)
        .unwrap_or_else(|| "My Site".to_string());

    let content_candidates = [
        "src/content/posts",
        "src/content/blog",
        "src/content/devlog",
        "content/posts",
        "content/blog",
        "content/devlog",
        "posts",
        "_posts",
        "src/posts",
        "content",
    ];

    let content_dir = content_candidates
        .iter()
        .find(|&&rel| {
            let p = canonical.join(rel);
            p.is_dir() && (rel != "content" || has_markdown_samples(&p))
        })
        .copied()
        .unwrap_or("src/content/posts")
        .to_string();

    let (format, quote_strings, extension, fields) = infer_frontmatter(&canonical.join(&content_dir));
    let (preview_command, default_port, url) = infer_preview(&canonical, &content_dir);

    GalleyConfig {
        site: SiteConfig {
            name: site_name,
            content_dir,
            extension,
            sort_by: "date".to_string(),
            sort_desc: true,
        },
        frontmatter: FrontmatterConfig {
            format,
            quote_strings,
            fields,
        },
        template: TemplateConfig::default(),
        preview: PreviewConfig {
            command: preview_command,
            url,
            default_port,
            port_regex: None,
        },
        ai: AiConfig::default(),
    }
}

pub fn write_config(path: &Path, config: &GalleyConfig) -> Result<()> {
    let toml_body = toml::to_string_pretty(config).context("Failed to serialize galley.toml")?;
    let content = format!("# Galley configuration\n\n{toml_body}");
    crate::content::write_file_atomic(path, &content)
        .with_context(|| format!("Failed to write {}", path.display()))?;
    Ok(())
}

fn title_case_slug(s: &str) -> String {
    s.split(['-', '_', ' '])
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn collect_sample_files(content_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(content_dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();

    let mut samples = Vec::new();
    for p in paths {
        if p.is_file() {
            if matches!(
                p.extension().and_then(|e| e.to_str()),
                Some("md" | "mdx" | "markdown")
            ) {
                samples.push(p);
            }
        } else if p.is_dir() {
            // Inspect first-level page bundles (`my-post/index.md` or `index.mdx`)
            for idx_name in ["index.md", "index.mdx"] {
                let candidate = p.join(idx_name);
                if candidate.is_file() {
                    samples.push(candidate);
                    break;
                }
            }
        }
    }
    samples
}

fn has_markdown_samples(dir: &Path) -> bool {
    !collect_sample_files(dir).is_empty()
}

fn infer_frontmatter(
    content_dir: &Path,
) -> (FrontmatterFormat, QuoteMode, String, Vec<FieldSpec>) {
    let samples = collect_sample_files(content_dir);
    let detected_ext = samples
        .first()
        .and_then(|p| p.extension())
        .and_then(|e| e.to_str())
        .unwrap_or("md")
        .to_string();

    for path in samples {
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let normalized = raw
            .strip_prefix('\u{feff}')
            .unwrap_or(&raw)
            .replace("\r\n", "\n");
        let (format, delim) = if normalized.starts_with("+++\n") {
            (FrontmatterFormat::Toml, "+++")
        } else if normalized.starts_with("---\n") {
            (FrontmatterFormat::Yaml, "---")
        } else {
            continue;
        };

        let lines: Vec<&str> = normalized.lines().collect();
        let Some(end_rel) = lines
            .iter()
            .skip(1)
            .position(|l| l.trim_end() == delim)
        else {
            continue;
        };
        let fm_lines = &lines[1..end_rel + 1];

        let mut fields = Vec::new();
        let mut seen = BTreeSet::new();
        let mut saw_quoted_yaml = false;
        let mut saw_unquoted_colon_in_yaml = false;

        for &raw_line in fm_lines {
            // For TOML, stop once a `[table]` section begins (e.g. Zola `[taxonomies]` / `[extra]`)
            if format == FrontmatterFormat::Toml && raw_line.trim_start().starts_with('[') {
                break;
            }
            // Skip indented/nested YAML lines, list items, comments, and blank lines.
            if raw_line.starts_with(' ') || raw_line.starts_with('\t') {
                continue;
            }
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with('-') {
                continue;
            }

            let sep = if format == FrontmatterFormat::Toml {
                '='
            } else {
                ':'
            };
            let Some((k, v)) = line.split_once(sep) else {
                continue;
            };
            let key = k.trim().trim_matches(['"', '\'']).to_string();
            if key.is_empty()
                || !key
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                || !seen.insert(key.clone())
            {
                continue;
            }
            let val = v.trim();

            if format == FrontmatterFormat::Yaml && !val.is_empty() {
                if (val.starts_with('"') && val.ends_with('"'))
                    || (val.starts_with('\'') && val.ends_with('\''))
                {
                    saw_quoted_yaml = true;
                } else if val.contains(": ") {
                    saw_unquoted_colon_in_yaml = true;
                }
            }

            let is_block_scalar = format == FrontmatterFormat::Yaml
                && matches!(val, ">" | "|" | ">-" | "|-" | ">+" | "|+");

            let is_date_key = matches!(
                key.as_str(),
                "date" | "pubDate" | "pub_date" | "published_at" | "created_at" | "updated_at"
            ) || looks_like_iso_date(val.trim_matches(['"', '\'']));

            let (kind, default, style) = if is_date_key {
                (FieldKind::Date, Some("today".to_string()), ListStyle::Csv)
            } else if is_block_scalar {
                (FieldKind::String, None, ListStyle::Csv)
            } else if key == "tags" || key == "categories" || (val.starts_with('[') && val.ends_with(']')) {
                let style = if val.starts_with('[') || val.is_empty() {
                    ListStyle::YamlArray
                } else {
                    ListStyle::Csv
                };
                (FieldKind::List, None, style)
            } else if val == "true" || val == "false" {
                // Default booleans to false unless explicitly configured later (avoid defaulting `draft = true`)
                (FieldKind::Bool, Some("false".to_string()), ListStyle::Csv)
            } else if val.is_empty() {
                // Unknown empty root is likely a nested YAML mapping (e.g. `author:`), skip it.
                continue;
            } else {
                (FieldKind::String, None, ListStyle::Csv)
            };

            fields.push(FieldSpec {
                required: key == "title" || key == "date" || key == "pubDate",
                name: key,
                kind,
                default,
                style,
            });
        }

        if !fields.is_empty() {
            let quote_mode = if format == FrontmatterFormat::Yaml
                && saw_unquoted_colon_in_yaml
                && !saw_quoted_yaml
            {
                QuoteMode::Never
            } else {
                QuoteMode::Auto
            };
            return (format, quote_mode, detected_ext, fields);
        }
    }

    (
        FrontmatterFormat::Yaml,
        QuoteMode::Auto,
        detected_ext,
        default_fields(),
    )
}

fn looks_like_iso_date(s: &str) -> bool {
    let prefix = s.get(..10).unwrap_or(s);
    prefix.len() == 10 && chrono::NaiveDate::parse_from_str(prefix, "%Y-%m-%d").is_ok()
}

fn infer_preview(root: &Path, content_dir: &str) -> (String, u16, String) {
    let route_prefix = detect_route_prefix(root, content_dir);

    let pkg_path = root.join("package.json");
    if let Ok(raw) = fs::read_to_string(&pkg_path) {
        let pm = if root.join("bun.lock").exists() || root.join("bun.lockb").exists() {
            "bun run dev"
        } else if root.join("pnpm-lock.yaml").exists() {
            "pnpm dev"
        } else {
            "npm run dev"
        };

        let port = if raw.contains("\"astro\"") {
            4321
        } else if raw.contains("\"next\"") {
            3000
        } else {
            5173
        };

        return (
            pm.to_string(),
            port,
            format!("http://localhost:{{port}}/{route_prefix}/{{slug}}"),
        );
    }

    if root.join("hugo.toml").exists() || root.join("hugo.yaml").exists() {
        return (
            "hugo server -D".to_string(),
            1313,
            format!("http://localhost:{{port}}/{route_prefix}/{{slug}}"),
        );
    }

    // Distinguish Hugo vs Zola when `config.toml` is present
    if let Ok(cfg_raw) = fs::read_to_string(root.join("config.toml"))
        && root.join("content").is_dir()
    {
        if cfg_raw.contains("base_url") {
            return (
                "zola serve".to_string(),
                1111,
                format!("http://localhost:{{port}}/{route_prefix}/{{slug}}"),
            );
        } else if cfg_raw.contains("baseURL") {
            return (
                "hugo server -D".to_string(),
                1313,
                format!("http://localhost:{{port}}/{route_prefix}/{{slug}}"),
            );
        }
    }

    (
        "npm run dev".to_string(),
        5173,
        format!("http://localhost:{{port}}/{route_prefix}/{{slug}}"),
    )
}

fn detect_route_prefix(root: &Path, content_dir: &str) -> String {
    for candidate in ["src/App.tsx", "src/App.jsx", "src/routes.tsx"] {
        if let Ok(src) = fs::read_to_string(root.join(candidate)) {
            for prefix in ["devlog", "blog", "posts", "notes", "writing"] {
                if src.contains(&format!("/{prefix}/:slug")) {
                    return prefix.to_string();
                }
            }
        }
    }

    if content_dir.contains("devlog") {
        "devlog".to_string()
    } else if content_dir.contains("blog") {
        "blog".to_string()
    } else {
        "posts".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_harness_defaults_and_overrides() {
        let mut ai = AiConfig::default();
        let (cmd, args) = ai.resolved_command();
        assert_eq!(cmd, "agy");
        assert_eq!(args, vec!["acp", "--stdio"]);

        let claude = ai.resolve_provider("claude");
        assert_eq!(claude.protocol, ProviderProtocol::ClaudeStreamJson);
        assert_eq!(claude.command, "claude");

        let codex = ai.resolve_provider("codex");
        assert_eq!(codex.protocol, ProviderProtocol::CodexJsonl);
        assert_eq!(codex.command, "codex");

        let opencode = ai.resolve_provider("opencode");
        assert_eq!(opencode.protocol, ProviderProtocol::Acp);
        assert_eq!(opencode.args, vec!["acp"]);

        ai.set_active_provider("claude", Some("sonnet".to_string()));
        let active = ai.active_provider();
        assert_eq!(active.id, "claude");
        assert_eq!(active.model.as_deref(), Some("sonnet"));
        assert_eq!(ai.list_providers().len(), 4);
    }

    #[test]
    fn validates_duplicate_fields_extensions_and_port_regex() {
        let mut cfg = detect_config(Path::new("/tmp/nonexistent-site"));
        cfg.frontmatter
            .fields
            .push(cfg.frontmatter.fields[0].clone());
        assert!(validate_config(&cfg).is_err());

        let mut cfg2 = detect_config(Path::new("/tmp/nonexistent-site"));
        cfg2.site.extension = "../evil".to_string();
        assert!(validate_config(&cfg2).is_err());
        cfg2.site.extension = "mdx".to_string();

        cfg2.preview.port_regex = Some("localhost:\\d+".to_string());
        assert!(validate_config(&cfg2).is_err());

        cfg2.preview.port_regex = Some("localhost:(\\d+)".to_string());
        assert!(validate_config(&cfg2).is_ok());
    }
}
