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

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedProvider {
    pub id: String,
    pub display_name: String,
    pub protocol: ProviderProtocol,
    pub command: String,
    pub args: Vec<String>,
    pub model: Option<String>,
    pub auth_method: Option<String>,
    pub auto_approve: bool,
    pub installed: bool,
}

pub const BUILTIN_PROVIDERS: &[&str] = &["agy", "claude", "codex", "opencode"];

/// Canonicalize a provider ID or known alias (lowercase, trimmed).
pub fn canonical_provider_id(id: &str) -> String {
    let lower = id.trim().to_lowercase();
    match lower.as_str() {
        "antigravity" => "agy".to_string(),
        "claude-code" => "claude".to_string(),
        _ => lower,
    }
}

/// Controls how `set_active_provider` treats the target provider's model override.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelUpdate {
    /// Leave the provider's configured model untouched (e.g., `--provider X` with no `--model`).
    Keep,
    /// Explicitly set a model override, or clear it when `None`.
    Set(Option<String>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
        let canonical_id = canonical_provider_id(id);
        let matched_override = self.find_provider_override(&canonical_id);
        let is_active = canonical_provider_id(&self.harness) == canonical_id;
        let custom_display = matched_override
            .map(|(k, _)| k.to_string())
            .or_else(|| {
                if is_active && !self.harness.trim().is_empty() {
                    Some(self.harness.trim().to_string())
                } else {
                    None
                }
            })
            .unwrap_or_else(|| {
                let trimmed = id.trim();
                if trimmed.is_empty() {
                    canonical_id.clone()
                } else {
                    trimmed.to_string()
                }
            });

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
            _ => (
                custom_display.clone(),
                ProviderProtocol::Acp,
                custom_display,
                vec!["acp".to_string()],
            ),
        };

        let ov = matched_override.map(|(_, v)| v);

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
            installed,
        }
    }

    fn find_provider_override(&self, canonical_id: &str) -> Option<(&str, &ProviderOverride)> {
        if let Some((k, v)) = self.providers.get_key_value(canonical_id) {
            return Some((k.as_str(), v));
        }
        self.providers
            .iter()
            .find(|(k, _)| canonical_provider_id(k) == canonical_id)
            .map(|(k, v)| (k.as_str(), v))
    }

    fn existing_provider_key(&self, canonical_id: &str) -> Option<String> {
        if self.providers.contains_key(canonical_id) {
            return Some(canonical_id.to_string());
        }
        self.providers
            .keys()
            .find(|k| canonical_provider_id(k) == canonical_id)
            .cloned()
    }

    fn preferred_provider_key(&self, raw_id: &str, canonical_id: &str) -> String {
        if let Some(existing) = self.existing_provider_key(canonical_id) {
            return existing;
        }
        if BUILTIN_PROVIDERS.contains(&canonical_id) {
            return canonical_id.to_string();
        }
        if canonical_provider_id(&self.harness) == canonical_id && !self.harness.trim().is_empty() {
            return self.harness.trim().to_string();
        }
        let trimmed = raw_id.trim();
        if !trimmed.is_empty() {
            trimmed.to_string()
        } else {
            canonical_id.to_string()
        }
    }

    /// List all selectable providers (built-ins in order, plus any custom configured providers).
    pub fn list_providers(&self) -> Vec<ResolvedProvider> {
        let mut entries: Vec<(String, String)> = BUILTIN_PROVIDERS
            .iter()
            .map(|s| ((*s).to_string(), (*s).to_string()))
            .collect();
        for key in self.providers.keys() {
            let canon = canonical_provider_id(key);
            if !entries.iter().any(|(c, _)| c == &canon) {
                entries.push((canon, key.clone()));
            }
        }
        let active_canon = canonical_provider_id(&self.harness);
        if !entries.iter().any(|(c, _)| c == &active_canon) {
            entries.push((active_canon, self.harness.trim().to_string()));
        }
        entries
            .into_iter()
            .map(|(_, id)| self.resolve_provider(&id))
            .collect()
    }

    /// Update the active provider and optionally update its model override without losing
    /// per-provider or top-level overrides from the previous provider.
    pub fn set_active_provider(&mut self, id: &str, model_update: ModelUpdate) {
        let old_canon = canonical_provider_id(&self.harness);
        let new_canon = canonical_provider_id(id);

        if old_canon != new_canon {
            // Migrate any top-level command/args/model onto the previous provider so switching away
            // neither loses the old provider's settings nor leaks them to the new provider.
            if self.command.is_some() || self.args.is_some() || self.model.is_some() {
                let old_key = self.preferred_provider_key(&self.harness, &old_canon);
                let entry = self.providers.entry(old_key).or_default();
                if entry.command.is_none() {
                    entry.command = self.command.take();
                } else {
                    self.command = None;
                }
                if entry.args.is_none() {
                    entry.args = self.args.take();
                } else {
                    self.args = None;
                }
                if entry.model.is_none() {
                    entry.model = self.model.take();
                } else {
                    self.model = None;
                }
            }
            self.harness = self.preferred_provider_key(id, &new_canon);
        }

        match model_update {
            ModelUpdate::Keep => {}
            ModelUpdate::Set(raw) => {
                let normalized = raw
                    .map(|m| m.trim().to_string())
                    .filter(|m| !m.is_empty());
                self.model = None;
                if let Some(m) = normalized {
                    let target_key = self.preferred_provider_key(id, &new_canon);
                    self.providers.entry(target_key).or_default().model = Some(m);
                } else if let Some(target_key) = self.existing_provider_key(&new_canon) {
                    let remove_empty = if let Some(ov) = self.providers.get_mut(&target_key) {
                        ov.model = None;
                        is_override_empty(ov)
                    } else {
                        false
                    };
                    if remove_empty {
                        self.providers.remove(&target_key);
                    }
                }
            }
        }
    }

    /// Set the effective `auto_approve` mode for a specific provider.
    /// Does nothing when the effective value is already `enabled` (preserving explicit
    /// `auto_approve = false` overrides), and preserves original provider key casing.
    pub fn set_provider_auto_approve(&mut self, id: &str, enabled: bool) {
        let canon = canonical_provider_id(id);
        if self.resolve_provider(&canon).auto_approve == enabled {
            return;
        }
        let key = self.preferred_provider_key(id, &canon);
        self.providers.entry(key).or_default().auto_approve = Some(enabled);
    }

    /// Set `auto_approve` for all providers (used for session-only CLI `--auto`), clearing
    /// per-provider overrides in memory so every provider inherits the new setting while
    /// preserving custom provider keys in the picker list.
    pub fn set_all_auto_approve(&mut self, enabled: bool) {
        self.auto_approve = enabled;
        for ov in self.providers.values_mut() {
            ov.auto_approve = None;
        }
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

/// Surgically update only the `[ai]` provider/model settings in an existing `galley.toml`,
/// preserving all comments, formatting, and unrelated sections via `toml_edit`.
pub fn patch_ai_config_in_toml(path: &Path, ai: &AiConfig) -> Result<()> {
    let raw = fs::read_to_string(path)
        .with_context(|| format!("Failed to read {}", path.display()))?;
    let mut doc = raw
        .parse::<toml_edit::DocumentMut>()
        .with_context(|| format!("Failed to parse {} for patching", path.display()))?;

    if !doc.contains_key("ai") {
        doc["ai"] = toml_edit::table();
    }
    let ai_is_inline = doc["ai"].is_inline_table();
    let ai_table = doc["ai"]
        .as_table_like_mut()
        .context("[ai] in galley.toml must be a table")?;

    set_or_remove_str(ai_table, "harness", Some(ai.harness.as_str()));
    set_or_remove_str(ai_table, "model", ai.model.as_deref());
    set_or_remove_str(ai_table, "command", ai.command.as_deref());
    set_or_remove_str_array(ai_table, "args", ai.args.as_deref());
    set_bool_preserving_decor(ai_table, "auto_approve", ai.auto_approve, false);

    let has_any_override = ai.providers.values().any(|ov| !is_override_empty(ov));
    if has_any_override || ai_table.contains_key("providers") {
        if !ai_table.contains_key("providers") {
            let new_item = if ai_is_inline {
                toml_edit::Item::Value(toml_edit::Value::InlineTable(
                    toml_edit::InlineTable::new(),
                ))
            } else {
                let mut tbl = toml_edit::Table::new();
                tbl.set_implicit(true);
                toml_edit::Item::Table(tbl)
            };
            ai_table.insert("providers", new_item);
        }
        let providers_item = ai_table
            .get_mut("providers")
            .context("Failed to access [ai.providers]")?;
        let providers_is_inline = providers_item.is_inline_table();
        let providers_tbl = providers_item
            .as_table_like_mut()
            .context("[ai.providers] in galley.toml must be a table")?;

        let stale_keys: Vec<String> = providers_tbl
            .iter()
            .map(|(k, _)| k.to_string())
            .filter(|k| !ai.providers.contains_key(k))
            .collect();
        for k in stale_keys {
            providers_tbl.remove(&k);
        }

        for (key, ov) in &ai.providers {
            if is_override_empty(ov) {
                providers_tbl.remove(key);
                continue;
            }
            if !providers_tbl.contains_key(key) {
                let entry_item = if providers_is_inline {
                    toml_edit::Item::Value(toml_edit::Value::InlineTable(
                        toml_edit::InlineTable::new(),
                    ))
                } else {
                    toml_edit::table()
                };
                providers_tbl.insert(key, entry_item);
            }
            let entry_tbl = providers_tbl
                .get_mut(key)
                .and_then(|item| item.as_table_like_mut())
                .with_context(|| format!("[ai.providers.{key}] in galley.toml must be a table"))?;

            let proto_str = ov.protocol.map(|p| match p {
                ProviderProtocol::Acp => "acp",
                ProviderProtocol::ClaudeStreamJson => "claude_stream_json",
                ProviderProtocol::CodexJsonl => "codex_jsonl",
            });
            set_or_remove_str(entry_tbl, "protocol", proto_str);
            set_or_remove_str(entry_tbl, "command", ov.command.as_deref());
            set_or_remove_str_array(entry_tbl, "args", ov.args.as_deref());
            set_or_remove_str(entry_tbl, "model", ov.model.as_deref());
            set_or_remove_str(entry_tbl, "auth_method", ov.auth_method.as_deref());
            match ov.auto_approve {
                Some(v) => set_bool_preserving_decor(entry_tbl, "auto_approve", v, true),
                None => {
                    entry_tbl.remove("auto_approve");
                }
            }
        }
        if providers_tbl.is_empty() {
            ai_table.remove("providers");
        }
    }

    let rendered = doc.to_string();
    // Sanity-check that the patched TOML deserializes cleanly and matches the intended AI config.
    let parsed: GalleyConfig = toml::from_str(&rendered)
        .context("Patched galley.toml failed validation; original file left untouched")?;
    validate_config(&parsed)?;
    let mut expected_ai = ai.clone();
    expected_ai.providers.retain(|_, ov| !is_override_empty(ov));
    if parsed.ai != expected_ai {
        anyhow::bail!(
            "Patched galley.toml did not match intended AI settings; original file left untouched"
        );
    }

    crate::content::write_file_atomic(path, &rendered)
        .with_context(|| format!("Failed to write {}", path.display()))?;
    Ok(())
}

fn is_override_empty(ov: &ProviderOverride) -> bool {
    ov.protocol.is_none()
        && ov.command.is_none()
        && ov.args.is_none()
        && ov.model.is_none()
        && ov.auth_method.is_none()
        && ov.auto_approve.is_none()
}

fn set_or_remove_str(table: &mut dyn toml_edit::TableLike, key: &str, value: Option<&str>) {
    match value {
        Some(v) => {
            if let Some(existing) = table.get_mut(key).and_then(|i| i.as_value_mut()) {
                let decor = existing.decor().clone();
                let mut next = toml_edit::Value::from(v);
                *next.decor_mut() = decor;
                *existing = next;
            } else {
                table.insert(key, toml_edit::value(v));
            }
        }
        None => {
            table.remove(key);
        }
    }
}

fn set_bool_preserving_decor(
    table: &mut dyn toml_edit::TableLike,
    key: &str,
    value: bool,
    insert_if_false: bool,
) {
    if let Some(existing) = table.get_mut(key).and_then(|i| i.as_value_mut()) {
        let decor = existing.decor().clone();
        let mut next = toml_edit::Value::from(value);
        *next.decor_mut() = decor;
        *existing = next;
    } else if value || insert_if_false {
        table.insert(key, toml_edit::value(value));
    }
}

fn set_or_remove_str_array(
    table: &mut dyn toml_edit::TableLike,
    key: &str,
    values: Option<&[String]>,
) {
    match values {
        Some(list) => {
            let mut arr = toml_edit::Array::new();
            for item in list {
                arr.push(item.as_str());
            }
            table.insert(key, toml_edit::value(arr));
        }
        None => {
            table.remove(key);
        }
    }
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
        let agy = ai.active_provider();
        assert_eq!(agy.command, "agy");
        assert_eq!(agy.args, vec!["acp", "--stdio"]);

        let claude = ai.resolve_provider("claude");
        assert_eq!(claude.protocol, ProviderProtocol::ClaudeStreamJson);
        assert_eq!(claude.command, "claude");

        let codex = ai.resolve_provider("codex");
        assert_eq!(codex.protocol, ProviderProtocol::CodexJsonl);
        assert_eq!(codex.command, "codex");

        let opencode = ai.resolve_provider("opencode");
        assert_eq!(opencode.protocol, ProviderProtocol::Acp);
        assert_eq!(opencode.args, vec!["acp"]);

        ai.set_active_provider("claude", ModelUpdate::Set(Some("sonnet".to_string())));
        let active = ai.active_provider();
        assert_eq!(active.id, "claude");
        assert_eq!(active.model.as_deref(), Some("sonnet"));
        assert_eq!(ai.list_providers().len(), 4);
    }

    #[test]
    fn switching_providers_preserves_models_commands_and_handles_case_aliases() {
        // M1: --provider claude without --model must preserve [ai.providers.claude].model
        let mut ai = AiConfig::default();
        ai.providers.insert(
            "claude".to_string(),
            ProviderOverride {
                model: Some("opus".to_string()),
                ..Default::default()
            },
        );
        ai.set_active_provider("claude", ModelUpdate::Keep);
        assert_eq!(ai.active_provider().model.as_deref(), Some("opus"));

        // M2a: --model alone must preserve top-level command
        let mut ai2 = AiConfig {
            harness: "agy".to_string(),
            command: Some("/opt/agy-nightly".to_string()),
            ..Default::default()
        };
        ai2.set_active_provider("agy", ModelUpdate::Set(Some("fast".to_string())));
        assert_eq!(ai2.active_provider().command, "/opt/agy-nightly");
        assert_eq!(ai2.active_provider().model.as_deref(), Some("fast"));

        // M2b: switching away and back preserves previous provider's top-level model & command
        ai2.set_active_provider("codex", ModelUpdate::Keep);
        assert_eq!(ai2.active_provider().command, "codex");
        assert_eq!(ai2.active_provider().model, None);
        ai2.set_active_provider("agy", ModelUpdate::Keep);
        assert_eq!(ai2.active_provider().command, "/opt/agy-nightly");
        assert_eq!(ai2.active_provider().model.as_deref(), Some("fast"));

        // M2c: switching from custom top-level args to another custom provider does not leak args
        let mut ai3 = AiConfig {
            harness: "mock".to_string(),
            args: Some(vec!["x.py".to_string()]),
            ..Default::default()
        };
        ai3.providers.insert(
            "other".to_string(),
            ProviderOverride {
                command: Some("other-cli".to_string()),
                ..Default::default()
            },
        );
        ai3.set_active_provider("other", ModelUpdate::Keep);
        assert_eq!(ai3.active_provider().command, "other-cli");
        assert_eq!(ai3.active_provider().args, vec!["acp"]);

        // L1: mixed-case custom key and alias deduplication
        let mut ai4 = AiConfig::default();
        ai4.providers.insert(
            "MyAgent".to_string(),
            ProviderOverride {
                command: Some("/bin/my-agent".to_string()),
                ..Default::default()
            },
        );
        ai4.providers.insert(
            "claude-code".to_string(),
            ProviderOverride {
                model: Some("sonnet".to_string()),
                ..Default::default()
            },
        );
        let list = ai4.list_providers();
        assert_eq!(list.len(), 5, "claude-code alias should not duplicate claude");
        ai4.set_active_provider("myagent", ModelUpdate::Keep);
        assert_eq!(ai4.active_provider().command, "/bin/my-agent");

        // Low 4: mixed-case custom provider with no explicit command preserves original binary casing
        let ai5 = AiConfig {
            harness: "MyAgent".to_string(),
            ..Default::default()
        };
        assert_eq!(ai5.active_provider().command, "MyAgent");
        let mut ai6 = AiConfig::default();
        ai6.providers
            .insert("MyCustomBin".to_string(), ProviderOverride::default());
        assert_eq!(ai6.resolve_provider("mycustombin").command, "MyCustomBin");
    }

    #[test]
    fn patch_ai_config_handles_inline_tables_and_preserves_provider_header_comments() {
        let dir = std::env::temp_dir().join(format!(
            "galley-patch-inline-test-{}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);

        // Case 1: explicit [ai.providers] with inline provider table + header comment
        let path1 = dir.join("inline1.toml");
        let toml1 = r#"[site]
name = "Demo"
content_dir = "posts"

[frontmatter]
format = "yaml"

[[frontmatter.fields]]
name = "title"
kind = "string"

[preview]
command = "npm run dev"
url = "http://localhost:{port}/{slug}"
default_port = 5173

[ai]
harness = "claude"

# providers below
[ai.providers]
claude = { model = "opus" }
"#;
        fs::write(&path1, toml1).unwrap();
        let mut cfg1: GalleyConfig = toml::from_str(toml1).unwrap();
        cfg1.ai
            .set_active_provider("claude", ModelUpdate::Set(Some("sonnet".to_string())));
        patch_ai_config_in_toml(&path1, &cfg1.ai).unwrap();
        let out1 = fs::read_to_string(&path1).unwrap();
        assert!(out1.contains("# providers below"));
        assert!(out1.contains("[ai.providers]"));
        let reloaded1: GalleyConfig = toml::from_str(&out1).unwrap();
        assert_eq!(reloaded1.ai.active_provider().model.as_deref(), Some("sonnet"));

        // Clear model on inline provider table
        cfg1.ai
            .set_active_provider("claude", ModelUpdate::Set(None));
        patch_ai_config_in_toml(&path1, &cfg1.ai).unwrap();
        let reloaded1_cleared: GalleyConfig =
            toml::from_str(&fs::read_to_string(&path1).unwrap()).unwrap();
        assert_eq!(reloaded1_cleared.ai.active_provider().model, None);

        // Case 2: inline `providers = { ... }` table + command migration on provider switch
        let path2 = dir.join("inline2.toml");
        let toml2 = r#"[site]
name = "Demo"
content_dir = "posts"

[frontmatter]
format = "yaml"

[[frontmatter.fields]]
name = "title"
kind = "string"

[preview]
command = "npm run dev"
url = "http://localhost:{port}/{slug}"
default_port = 5173

[ai]
harness = "mock"
command = "/opt/mock-acp"
providers = { claude = { model = "opus" } }
"#;
        fs::write(&path2, toml2).unwrap();
        let mut cfg2: GalleyConfig = toml::from_str(toml2).unwrap();
        cfg2.ai
            .set_active_provider("claude", ModelUpdate::Set(Some("sonnet".to_string())));
        patch_ai_config_in_toml(&path2, &cfg2.ai).unwrap();
        let reloaded2: GalleyConfig =
            toml::from_str(&fs::read_to_string(&path2).unwrap()).unwrap();
        assert_eq!(reloaded2.ai.active_provider().id, "claude");
        assert_eq!(reloaded2.ai.active_provider().model.as_deref(), Some("sonnet"));
        assert_eq!(reloaded2.ai.resolve_provider("mock").command, "/opt/mock-acp");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn patch_ai_config_preserves_comments_and_other_sections() {
        let dir = std::env::temp_dir().join(format!(
            "galley-patch-test-{}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("galley.toml");
        let original = r#"# Site header comment
[site]
name = "Demo"
content_dir = "posts"

[frontmatter]
format = "yaml"

[[frontmatter.fields]]
name = "title"
kind = "string"

[preview]
command = "npm run dev"
url = "http://localhost:{port}/{slug}"
default_port = 5173

[ai]
harness = "agy"
# WARNING: setting auto_approve = true approves ALL agent actions.
auto_approve = false
system_prompt = "Keep it crisp."
"#;
        fs::write(&path, original).unwrap();

        let mut cfg: GalleyConfig = toml::from_str(original).unwrap();
        cfg.ai
            .set_active_provider("claude", ModelUpdate::Set(Some("sonnet".to_string())));
        patch_ai_config_in_toml(&path, &cfg.ai).unwrap();

        let updated = fs::read_to_string(&path).unwrap();
        assert!(updated.contains("# Site header comment"));
        assert!(updated.contains("# WARNING: setting auto_approve = true approves ALL agent actions."));
        assert!(updated.contains("harness = \"claude\""));
        assert!(updated.contains("model = \"sonnet\""));
        assert!(updated.contains("system_prompt = \"Keep it crisp.\""));

        let reloaded: GalleyConfig = toml::from_str(&updated).unwrap();
        assert_eq!(reloaded.ai.active_provider().id, "claude");
        assert_eq!(reloaded.ai.active_provider().model.as_deref(), Some("sonnet"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_approve_helpers_and_toml_patching_preserve_comments() {
        let dir = std::env::temp_dir().join(format!(
            "galley-auto-approve-patch-test-{}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("galley.toml");
        let original = r#"[site]
name = "Demo"
content_dir = "posts"

[frontmatter]
format = "yaml"

[[frontmatter.fields]]
name = "title"
kind = "string"

[preview]
command = "npm run dev"
url = "http://localhost:{port}/{slug}"
default_port = 5173

[ai]
harness = "agy"
# Keep this warning comment!
auto_approve = false

[ai.providers.codex]
# Keep codex sandboxed!
auto_approve = false
"#;
        fs::write(&path, original).unwrap();
        let mut cfg: GalleyConfig = toml::from_str(original).unwrap();

        // M3: saving codex with unchanged auto_approve = false preserves explicit override & comment
        cfg.ai.set_provider_auto_approve("codex", false);
        patch_ai_config_in_toml(&path, &cfg.ai).unwrap();
        let after_codex = fs::read_to_string(&path).unwrap();
        assert!(after_codex.contains("# Keep codex sandboxed!"));
        assert!(after_codex.contains("[ai.providers.codex]"));
        let reloaded_codex: GalleyConfig = toml::from_str(&after_codex).unwrap();
        assert_eq!(
            reloaded_codex.ai.providers.get("codex").and_then(|o| o.auto_approve),
            Some(false)
        );

        // Enable per-provider auto_approve for agy without disturbing codex
        cfg.ai.set_provider_auto_approve("agy", true);
        assert!(cfg.ai.active_provider().auto_approve);
        assert!(!cfg.ai.resolve_provider("codex").auto_approve);
        patch_ai_config_in_toml(&path, &cfg.ai).unwrap();
        let updated = fs::read_to_string(&path).unwrap();
        assert!(updated.contains("# Keep this warning comment!"));
        assert!(updated.contains("# Keep codex sandboxed!"));
        let reloaded: GalleyConfig = toml::from_str(&updated).unwrap();
        assert!(reloaded.ai.active_provider().auto_approve);
        assert_eq!(
            reloaded.ai.providers.get("codex").and_then(|o| o.auto_approve),
            Some(false)
        );

        // Global set_all_auto_approve(true) enables all providers in memory
        let mut session_ai = reloaded.ai.clone();
        session_ai.set_all_auto_approve(true);
        assert!(session_ai.resolve_provider("agy").auto_approve);
        assert!(session_ai.resolve_provider("claude").auto_approve);
        assert!(session_ai.resolve_provider("codex").auto_approve);

        // M5: custom uppercase provider preserves original binary casing across toggles & save
        let path_upper = dir.join("upper.toml");
        let upper_toml = r#"[site]
name = "Demo"
content_dir = "posts"

[frontmatter]
format = "yaml"

[[frontmatter.fields]]
name = "title"
kind = "string"

[preview]
command = "npm run dev"
url = "http://localhost:{port}/{slug}"
default_port = 5173

[ai]
harness = "My-Agent"
"#;
        fs::write(&path_upper, upper_toml).unwrap();
        let mut upper_cfg: GalleyConfig = toml::from_str(upper_toml).unwrap();
        upper_cfg.ai.set_provider_auto_approve("My-Agent", true);
        assert_eq!(upper_cfg.ai.active_provider().command, "My-Agent");
        assert!(upper_cfg.ai.active_provider().auto_approve);
        upper_cfg.ai.set_provider_auto_approve("My-Agent", false);
        assert_eq!(upper_cfg.ai.active_provider().command, "My-Agent");
        assert!(!upper_cfg.ai.active_provider().auto_approve);
        patch_ai_config_in_toml(&path_upper, &upper_cfg.ai).unwrap();
        let upper_reloaded: GalleyConfig =
            toml::from_str(&fs::read_to_string(&path_upper).unwrap()).unwrap();
        assert_eq!(upper_reloaded.ai.active_provider().command, "My-Agent");

        // Inline table + alias (`claude-code`) updates cleanly in place
        let path_alias = dir.join("alias.toml");
        let alias_toml = r#"[site]
name = "Demo"
content_dir = "posts"

[frontmatter]
format = "yaml"

[[frontmatter.fields]]
name = "title"
kind = "string"

[preview]
command = "npm run dev"
url = "http://localhost:{port}/{slug}"
default_port = 5173

[ai]
harness = "claude"
providers = { claude-code = { model = "opus" } }
"#;
        fs::write(&path_alias, alias_toml).unwrap();
        let mut alias_cfg: GalleyConfig = toml::from_str(alias_toml).unwrap();
        alias_cfg.ai.set_provider_auto_approve("claude", true);
        patch_ai_config_in_toml(&path_alias, &alias_cfg.ai).unwrap();
        let alias_reloaded: GalleyConfig =
            toml::from_str(&fs::read_to_string(&path_alias).unwrap()).unwrap();
        assert!(alias_reloaded.ai.active_provider().auto_approve);
        assert_eq!(alias_reloaded.ai.active_provider().model.as_deref(), Some("opus"));

        let _ = fs::remove_dir_all(&dir);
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
