use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

pub const CONFIG_FILENAME: &str = "galley.toml";

#[derive(Debug, Clone, Serialize, Deserialize)]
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiConfig {
    #[serde(default = "default_harness")]
    pub harness: String,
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
}

impl Default for AiConfig {
    fn default() -> Self {
        Self {
            harness: default_harness(),
            command: None,
            args: None,
            auth_method: None,
            auto_approve: false,
            system_prompt: None,
        }
    }
}

impl AiConfig {
    /// Resolve the executable and arguments for the configured ACP harness.
    pub fn resolved_command(&self) -> (String, Vec<String>) {
        let (default_bin, default_args) = match self.harness.to_lowercase().as_str() {
            "agy" | "antigravity" => (
                "agy".to_string(),
                vec!["acp".to_string(), "--stdio".to_string()],
            ),
            "opencode" => ("opencode".to_string(), vec!["acp".to_string()]),
            other => (other.to_string(), vec!["acp".to_string()]),
        };

        let bin = self.command.clone().unwrap_or(default_bin);
        let args = self.args.clone().unwrap_or(default_args);
        (bin, args)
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
    if config.site.extension.trim().is_empty() {
        bail!("site.extension cannot be empty");
    }
    let mut seen = BTreeSet::new();
    for field in &config.frontmatter.fields {
        if field.name.trim().is_empty() {
            bail!("frontmatter field name cannot be empty");
        }
        if !seen.insert(field.name.as_str()) {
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
    ];

    let content_dir = content_candidates
        .iter()
        .find(|rel| canonical.join(rel).is_dir())
        .copied()
        .unwrap_or("src/content/posts")
        .to_string();

    let (format, quote_strings, fields) = infer_frontmatter(&canonical.join(&content_dir));
    let (preview_command, default_port, url) = infer_preview(&canonical, &content_dir);

    GalleyConfig {
        site: SiteConfig {
            name: site_name,
            content_dir,
            extension: "md".to_string(),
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

fn infer_frontmatter(content_dir: &Path) -> (FrontmatterFormat, QuoteMode, Vec<FieldSpec>) {
    let Ok(entries) = fs::read_dir(content_dir) else {
        return (FrontmatterFormat::Yaml, QuoteMode::Auto, default_fields());
    };

    // Sort paths deterministically so `galley init` is reproducible across runs.
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("md"))
        .collect();
    paths.sort();

    for path in paths {
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let normalized = raw.strip_prefix('\u{feff}').unwrap_or(&raw).replace("\r\n", "\n");
        let (format, delim) = if normalized.starts_with("+++\n") {
            (FrontmatterFormat::Toml, "+++")
        } else if normalized.starts_with("---\n") {
            (FrontmatterFormat::Yaml, "---")
        } else {
            continue;
        };

        let rest = &normalized[4..];
        let Some(end_idx) = rest.find(&format!("\n{delim}")) else {
            continue;
        };
        let block = &rest[..end_idx];

        let mut fields = Vec::new();
        let mut seen = BTreeSet::new();
        let mut saw_quoted_yaml = false;
        let mut saw_unquoted_colon_in_yaml = false;

        for raw_line in block.lines() {
            // Skip indented/nested YAML lines, list items, TOML table headers, comments, and blank lines.
            if raw_line.starts_with(' ') || raw_line.starts_with('\t') {
                continue;
            }
            let line = raw_line.trim();
            if line.is_empty()
                || line.starts_with('#')
                || line.starts_with('[')
                || line.starts_with('-')
            {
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
            let key = k.trim().to_string();
            if key.is_empty() || !seen.insert(key.clone()) {
                continue;
            }
            let val = v.trim();
            // Skip YAML block scalars (`>` / `|`) and nested object roots (empty value unless known list key)
            if format == FrontmatterFormat::Yaml
                && (val == ">" || val == "|" || val == ">-" || val == "|-")
            {
                continue;
            }

            if format == FrontmatterFormat::Yaml && !val.is_empty() {
                if (val.starts_with('"') && val.ends_with('"'))
                    || (val.starts_with('\'') && val.ends_with('\''))
                {
                    saw_quoted_yaml = true;
                } else if val.contains(": ") {
                    saw_unquoted_colon_in_yaml = true;
                }
            }

            let is_date_key = matches!(
                key.as_str(),
                "date" | "pubDate" | "pub_date" | "published_at" | "created_at" | "updated_at"
            ) || looks_like_iso_date(val.trim_matches(['"', '\'']));

            let (kind, default, style) = if is_date_key {
                (FieldKind::Date, Some("today".to_string()), ListStyle::Csv)
            } else if key == "tags" || key == "categories" || val.starts_with('[') {
                let style = if val.starts_with('[') || val.is_empty() {
                    ListStyle::YamlArray
                } else {
                    ListStyle::Csv
                };
                (FieldKind::List, None, style)
            } else if val == "true" || val == "false" {
                (FieldKind::Bool, Some(val.to_string()), ListStyle::Csv)
            } else if val.is_empty() {
                // Unknown empty root is likely a nested YAML mapping (e.g. `author:`), skip it.
                continue;
            } else {
                (FieldKind::String, None, ListStyle::Csv)
            };

            fields.push(FieldSpec {
                required: key == "title" || key == "date",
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
            return (format, quote_mode, fields);
        }
    }

    (FrontmatterFormat::Yaml, QuoteMode::Auto, default_fields())
}

fn looks_like_iso_date(s: &str) -> bool {
    s.len() == 10 && chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").is_ok()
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

    if root.join("config.toml").exists() && root.join("content").is_dir() {
        return (
            "zola serve".to_string(),
            1111,
            format!("http://localhost:{{port}}/{route_prefix}/{{slug}}"),
        );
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
    fn resolves_harness_defaults() {
        let ai = AiConfig::default();
        let (cmd, args) = ai.resolved_command();
        assert_eq!(cmd, "agy");
        assert_eq!(args, vec!["acp", "--stdio"]);

        let opencode = AiConfig {
            harness: "opencode".to_string(),
            ..Default::default()
        };
        let (cmd, args) = opencode.resolved_command();
        assert_eq!(cmd, "opencode");
        assert_eq!(args, vec!["acp"]);
    }

    #[test]
    fn validates_duplicate_fields_and_port_regex() {
        let mut cfg = detect_config(Path::new("/tmp/nonexistent-site"));
        cfg.frontmatter
            .fields
            .push(cfg.frontmatter.fields[0].clone());
        assert!(validate_config(&cfg).is_err());

        let mut cfg2 = detect_config(Path::new("/tmp/nonexistent-site"));
        cfg2.preview.port_regex = Some("localhost:\\d+".to_string()); // missing capture group
        assert!(validate_config(&cfg2).is_err());

        cfg2.preview.port_regex = Some("localhost:(\\d+)".to_string());
        assert!(validate_config(&cfg2).is_ok());
    }
}
