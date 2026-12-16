use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use chrono::Local;
use similar::{ChangeTag, TextDiff};

use crate::config::{FieldKind, FieldSpec, FrontmatterFormat, GalleyConfig, ListStyle};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldValue {
    Text(String),
    List(Vec<String>),
    Bool(bool),
}

impl FieldValue {
    pub fn as_display_string(&self) -> String {
        match self {
            FieldValue::Text(s) => s.clone(),
            FieldValue::List(items) => items.join(", "),
            FieldValue::Bool(b) => b.to_string(),
        }
    }

    pub fn as_list(&self) -> Vec<String> {
        match self {
            FieldValue::List(items) => items.clone(),
            FieldValue::Text(s) => parse_csv_list(s),
            FieldValue::Bool(_) => Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Post {
    pub slug: String,
    pub path: PathBuf,
    /// Schema-ordered frontmatter entries.
    pub fields: Vec<(String, FieldValue)>,
    /// Any extra frontmatter keys present in the file that aren't in the schema.
    pub extra_fields: Vec<(String, String)>,
    pub body: String,
    pub raw: String,
    pub modified: Option<SystemTime>,
}

impl Post {
    pub fn field_str(&self, name: &str) -> String {
        self.fields
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_display_string())
            .unwrap_or_default()
    }

    pub fn title(&self) -> String {
        let t = self.field_str("title");
        if t.trim().is_empty() {
            self.slug.clone()
        } else {
            t
        }
    }

    pub fn date(&self) -> String {
        self.field_str("date")
    }

    pub fn description(&self) -> String {
        self.field_str("description")
    }

    pub fn tags(&self) -> Vec<String> {
        self.fields
            .iter()
            .find(|(k, _)| k == "tags" || k == "categories")
            .map(|(_, v)| v.as_list())
            .unwrap_or_default()
    }

    pub fn word_count(&self) -> usize {
        self.body.split_whitespace().count()
    }
}

#[derive(Debug, Clone)]
pub struct DiffLine {
    pub tag: DiffTag,
    pub content: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffTag {
    Equal,
    Insert,
    Delete,
}

pub fn compute_diff(before: &str, after: &str) -> Vec<DiffLine> {
    let diff = TextDiff::from_lines(before, after);
    diff.iter_all_changes()
        .map(|change| {
            let tag = match change.tag() {
                ChangeTag::Delete => DiffTag::Delete,
                ChangeTag::Insert => DiffTag::Insert,
                ChangeTag::Equal => DiffTag::Equal,
            };
            DiffLine {
                tag,
                content: change.value().trim_end_matches(['\r', '\n']).to_string(),
            }
        })
        .collect()
}

pub fn load_all_posts(content_dir: &Path, config: &GalleyConfig) -> Result<Vec<Post>> {
    if !content_dir.exists() {
        return Ok(Vec::new());
    }

    let ext = config.site.extension.trim_start_matches('.');
    let mut posts = Vec::new();

    for entry in fs::read_dir(content_dir)
        .with_context(|| format!("Failed to read content directory {}", content_dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if path.extension().and_then(|e| e.to_str()) != Some(ext) {
            continue;
        }
        match load_post(&path, config) {
            Ok(post) => posts.push(post),
            Err(err) => {
                // Skip unreadable files rather than crashing the entire TUI
                eprintln!("Warning: skipped {}: {err}", path.display());
            }
        }
    }

    sort_posts(&mut posts, config);
    Ok(posts)
}

pub fn sort_posts(posts: &mut [Post], config: &GalleyConfig) {
    let key = &config.site.sort_by;
    let desc = config.site.sort_desc;
    posts.sort_by(|a, b| {
        let ord = a
            .field_str(key)
            .cmp(&b.field_str(key))
            .then_with(|| a.slug.cmp(&b.slug));
        if desc { ord.reverse() } else { ord }
    });
}

pub fn load_post(path: &Path, config: &GalleyConfig) -> Result<Post> {
    let raw =
        fs::read_to_string(path).with_context(|| format!("Failed to read {}", path.display()))?;
    let modified = fs::metadata(path).ok().and_then(|m| m.modified().ok());
    let slug = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("untitled")
        .to_string();

    Ok(parse_post_str(slug, path.to_path_buf(), &raw, modified, config))
}

pub fn parse_post_str(
    slug: String,
    path: PathBuf,
    raw: &str,
    modified: Option<SystemTime>,
    config: &GalleyConfig,
) -> Post {
    let normalized = raw.replace("\r\n", "\n");
    let (raw_map, body) = extract_frontmatter(&normalized);

    let mut fields = Vec::with_capacity(config.frontmatter.fields.len());
    let mut consumed_keys = std::collections::HashSet::new();

    for spec in &config.frontmatter.fields {
        consumed_keys.insert(spec.name.clone());
        let val = match raw_map.get(&spec.name) {
            Some(raw_val) => parse_field_value(raw_val, spec.kind),
            None => default_field_value(spec),
        };
        fields.push((spec.name.clone(), val));
    }

    let mut extra_fields = Vec::new();
    for (k, v) in raw_map {
        if !consumed_keys.contains(&k) {
            extra_fields.push((k, v));
        }
    }
    extra_fields.sort_by(|a, b| a.0.cmp(&b.0));

    Post {
        slug,
        path,
        fields,
        extra_fields,
        body,
        raw: raw.to_string(),
        modified,
    }
}

pub fn serialize_post(post: &Post, config: &GalleyConfig) -> String {
    let delim = match config.frontmatter.format {
        FrontmatterFormat::Yaml => "---",
        FrontmatterFormat::Toml => "+++",
    };

    let mut out = String::new();
    out.push_str(delim);
    out.push('\n');

    for spec in &config.frontmatter.fields {
        if let Some((_, val)) = post.fields.iter().find(|(k, _)| k == &spec.name) {
            let line = format_field_line(spec, val, config.frontmatter.format);
            out.push_str(&line);
            out.push('\n');
        }
    }

    for (k, v) in &post.extra_fields {
        match config.frontmatter.format {
            FrontmatterFormat::Yaml => out.push_str(&format!("{k}: {v}\n")),
            FrontmatterFormat::Toml => out.push_str(&format!("{k} = {v}\n")),
        }
    }

    out.push_str(delim);
    out.push_str("\n\n");
    out.push_str(post.body.trim_start_matches('\n'));
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

pub fn write_post_atomic(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create directory {}", parent.display()))?;
    }

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("post");
    let tmp_path = path.with_file_name(format!(".{file_name}.galley.tmp"));
    fs::write(&tmp_path, content)
        .with_context(|| format!("Failed to write temp file {}", tmp_path.display()))?;
    fs::rename(&tmp_path, path)
        .with_context(|| format!("Failed to atomically move {} to {}", tmp_path.display(), path.display()))?;
    Ok(())
}

pub fn save_post(post: &Post, config: &GalleyConfig) -> Result<String> {
    let serialized = serialize_post(post, config);
    write_post_atomic(&post.path, &serialized)?;
    Ok(serialized)
}

pub fn delete_post(path: &Path) -> Result<()> {
    if path.exists() {
        fs::remove_file(path)
            .with_context(|| format!("Failed to delete {}", path.display()))?;
    }
    Ok(())
}

pub fn render_template(config: &GalleyConfig, title: &str, slug: &str, date: &str) -> String {
    config
        .template
        .body
        .replace("{title}", title)
        .replace("{slug}", slug)
        .replace("{date}", date)
}

pub fn default_field_value(spec: &FieldSpec) -> FieldValue {
    match spec.kind {
        FieldKind::Date => {
            if spec.default.as_deref() == Some("today") {
                FieldValue::Text(today_iso())
            } else {
                FieldValue::Text(spec.default.clone().unwrap_or_default())
            }
        }
        FieldKind::List => {
            let items = spec
                .default
                .as_deref()
                .map(parse_csv_list)
                .unwrap_or_default();
            FieldValue::List(items)
        }
        FieldKind::Bool => {
            let val = spec.default.as_deref() == Some("true");
            FieldValue::Bool(val)
        }
        FieldKind::String => FieldValue::Text(spec.default.clone().unwrap_or_default()),
    }
}

pub fn today_iso() -> String {
    Local::now().format("%Y-%m-%d").to_string()
}

pub fn slugify(input: &str) -> String {
    let mut slug = String::new();
    let mut prev_hyphen = false;

    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_hyphen = false;
        } else if !prev_hyphen && !slug.is_empty() {
            slug.push('-');
            prev_hyphen = true;
        }
    }

    let trimmed = slug.trim_end_matches('-').to_string();
    if trimmed.is_empty() {
        format!("post-{}", today_iso())
    } else {
        trimmed
    }
}

pub fn unique_slug(content_dir: &Path, desired: &str, extension: &str) -> Result<String> {
    let ext = extension.trim_start_matches('.');
    let base = slugify(desired);
    if base.is_empty() {
        bail!("Slug cannot be empty");
    }

    if !content_dir.join(format!("{base}.{ext}")).exists() {
        return Ok(base);
    }

    for n in 2..=999 {
        let candidate = format!("{base}-{n}");
        if !content_dir.join(format!("{candidate}.{ext}")).exists() {
            return Ok(candidate);
        }
    }

    bail!("Could not find an unused slug for '{base}'")
}

/// Collect tags across all posts, sorted by frequency descending then name ascending.
pub fn collect_all_tags(posts: &[Post]) -> Vec<(String, usize)> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for post in posts {
        for tag in post.tags() {
            let normalized = tag.trim().to_string();
            if !normalized.is_empty() {
                *counts.entry(normalized).or_insert(0) += 1;
            }
        }
    }
    let mut list: Vec<(String, usize)> = counts.into_iter().collect();
    list.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    list
}

fn extract_frontmatter(normalized: &str) -> (HashMap<String, String>, String) {
    let mut map = HashMap::new();

    let (delim, is_toml) = if normalized.starts_with("---\n") {
        ("---", false)
    } else if normalized.starts_with("+++\n") {
        ("+++", true)
    } else {
        return (map, normalized.to_string());
    };

    let lines: Vec<&str> = normalized.lines().collect();
    let Some(end_idx) = lines.iter().skip(1).position(|l| l.trim() == delim) else {
        return (map, normalized.to_string());
    };
    let closing_line = end_idx + 1;

    let fm_lines = &lines[1..closing_line];
    let mut current_list_key: Option<String> = None;

    for raw_line in fm_lines {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        // Multiline YAML list item (`- rust`)
        if !is_toml
            && trimmed.starts_with("- ")
            && let Some(key) = &current_list_key
        {
            let item = unquote(trimmed[2..].trim());
            map.entry(key.clone())
                .and_modify(|existing| {
                    if !existing.is_empty() {
                        existing.push_str(", ");
                    }
                    existing.push_str(&item);
                })
                .or_insert(item);
            continue;
        }

        let sep = if is_toml { '=' } else { ':' };
        if let Some((k, v)) = raw_line.split_once(sep) {
            let key = k.trim().to_string();
            let val = v.trim();
            if val.is_empty() {
                current_list_key = Some(key.clone());
                map.entry(key).or_default();
            } else {
                current_list_key = None;
                map.insert(key, val.to_string());
            }
        }
    }

    let body = lines[closing_line + 1..].join("\n").trim_start_matches('\n').to_string();
    (map, body)
}

fn parse_field_value(raw: &str, kind: FieldKind) -> FieldValue {
    let trimmed = raw.trim();
    match kind {
        FieldKind::String | FieldKind::Date => FieldValue::Text(unquote(trimmed)),
        FieldKind::Bool => FieldValue::Bool(trimmed.eq_ignore_ascii_case("true")),
        FieldKind::List => FieldValue::List(parse_list_value(trimmed)),
    }
}

pub fn parse_csv_list(s: &str) -> Vec<String> {
    s.split(',')
        .map(|part| unquote(part.trim()))
        .filter(|part| !part.is_empty())
        .collect()
}

fn parse_list_value(raw: &str) -> Vec<String> {
    let inner = raw
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw);
    parse_csv_list(inner)
}

