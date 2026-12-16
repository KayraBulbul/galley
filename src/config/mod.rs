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
    #[serde(default = "default_fields")]
    pub fields: Vec<FieldSpec>,
}

impl Default for FrontmatterConfig {
    fn default() -> Self {
        Self {
            format: FrontmatterFormat::Yaml,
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
    #[serde(default = "default_auth_method")]
    pub auth_method: String,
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
            auth_method: default_auth_method(),
            auto_approve: false,
            system_prompt: None,
        }
    }
}

impl AiConfig {
    /// Resolve the executable and arguments for the configured ACP harness.
    pub fn resolved_command(&self) -> (String, Vec<String>) {
        if let Some(cmd) = &self.command {
            let args = self
                .args
                .clone()
                .unwrap_or_else(|| default_args_for_harness(&self.harness));
            return (cmd.clone(), args);
        }

        match self.harness.to_lowercase().as_str() {
            "agy" | "antigravity" => (
                "agy".to_string(),
                self.args
                    .clone()
                    .unwrap_or_else(|| vec!["acp".to_string(), "--stdio".to_string()]),
            ),
            "opencode" => (
                "opencode".to_string(),
                self.args
                    .clone()
                    .unwrap_or_else(|| vec!["acp".to_string()]),
            ),
            other => (
                other.to_string(),
                self.args
                    .clone()
                    .unwrap_or_else(|| vec!["acp".to_string()]),
            ),
        }
    }
}

fn default_args_for_harness(harness: &str) -> Vec<String> {
    match harness.to_lowercase().as_str() {
        "agy" | "antigravity" => vec!["acp".to_string(), "--stdio".to_string()],
        _ => vec!["acp".to_string()],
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

fn default_auth_method() -> String {
    "oauth-personal".to_string()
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
        regex::Regex::new(re).with_context(|| format!("invalid preview.port_regex: {re}"))?;
    }
    Ok(())
}

/// Inspect a site repository and synthesize a sensible `galley.toml`.
pub fn detect_config(root: &Path) -> GalleyConfig {
    let site_name = root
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
        .find(|rel| root.join(rel).is_dir())
        .copied()
        .unwrap_or("src/content/posts")
        .to_string();

    let (format, fields) = infer_frontmatter(&root.join(&content_dir));
    let (preview_command, default_port, url) = infer_preview(root, &content_dir);

    GalleyConfig {
        site: SiteConfig {
            name: site_name,
            content_dir,
            extension: "md".to_string(),
            sort_by: "date".to_string(),
            sort_desc: true,
        },
        frontmatter: FrontmatterConfig { format, fields },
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
    let content = format!("# Galley configuration — https://github.com/KayraBulbul/galley\n\n{toml_body}");
    fs::write(path, content).with_context(|| format!("Failed to write {}", path.display()))?;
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

fn infer_frontmatter(content_dir: &Path) -> (FrontmatterFormat, Vec<FieldSpec>) {
    let Ok(entries) = fs::read_dir(content_dir) else {
        return (FrontmatterFormat::Yaml, default_fields());
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let normalized = raw.replace("\r\n", "\n");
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
        for line in block.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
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
            let val = v.trim();
            if key == "published" {
                continue;
            }
            let (kind, default, style) = if key.contains("date") {
                (FieldKind::Date, Some("today".to_string()), ListStyle::Csv)
            } else if key == "tags" || key == "categories" {
                let style = if val.starts_with('[') {
                    ListStyle::YamlArray
                } else {
                    ListStyle::Csv
                };
                (FieldKind::List, None, style)
            } else if val == "true" || val == "false" {
                (FieldKind::Bool, Some(val.to_string()), ListStyle::Csv)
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
            return (format, fields);
        }
    }

    (FrontmatterFormat::Yaml, default_fields())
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
    // Check App.tsx / App.jsx for a `/devlog/:slug` or `/blog/:slug` route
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
    fn validates_duplicate_fields() {
        let mut cfg = detect_config(Path::new("/tmp/nonexistent-site"));
        cfg.frontmatter.fields.push(cfg.frontmatter.fields[0].clone());
        assert!(validate_config(&cfg).is_err());
    }
}
