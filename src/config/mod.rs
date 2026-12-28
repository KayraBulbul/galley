use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::mem::swap;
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub collections: Vec<CollectionConfig>,
}

impl GalleyConfig {
    /// Swap the first of `collections` into the top-level settings, which always describe the
    /// collection on screen, and move the previous one to the back of the list.
    pub fn next_collection(&mut self) {
        if self.collections.is_empty() {
            return;
        }
        let mut entry = self.collections.remove(0);
        swap(&mut entry.name, &mut self.site.label);
        swap(&mut entry.content_dir, &mut self.site.content_dir);
        swap(&mut entry.sort_by, &mut self.site.sort_by);
        swap(&mut entry.sort_desc, &mut self.site.sort_desc);
        swap(&mut entry.url, &mut self.preview.url);
        swap(&mut entry.template, &mut self.template.body);
        swap(&mut entry.fields, &mut self.frontmatter.fields);
        self.collections.push(entry);
    }
}

/// Another content folder (e.g. projects next to a devlog) with its own schema, template and URL.
/// It shares the site's file extension, frontmatter format and quoting.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CollectionConfig {
    pub name: String,
    pub content_dir: String,
    #[serde(default = "default_sort_by")]
    pub sort_by: String,
    #[serde(default = "default_true")]
    pub sort_desc: bool,
    pub url: String,
    #[serde(default)]
    pub template: String,
    #[serde(default = "default_fields")]
    pub fields: Vec<FieldSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SiteConfig {
    pub name: String,
    /// What the posts in `content_dir` are called in the sidebar.
    #[serde(default = "default_label")]
    pub label: String,
    pub content_dir: String,
    #[serde(default = "default_extension")]
    pub extension: String,
    #[serde(default = "default_sort_by")]
    pub sort_by: String,
    #[serde(default = "default_true")]
    pub sort_desc: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct FrontmatterConfig {
    pub format: FrontmatterFormat,
    pub quote_strings: QuoteMode,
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
    Number,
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
#[serde(deny_unknown_fields, default)]
pub struct TemplateConfig {
    pub body: String,
}

impl Default for TemplateConfig {
    fn default() -> Self {
        Self {
            body: "## {title}\n\n## What I changed\n\n\n## What I learned\n\n\n## Next steps\n\n"
                .to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct PreviewConfig {
    pub command: String,
    pub url: String,
    pub default_port: u16,
    pub port_regex: Option<String>,
}

impl Default for PreviewConfig {
    fn default() -> Self {
        Self {
            command: "npm run dev".to_string(),
            url: "http://localhost:{port}/posts/{slug}".to_string(),
            default_port: 5173,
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
#[serde(deny_unknown_fields, default)]
pub struct ProviderOverride {
    pub protocol: Option<ProviderProtocol>,
    pub command: Option<String>,
    pub args: Option<Vec<String>>,
    pub model: Option<String>,
    pub auth_method: Option<String>,
    pub auto_approve: Option<bool>,
}

impl ProviderOverride {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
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
#[serde(deny_unknown_fields, default)]
pub struct AiConfig {
    pub harness: String,
    pub model: Option<String>,
    pub command: Option<String>,
    pub args: Option<Vec<String>>,
    /// Preferred ACP auth method ID (if omitted or unavailable, galley uses the first method offered by the agent).
    pub auth_method: Option<String>,
    /// When true, automatically approves ALL agent permission requests (including edits and shell commands).
    pub auto_approve: bool,
    pub system_prompt: Option<String>,
    /// Optional per-provider overrides keyed by provider ID (e.g. `[ai.providers.claude]`).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub providers: BTreeMap<String, ProviderOverride>,
}

impl Default for AiConfig {
    fn default() -> Self {
        Self {
            harness: "agy".to_string(),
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
        let ov = self.find_provider_override(&canonical_id).map(|(_, ov)| ov);
        // Top-level command/args/model settings only apply to the active provider.
        let active = (canonical_provider_id(&self.harness) == canonical_id).then_some(self);

        let builtin = |name: &str, protocol, args: &'static [&'static str]| {
            (name.to_string(), protocol, canonical_id.clone(), args)
        };
        let (display_name, default_protocol, default_command, default_args) =
            match canonical_id.as_str() {
                "agy" => builtin(
                    "Antigravity (agy)",
                    ProviderProtocol::Acp,
                    &["acp", "--stdio"],
                ),
                "claude" => builtin("Claude Code", ProviderProtocol::ClaudeStreamJson, &[]),
                "codex" => builtin("Codex", ProviderProtocol::CodexJsonl, &[]),
                "opencode" => builtin("OpenCode", ProviderProtocol::Acp, &["acp"]),
                _ => {
                    let name = self.preferred_provider_key(id, &canonical_id);
                    (name.clone(), ProviderProtocol::Acp, name, &["acp"][..])
                }
            };

        let protocol = ov.and_then(|o| o.protocol).unwrap_or(default_protocol);
        let command = ov
            .and_then(|o| o.command.clone())
            .or_else(|| active.and_then(|a| a.command.clone()))
            .unwrap_or(default_command);
        let args = ov
            .and_then(|o| o.args.clone())
            .or_else(|| active.and_then(|a| a.args.clone()))
            .unwrap_or_else(|| default_args.iter().map(|arg| arg.to_string()).collect());
        let model = ov
            .and_then(|o| o.model.clone())
            .or_else(|| active.and_then(|a| a.model.clone()))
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

    /// Find a provider's override entry, whether it is keyed by canonical ID, alias, or other casing.
    fn find_provider_override(&self, canonical_id: &str) -> Option<(&String, &ProviderOverride)> {
        self.providers.get_key_value(canonical_id).or_else(|| {
            self.providers
                .iter()
                .find(|(key, _)| canonical_provider_id(key) == canonical_id)
        })
    }

    /// The `providers` key to use for a provider: an existing entry's key, else the canonical ID for
    /// built-ins, else a custom provider's name in the casing the user wrote it.
    fn preferred_provider_key(&self, raw_id: &str, canonical_id: &str) -> String {
        if let Some((existing, _)) = self.find_provider_override(canonical_id) {
            existing.clone()
        } else if BUILTIN_PROVIDERS.contains(&canonical_id) {
            canonical_id.to_string()
        } else if canonical_provider_id(&self.harness) == canonical_id {
            self.harness.trim().to_string()
        } else {
            raw_id.trim().to_string()
        }
    }

    /// List all selectable providers (built-ins in order, plus any custom configured providers).
    pub fn list_providers(&self) -> Vec<ResolvedProvider> {
        let mut seen = BTreeSet::new();
        BUILTIN_PROVIDERS
            .iter()
            .copied()
            .chain(self.providers.keys().map(String::as_str))
            .chain([self.harness.as_str()])
            .filter(|id| seen.insert(canonical_provider_id(id)))
            .map(|id| self.resolve_provider(id))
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
                // `.or(..)` is eager, so the top-level value is cleared even when the override wins.
                entry.command = entry.command.take().or(self.command.take());
                entry.args = entry.args.take().or(self.args.take());
                entry.model = entry.model.take().or(self.model.take());
            }
            self.harness = self.preferred_provider_key(id, &new_canon);
        }

        if let ModelUpdate::Set(raw) = model_update {
            self.model = None;
            let key = self.preferred_provider_key(id, &new_canon);
            let normalized = raw.map(|m| m.trim().to_string()).filter(|m| !m.is_empty());
            if normalized.is_some() {
                self.providers.entry(key).or_default().model = normalized;
            } else if let Some(ov) = self.providers.get_mut(&key) {
                ov.model = None;
                if ov.is_empty() {
                    self.providers.remove(&key);
                }
            }
        }
    }

    /// Set the effective `auto_approve` mode for a specific provider.
    /// Does nothing when the effective value is already `enabled` (preserving explicit
    /// `auto_approve = false` overrides), and preserves original provider key casing.
    pub fn set_provider_auto_approve(&mut self, id: &str, enabled: bool) {
        let canon = canonical_provider_id(id);
        let current = self
            .find_provider_override(&canon)
            .and_then(|(_, ov)| ov.auto_approve)
            .unwrap_or(self.auto_approve);
        if current == enabled {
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
    std::env::var_os("PATH").is_some_and(|path_var| {
        std::env::split_paths(&path_var).any(|dir| is_executable_file(&dir.join(bin)))
    })
}

fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| {
        #[cfg(unix)]
        let executable = {
            use std::os::unix::fs::PermissionsExt;
            meta.permissions().mode() & 0o111 != 0
        };
        #[cfg(not(unix))]
        let executable = true;
        meta.is_file() && executable
    })
}

fn default_extension() -> String {
    "md".to_string()
}

fn default_label() -> String {
    "Devlogs".to_string()
}

fn default_sort_by() -> String {
    "date".to_string()
}

fn default_true() -> bool {
    true
}

fn default_fields() -> Vec<FieldSpec> {
    let field = |name: &str, kind, required, default: Option<&str>| FieldSpec {
        name: name.to_string(),
        kind,
        required,
        default: default.map(str::to_string),
        style: ListStyle::Csv,
    };
    vec![
        field("title", FieldKind::String, true, None),
        field("date", FieldKind::Date, true, Some("today")),
        field("description", FieldKind::String, false, None),
        field("tags", FieldKind::List, false, None),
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

    /// The configured content folder matching `dir`, or the one on screen if there is none.
    pub fn content_path_matching(&self, dir: Option<&Path>) -> PathBuf {
        let wanted = dir.map(|dir| self.root.join(dir));
        self.config
            .collections
            .iter()
            .map(|collection| self.root.join(&collection.content_dir))
            .find(|path| Some(path) == wanted.as_ref())
            .unwrap_or_else(|| self.content_path())
    }

    /// The post's browser URL, with `{port}` left in until the dev server's port is known.
    pub fn preview_url_for(&self, slug: &str) -> String {
        self.config.preview.url.replace("{slug}", slug)
    }
}

/// Walk up from `start_dir` looking for `galley.toml`.
pub fn find_config(start_dir: &Path) -> Option<PathBuf> {
    let start = fs::canonicalize(start_dir).unwrap_or_else(|_| start_dir.to_path_buf());
    start
        .ancestors()
        .map(|dir| dir.join(CONFIG_FILENAME))
        .find(|candidate| candidate.is_file())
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
    validate_fields(&config.frontmatter.fields)?;
    let mut dirs = BTreeSet::from([Path::new(&config.site.content_dir)]);
    for collection in &config.collections {
        let name = &collection.name;
        if name.trim().is_empty() || collection.content_dir.trim().is_empty() {
            bail!("every [[collections]] entry needs a name and a content_dir");
        }
        if !dirs.insert(Path::new(&collection.content_dir)) {
            bail!("collection '{name}' uses the same content_dir as another collection");
        }
        validate_fields(&collection.fields).with_context(|| format!("in collection '{name}'"))?;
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

fn validate_fields(fields: &[FieldSpec]) -> Result<()> {
    let mut seen = BTreeSet::new();
    for field in fields {
        if !is_field_name(&field.name) {
            bail!(
                "frontmatter field name '{}' must contain only ASCII letters, digits, '_' or '-'",
                field.name
            );
        }
        if !seen.insert(&field.name) {
            bail!("duplicate frontmatter field: {}", field.name);
        }
    }
    Ok(())
}

fn is_field_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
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

    // Sample posts once here and reuse them below for frontmatter and extension inference.
    let (content_dir, samples) = content_candidates
        .into_iter()
        .map(|rel| (rel, canonical.join(rel)))
        .filter(|(_, path)| path.is_dir())
        .map(|(rel, path)| (rel, collect_sample_files(&path)))
        .find(|(rel, samples)| *rel != "content" || !samples.is_empty())
        .unwrap_or(("src/content/posts", Vec::new()));
    let extension = samples
        .first()
        .and_then(|p| p.extension())
        .and_then(|e| e.to_str())
        .unwrap_or("md");

    GalleyConfig {
        site: SiteConfig {
            name: site_name,
            label: default_label(),
            content_dir: content_dir.to_string(),
            extension: extension.to_string(),
            sort_by: default_sort_by(),
            sort_desc: true,
        },
        frontmatter: infer_frontmatter(&samples),
        template: TemplateConfig::default(),
        preview: infer_preview(&canonical, content_dir),
        ai: AiConfig::default(),
        collections: Vec::new(),
    }
}

pub fn write_config(path: &Path, config: &GalleyConfig) -> Result<()> {
    let toml_body = toml::to_string_pretty(config).context("Failed to serialize galley.toml")?;
    let content = format!("# Galley configuration\n\n{toml_body}");
    crate::content::write_file_atomic(path, &content)
        .with_context(|| format!("Failed to write {}", path.display()))
}

/// Surgically update only the `[ai]` provider/model settings in an existing `galley.toml`,
/// preserving all comments, formatting, and unrelated sections via `toml_edit`.
pub fn patch_ai_config_in_toml(path: &Path, ai: &AiConfig) -> Result<()> {
    let raw = fs::read_to_string(path)
        .with_context(|| format!("Failed to read {}", path.display()))?;
    let mut doc = raw
        .parse::<toml_edit::DocumentMut>()
        .with_context(|| format!("Failed to parse {} for patching", path.display()))?;

    let ai_item = doc.entry("ai").or_insert_with(toml_edit::table);
    let ai_is_inline = ai_item.is_inline_table();
    let ai_table = ai_item
        .as_table_like_mut()
        .context("[ai] in galley.toml must be a table")?;

    set_or_remove(ai_table, "harness", Some(&ai.harness));
    set_or_remove(ai_table, "model", ai.model.as_ref());
    set_or_remove(ai_table, "command", ai.command.as_ref());
    set_or_remove_array(ai_table, "args", ai.args.as_deref());
    // `false` is the default, so only write it over a value that is already there.
    let has_auto_approve = ai_table.get("auto_approve").is_some_and(|i| i.is_value());
    if ai.auto_approve || has_auto_approve {
        set_or_remove(ai_table, "auto_approve", Some(ai.auto_approve));
    }

    let has_any_override = ai.providers.values().any(|ov| !ov.is_empty());
    if has_any_override || ai_table.contains_key("providers") {
        // An implicit `[ai.providers]` renders only its `[ai.providers.<id>]` children.
        let providers_item = ai_table
            .entry("providers")
            .or_insert_with(|| new_sub_table(ai_is_inline, true));
        let providers_is_inline = providers_item.is_inline_table();
        let providers_tbl = providers_item
            .as_table_like_mut()
            .context("[ai.providers] in galley.toml must be a table")?;

        let stale_keys: Vec<String> = providers_tbl
            .iter()
            .map(|(key, _)| key.to_string())
            .filter(|key| ai.providers.get(key).is_none_or(ProviderOverride::is_empty))
            .collect();
        for key in stale_keys {
            providers_tbl.remove(&key);
        }

        for (key, ov) in ai.providers.iter().filter(|(_, ov)| !ov.is_empty()) {
            let entry_tbl = providers_tbl
                .entry(key)
                .or_insert_with(|| new_sub_table(providers_is_inline, false))
                .as_table_like_mut()
                .with_context(|| format!("[ai.providers.{key}] in galley.toml must be a table"))?;

            let protocol = ov.protocol.map(|p| match p {
                ProviderProtocol::Acp => "acp",
                ProviderProtocol::ClaudeStreamJson => "claude_stream_json",
                ProviderProtocol::CodexJsonl => "codex_jsonl",
            });
            set_or_remove(entry_tbl, "protocol", protocol);
            set_or_remove(entry_tbl, "command", ov.command.as_ref());
            set_or_remove_array(entry_tbl, "args", ov.args.as_deref());
            set_or_remove(entry_tbl, "model", ov.model.as_ref());
            set_or_remove(entry_tbl, "auth_method", ov.auth_method.as_ref());
            set_or_remove(entry_tbl, "auto_approve", ov.auto_approve);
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
    expected_ai.providers.retain(|_, ov| !ov.is_empty());
    if parsed.ai != expected_ai {
        bail!(
            "Patched galley.toml did not match intended AI settings; original file left untouched"
        );
    }

    crate::content::write_file_atomic(path, &rendered)
        .with_context(|| format!("Failed to write {}", path.display()))
}

/// An empty table in the same (inline or standard) style as its parent.
fn new_sub_table(inline: bool, implicit: bool) -> toml_edit::Item {
    if inline {
        return toml_edit::value(toml_edit::InlineTable::new());
    }
    let mut table = toml_edit::Table::new();
    table.set_implicit(implicit);
    toml_edit::Item::Table(table)
}

/// Set or remove a scalar, keeping the comments and spacing around a value that is replaced.
fn set_or_remove(
    table: &mut dyn toml_edit::TableLike,
    key: &str,
    value: Option<impl Into<toml_edit::Value>>,
) {
    let Some(value) = value else {
        table.remove(key);
        return;
    };
    let mut next = value.into();
    if let Some(existing) = table.get_mut(key).and_then(|item| item.as_value_mut()) {
        *next.decor_mut() = existing.decor().clone();
        *existing = next;
    } else {
        table.insert(key, toml_edit::value(next));
    }
}

fn set_or_remove_array(table: &mut dyn toml_edit::TableLike, key: &str, values: Option<&[String]>) {
    if let Some(list) = values {
        table.insert(key, toml_edit::value(toml_edit::Array::from_iter(list)));
    } else {
        table.remove(key);
    }
}

fn title_case_slug(s: &str) -> String {
    s.split(['-', '_', ' '])
        .filter_map(|part| {
            let mut chars = part.chars();
            let first = chars.next()?;
            Some(format!("{}{}", first.to_uppercase(), chars.as_str()))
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

    paths
        .into_iter()
        .filter_map(|p| {
            let is_markdown = matches!(
                p.extension().and_then(|e| e.to_str()),
                Some("md" | "mdx" | "markdown")
            );
            if is_markdown && p.is_file() {
                return Some(p);
            }
            if !p.is_dir() {
                return None;
            }
            // Inspect first-level page bundles (`my-post/index.md` or `index.mdx`)
            ["index.md", "index.mdx"]
                .into_iter()
                .map(|name| p.join(name))
                .find(|index| index.is_file())
        })
        .collect()
}

/// Infer the frontmatter schema from the first sample that has any recognizable fields.
fn infer_frontmatter(samples: &[PathBuf]) -> FrontmatterConfig {
    for path in samples {
        let Ok(raw) = fs::read_to_string(path) else {
            continue;
        };
        let mut lines = raw.strip_prefix('\u{feff}').unwrap_or(&raw).lines();
        let (format, delim, separator) = match lines.next() {
            Some("+++") => (FrontmatterFormat::Toml, "+++", '='),
            Some("---") => (FrontmatterFormat::Yaml, "---", ':'),
            _ => continue,
        };
        let is_yaml = format == FrontmatterFormat::Yaml;
        let Some(end) = lines.clone().position(|l| l.trim_end() == delim) else {
            continue;
        };

        let mut fields = Vec::new();
        let mut seen = BTreeSet::new();
        let mut saw_quoted_yaml = false;
        let mut saw_unquoted_colon_in_yaml = false;

        for raw_line in lines.take(end) {
            // For TOML, stop once a `[table]` section begins (e.g. Zola `[taxonomies]` / `[extra]`)
            if !is_yaml && raw_line.trim_start().starts_with('[') {
                break;
            }
            // Skip indented/nested YAML lines, list items, comments, and blank lines.
            let line = raw_line.trim();
            if raw_line.starts_with([' ', '\t']) || line.starts_with(['#', '-']) {
                continue;
            }
            let Some((k, v)) = line.split_once(separator) else {
                continue;
            };
            let key = k.trim().trim_matches(['"', '\'']);
            if !is_field_name(key) || !seen.insert(key) {
                continue;
            }
            let val = v.trim();
            let wrapped_in = |open, close| val.starts_with(open) && val.ends_with(close);

            if is_yaml {
                if wrapped_in('"', '"') || wrapped_in('\'', '\'') {
                    saw_quoted_yaml = true;
                } else if val.contains(": ") {
                    saw_unquoted_colon_in_yaml = true;
                }
            }

            let is_block_scalar = is_yaml && matches!(val, ">" | "|" | ">-" | "|-" | ">+" | "|+");
            let is_date = matches!(
                key,
                "date" | "pubDate" | "pub_date" | "published_at" | "created_at" | "updated_at"
            ) || looks_like_iso_date(val.trim_matches(['"', '\'']));
            let is_list = matches!(key, "tags" | "categories") || wrapped_in('[', ']');

            let (kind, default, style) = if is_date {
                (FieldKind::Date, Some("today"), ListStyle::Csv)
            } else if is_list && !is_block_scalar {
                let style = if val.starts_with('[') || val.is_empty() {
                    ListStyle::YamlArray
                } else {
                    ListStyle::Csv
                };
                (FieldKind::List, None, style)
            } else if val == "true" || val == "false" {
                // Default booleans to false unless explicitly configured later (avoid defaulting `draft = true`)
                (FieldKind::Bool, Some("false"), ListStyle::Csv)
            } else if val.is_empty() {
                // Unknown empty root is likely a nested YAML mapping (e.g. `author:`), skip it.
                continue;
            } else {
                (FieldKind::String, None, ListStyle::Csv)
            };

            fields.push(FieldSpec {
                name: key.to_string(),
                kind,
                required: matches!(key, "title" | "date" | "pubDate"),
                default: default.map(str::to_string),
                style,
            });
        }

        if !fields.is_empty() {
            let quote_strings = if saw_unquoted_colon_in_yaml && !saw_quoted_yaml {
                QuoteMode::Never
            } else {
                QuoteMode::Auto
            };
            return FrontmatterConfig {
                format,
                quote_strings,
                fields,
            };
        }
    }

    FrontmatterConfig::default()
}

fn looks_like_iso_date(s: &str) -> bool {
    let prefix = s.get(..10).unwrap_or(s);
    prefix.len() == 10 && chrono::NaiveDate::parse_from_str(prefix, "%Y-%m-%d").is_ok()
}

fn infer_preview(root: &Path, content_dir: &str) -> PreviewConfig {
    let route_prefix = detect_route_prefix(root, content_dir);
    let (command, default_port) = detect_dev_server(root);
    PreviewConfig {
        command: command.to_string(),
        url: format!("http://localhost:{{port}}/{route_prefix}/{{slug}}"),
        default_port,
        port_regex: None,
    }
}

/// Guess the dev-server command and its default port from the site's tooling files.
fn detect_dev_server(root: &Path) -> (&'static str, u16) {
    let exists = |name: &str| root.join(name).exists();

    if let Ok(package_json) = fs::read_to_string(root.join("package.json")) {
        let command = if exists("bun.lock") || exists("bun.lockb") {
            "bun run dev"
        } else if exists("pnpm-lock.yaml") {
            "pnpm dev"
        } else {
            "npm run dev"
        };
        let port = if package_json.contains("\"astro\"") {
            4321
        } else if package_json.contains("\"next\"") {
            3000
        } else {
            5173
        };
        return (command, port);
    }

    if exists("hugo.toml") || exists("hugo.yaml") {
        return ("hugo server -D", 1313);
    }

    // Distinguish Hugo vs Zola when `config.toml` is present
    if let Ok(site_config) = fs::read_to_string(root.join("config.toml"))
        && root.join("content").is_dir()
    {
        if site_config.contains("base_url") {
            return ("zola serve", 1111);
        } else if site_config.contains("baseURL") {
            return ("hugo server -D", 1313);
        }
    }

    ("npm run dev", 5173)
}

fn detect_route_prefix(root: &Path, content_dir: &str) -> &'static str {
    for candidate in ["src/App.tsx", "src/App.jsx", "src/routes.tsx"] {
        if let Ok(src) = fs::read_to_string(root.join(candidate))
            && let Some(prefix) = ["devlog", "blog", "posts", "notes", "writing"]
                .into_iter()
                .find(|prefix| src.contains(&format!("/{prefix}/:slug")))
        {
            return prefix;
        }
    }

    ["devlog", "blog"]
        .into_iter()
        .find(|prefix| content_dir.contains(prefix))
        .unwrap_or("posts")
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
    fn collections_rotate_through_the_top_level_settings_and_are_validated() {
        let mut cfg = detect_config(Path::new("/tmp/nonexistent-site"));
        cfg.next_collection();
        assert_eq!(cfg.site.label, "Devlogs");

        let projects: CollectionConfig = toml::from_str(
            "name = 'Projects'\ncontent_dir = 'projects'\nurl = 'http://localhost:{port}/projects/{slug}'\nfields = [{ name = 'order', kind = 'number' }]",
        )
        .unwrap();
        cfg.collections.push(projects.clone());
        assert!(validate_config(&cfg).is_ok());
        let original = toml::to_string(&cfg).unwrap();

        cfg.next_collection();
        assert_eq!(cfg.site.label, "Projects");
        assert_eq!(cfg.site.content_dir, "projects");
        assert_eq!(cfg.preview.url, projects.url);
        assert_eq!(cfg.frontmatter.fields[0].name, "order");
        assert_eq!(cfg.collections[0].name, "Devlogs");
        cfg.next_collection();
        assert_eq!(toml::to_string(&cfg).unwrap(), original);

        cfg.collections.push(projects);
        assert!(validate_config(&cfg).is_err(), "duplicate content_dir");
        cfg.collections.pop();
        let field = cfg.collections[0].fields[0].clone();
        cfg.collections[0].fields.push(field);
        assert!(validate_config(&cfg).is_err(), "duplicate field");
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