fn unquote(s: &str) -> String {
    if (s.starts_with('"') && s.ends_with('"') && s.len() >= 2)
        || (s.starts_with('\'') && s.ends_with('\'') && s.len() >= 2)
    {
        s[1..s.len() - 1].to_string()
    } else {
        s.to_string()
    }
}

fn format_field_line(spec: &FieldSpec, val: &FieldValue, format: FrontmatterFormat) -> String {
    match format {
        FrontmatterFormat::Yaml => match val {
            FieldValue::Text(s) => format!("{}: {}", spec.name, s.trim()),
            FieldValue::Bool(b) => format!("{}: {}", spec.name, b),
            FieldValue::List(items) => match spec.style {
                ListStyle::Csv => format!("{}: {}", spec.name, items.join(", ")),
                ListStyle::YamlArray => {
                    let quoted: Vec<String> = items
                        .iter()
                        .map(|item| format!("\"{}\"", item.replace('"', "\\\"")))
                        .collect();
                    format!("{}: [{}]", spec.name, quoted.join(", "))
                }
            },
        },
        FrontmatterFormat::Toml => match val {
            FieldValue::Text(s) => format!(
                "{} = \"{}\"",
                spec.name,
                s.trim().replace('\\', "\\\\").replace('"', "\\\"")
            ),
            FieldValue::Bool(b) => format!("{} = {}", spec.name, b),
            FieldValue::List(items) => {
                let quoted: Vec<String> = items
                    .iter()
                    .map(|item| format!("\"{}\"", item.replace('"', "\\\"")))
                    .collect();
                format!("{} = [{}]", spec.name, quoted.join(", "))
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::detect_config;

    #[test]
    fn slugifies_titles_cleanly() {
        assert_eq!(slugify("Distributed Chat App - Complete!"), "distributed-chat-app-complete");
        assert_eq!(slugify("  Rust & Ratatui 101  "), "rust-ratatui-101");
    }

    #[test]
    fn parses_and_roundtrips_yaml_post() {
        let cfg = detect_config(Path::new("/tmp/none"));
        let raw = "---\ntitle: Hello Galley\ndate: 2026-12-16\ndescription: Testing roundtrip\ntags: rust, ratatui, acp\ncustom_note: keepme\n---\n\n## Hello\n\nBody text.\n";
        let post = parse_post_str(
            "hello-galley".to_string(),
            PathBuf::from("hello-galley.md"),
            raw,
            None,
            &cfg,
        );
        assert_eq!(post.title(), "Hello Galley");
        assert_eq!(post.date(), "2026-12-16");
        assert_eq!(post.tags(), vec!["rust", "ratatui", "acp"]);
        assert_eq!(post.extra_fields, vec![("custom_note".to_string(), "keepme".to_string())]);
        assert!(post.body.contains("## Hello"));

        let out = serialize_post(&post, &cfg);
        assert!(out.contains("title: Hello Galley\n"));
        assert!(out.contains("tags: rust, ratatui, acp\n"));
        assert!(out.contains("custom_note: keepme\n"));
        assert!(out.ends_with("Body text.\n"));
    }

    #[test]
    fn parses_yaml_array_and_multiline_lists() {
        let cfg = detect_config(Path::new("/tmp/none"));
        let raw = "---\ntitle: Array Test\ndate: 2026-12-16\ntags:\n  - rust\n  - \"tui\"\n---\n\nHi\n";
        let post = parse_post_str("arr".to_string(), PathBuf::from("arr.md"), raw, None, &cfg);
        assert_eq!(post.tags(), vec!["rust", "tui"]);
    }

    #[test]
    fn computes_unified_diff() {
        let lines = compute_diff("hello\nworld\n", "hello\ngalley\n");
        assert!(lines.iter().any(|l| l.tag == DiffTag::Delete && l.content == "world"));
        assert!(lines.iter().any(|l| l.tag == DiffTag::Insert && l.content == "galley"));
    }
}
