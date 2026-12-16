use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};
use similar::{ChangeTag, TextDiff};
use toml_edit::{Array, DocumentMut, Item, Value as TomlValue};

use crate::config::{FieldKind, FieldSpec, FrontmatterFormat, GalleyConfig, ListStyle, QuoteMode};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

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

    pub fn is_effectively_empty(&self) -> bool {
        match self {
            FieldValue::Text(s) => s.trim().is_empty(),
            FieldValue::List(items) => items.is_empty(),
            FieldValue::Bool(_) => false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Post {
    pub slug: String,
    pub path: PathBuf,
    /// Schema-ordered frontmatter entries (absent optional fields hold empty values in memory).
    pub fields: Vec<(String, FieldValue)>,
    /// Schema keys that were actually present in the file when loaded.
    pub present_keys: HashSet<String>,
    /// Preserved raw frontmatter text (without delimiters) for surgical round-trip editing.
    pub raw_frontmatter: Option<String>,
    /// The delimiter format found in the file (`---` or `+++`).
    pub detected_format: Option<FrontmatterFormat>,
    /// Preserves CRLF line endings when editing existing Windows-formatted files.
    pub use_crlf: bool,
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
    HunkHeader,
    Equal,
    Insert,
    Delete,
}

/// Compute unified diff hunks with 3 lines of surrounding context.
pub fn compute_diff_hunks(before: &str, after: &str) -> Vec<DiffLine> {
    let diff = TextDiff::from_lines(before, after);
    let mut out = Vec::new();
    for group in diff.grouped_ops(3) {
        if let (Some(first), Some(last)) = (group.first(), group.last()) {
            let old_start = first.old_range().start + 1;
            let old_len = last.old_range().end - first.old_range().start;
            let new_start = first.new_range().start + 1;
            let new_len = last.new_range().end - first.new_range().start;
            out.push(DiffLine {
                tag: DiffTag::HunkHeader,
                content: format!("@@ -{old_start},{old_len} +{new_start},{new_len} @@"),
            });
        }
        for op in group {
            for change in diff.iter_changes(&op) {
                let tag = match change.tag() {
                    ChangeTag::Delete => DiffTag::Delete,
                    ChangeTag::Insert => DiffTag::Insert,
                    ChangeTag::Equal => DiffTag::Equal,
                };
                out.push(DiffLine {
                    tag,
                    content: change.value().trim_end_matches(['\r', '\n']).to_string(),
                });
            }
        }
    }
    out
}

/// Recursively load posts from `content_dir` (supporting flat files, nested folders, and page bundles like `slug/index.md`).
/// Guards against symlink loops, ignores build/hidden directories, and returns `(posts, warnings)` without writing to stderr.
pub fn load_all_posts(content_dir: &Path, config: &GalleyConfig) -> Result<(Vec<Post>, Vec<String>)> {
    if !content_dir.exists() {
        return Ok((Vec::new(), Vec::new()));
    }

    let ext = config.site.extension.trim_start_matches('.');
    let mut files = Vec::new();
    let mut warnings = Vec::new();
    let mut visited_dirs = HashSet::new();
    collect_markdown_files(
        content_dir,
        content_dir,
        ext,
        &mut visited_dirs,
        &mut files,
        &mut warnings,
    );

    let mut posts = Vec::new();
    for path in files {
        let slug = derive_slug_from_path(content_dir, &path);
        match load_post_with_slug(&path, slug, config) {
            Ok(post) => posts.push(post),
            Err(err) => warnings.push(format!("Skipped {}: {err:#}", path.display())),
        }
    }

    sort_posts(&mut posts, config);
    Ok((posts, warnings))
}

fn collect_markdown_files(
    root: &Path,
    dir: &Path,
    ext: &str,
    visited_dirs: &mut HashSet<PathBuf>,
    out: &mut Vec<PathBuf>,
    warnings: &mut Vec<String>,
) {
    if let Ok(canon) = fs::canonicalize(dir)
        && !visited_dirs.insert(canon)
    {
        return;
    }

    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(err) => {
            warnings.push(format!("Could not read {}: {err}", dir.display()));
            return;
        }
    };

    let mut children: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    children.sort();

    for path in children {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name.starts_with('.')
            || matches!(name, "node_modules" | "target" | "dist" | "build")
        {
            continue;
        }
        // Detect broken symlinks cleanly
        if let Ok(sym_meta) = fs::symlink_metadata(&path)
            && sym_meta.file_type().is_symlink()
            && fs::metadata(&path).is_err()
        {
            warnings.push(format!("Broken symlink skipped: {}", path.display()));
            continue;
        }

        if path.is_dir() {
            collect_markdown_files(root, &path, ext, visited_dirs, out, warnings);
        } else if path.is_file() && path.extension().and_then(|e| e.to_str()) == Some(ext) {
            let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            // Skip Hugo/Zola section index files (`_index.md`) and root-level `index.md`
            if stem == "_index" || (stem == "index" && dir == root) {
                continue;
            }
            out.push(path);
        }
    }
}

fn derive_slug_from_path(content_dir: &Path, file_path: &Path) -> String {
    let rel = file_path.strip_prefix(content_dir).unwrap_or(file_path);
    let stem = rel
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("untitled");

    // Hugo/Astro page bundle: `my-post/index.md` -> `my-post`
    if stem == "index"
        && let Some(parent) = rel.parent()
        && !parent.as_os_str().is_empty()
    {
        return parent.to_string_lossy().replace('\\', "/");
    }

    match rel.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            format!("{}/{}", parent.to_string_lossy().replace('\\', "/"), stem)
        }
        _ => stem.to_string(),
    }
}

pub fn sort_posts(posts: &mut [Post], config: &GalleyConfig) {
    let key = &config.site.sort_by;
    let desc = config.site.sort_desc;
    posts.sort_by(|a, b| {
        let ord = a
            .field_str(key)
            .cmp(&b.field_str(key))
            .then_with(|| a.slug.cmp(&b.slug))
            .then_with(|| a.path.cmp(&b.path));
        if desc { ord.reverse() } else { ord }
    });
}

pub fn load_post_with_slug(path: &Path, slug: String, config: &GalleyConfig) -> Result<Post> {
    let raw =
        fs::read_to_string(path).with_context(|| format!("Failed to read {}", path.display()))?;
    let modified = fs::metadata(path).ok().and_then(|m| m.modified().ok());
    Ok(parse_post_str(
        slug,
        path.to_path_buf(),
        &raw,
        modified,
        config,
    ))
}

pub fn parse_post_str(
    slug: String,
    path: PathBuf,
    raw: &str,
    modified: Option<SystemTime>,
    config: &GalleyConfig,
) -> Post {
    // Detect CRLF by the file's primary line ending (first newline) so one stray CRLF in a code sample doesn't convert an LF file.
    let use_crlf = raw
        .find('\n')
        .is_some_and(|i| i > 0 && raw.as_bytes()[i - 1] == b'\r');
    let without_bom = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let normalized = without_bom.replace("\r\n", "\n");
    let (detected_format, raw_fm, body) = split_frontmatter(&normalized);

    let mut present_keys = HashSet::new();
    let parsed_values: HashMap<String, FieldValue> = match (detected_format, raw_fm.as_deref()) {
        (Some(FrontmatterFormat::Toml), Some(fm)) => {
            parse_toml_fields(fm, &config.frontmatter.fields, &mut present_keys)
        }
        (Some(FrontmatterFormat::Yaml), Some(fm)) => {
            parse_yaml_fields(fm, &config.frontmatter.fields, &mut present_keys)
        }
        _ => HashMap::new(),
    };

    let mut fields = Vec::with_capacity(config.frontmatter.fields.len());
    for spec in &config.frontmatter.fields {
        let val = parsed_values
            .get(&spec.name)
            .cloned()
            .unwrap_or_else(|| empty_field_value(spec.kind));
        fields.push((spec.name.clone(), val));
    }

    Post {
        slug,
        path,
        fields,
        present_keys,
        raw_frontmatter: raw_fm,
        detected_format,
        use_crlf,
        body,
        raw: raw.to_string(),
        modified,
    }
}

/// Surgically serialize a post by updating ONLY the schema keys in `dirty_keys` (or all populated keys for new posts),
/// preserving untouched keys, comments, nested tables/mappings, and line endings.
pub fn serialize_post_surgical(
    original: Option<&Post>,
    updated: &Post,
    dirty_keys: Option<&HashSet<String>>,
    config: &GalleyConfig,
) -> Result<String> {
    let format = updated
        .detected_format
        .unwrap_or(config.frontmatter.format);
    let delim = match format {
        FrontmatterFormat::Yaml => "---",
        FrontmatterFormat::Toml => "+++",
    };

    let mut changed_fields: Vec<(&FieldSpec, &FieldValue)> = Vec::new();
    for spec in &config.frontmatter.fields {
        let Some((_, new_val)) = updated.fields.iter().find(|(k, _)| k == &spec.name) else {
            continue;
        };
        match original {
            None => {
                if spec.required || !new_val.is_effectively_empty() || spec.kind == FieldKind::Bool
                {
                    changed_fields.push((spec, new_val));
                }
            }
            Some(orig) => {
                if let Some(dirty) = dirty_keys
                    && !dirty.contains(&spec.name)
                {
                    continue;
                }
                let old_val = orig
                    .fields
                    .iter()
                    .find(|(k, _)| k == &spec.name)
                    .map(|(_, v)| v);
                let was_present = orig.present_keys.contains(&spec.name);
                if old_val != Some(new_val) && (was_present || !new_val.is_effectively_empty()) {
                    changed_fields.push((spec, new_val));
                }
            }
        }
    }

    // No-op edit on an existing file: return original bytes verbatim!
    if let Some(orig) = original
        && changed_fields.is_empty()
    {
        return Ok(orig.raw.clone());
    }

    let fm_body = match (format, original.and_then(|o| o.raw_frontmatter.as_deref())) {
        (FrontmatterFormat::Toml, Some(existing_toml)) => {
            patch_toml_frontmatter(existing_toml, &changed_fields)?
        }
        (FrontmatterFormat::Toml, None) => patch_toml_frontmatter("", &changed_fields)?,
        (FrontmatterFormat::Yaml, Some(existing_yaml)) => {
            let patched = patch_yaml_frontmatter(
                existing_yaml,
                &changed_fields,
                config.frontmatter.quote_strings,
            );
            if config.frontmatter.quote_strings == QuoteMode::Auto
                && serde_yaml_ng::from_str::<serde_yaml_ng::Value>(&patched).is_err()
                && serde_yaml_ng::from_str::<serde_yaml_ng::Value>(existing_yaml).is_ok()
            {
                bail!("Patched YAML frontmatter would be invalid; refusing to overwrite");
            }
            patched
        }
        (FrontmatterFormat::Yaml, None) => {
            patch_yaml_frontmatter("", &changed_fields, config.frontmatter.quote_strings)
        }
    };

    let mut out = String::new();
    out.push_str(delim);
    out.push('\n');
    out.push_str(fm_body.trim_end_matches('\n'));
    if !fm_body.is_empty() {
        out.push('\n');
    }
    out.push_str(delim);
    out.push_str("\n\n");
    out.push_str(updated.body.trim_start_matches('\n'));
    if !out.ends_with('\n') {
        out.push('\n');
    }

    if original.is_some_and(|o| o.use_crlf) {
        Ok(out.replace('\n', "\r\n"))
    } else {
        Ok(out)
    }
}

fn patch_toml_frontmatter(
    existing: &str,
    changed_fields: &[(&FieldSpec, &FieldValue)],
) -> Result<String> {
    let mut doc: DocumentMut = existing
        .parse()
        .context("Existing TOML frontmatter has syntax errors; refusing to overwrite")?;

    for (spec, val) in changed_fields {
        let existing_is_string = doc
            .get(spec.name.as_str())
            .and_then(|i| i.as_value())
            .is_some_and(|v| v.is_str());

        let item = match val {
            FieldValue::Text(s) => {
                let trimmed = s.trim();
                if spec.kind == FieldKind::Date
                    && !existing_is_string
                    && let Ok(dt) = trimmed.parse::<toml_edit::Datetime>()
                {
                    Item::Value(TomlValue::from(dt))
                } else {
                    Item::Value(TomlValue::from(trimmed))
                }
            }
            FieldValue::Bool(b) => Item::Value(TomlValue::from(*b)),
            FieldValue::List(items) => {
                let mut arr = Array::new();
                for it in items {
                    arr.push(it.as_str());
                }
                Item::Value(TomlValue::Array(arr))
            }
        };
        doc[spec.name.as_str()] = item;
    }

    Ok(doc.to_string())
}

fn patch_yaml_frontmatter(
    existing: &str,
    changed_fields: &[(&FieldSpec, &FieldValue)],
    quote_mode: QuoteMode,
) -> String {
    let mut lines: Vec<String> = if existing.is_empty() {
        Vec::new()
    } else {
        existing.lines().map(|l| l.to_string()).collect()
    };

    for (spec, val) in changed_fields {
        let formatted = format_yaml_field_line(spec, val, quote_mode);

        // Find ALL top-level occurrences (handles `key:`, `key :`, `"key":`, `'key':`, and duplicate keys)
        let mut match_ranges: Vec<(usize, usize)> = Vec::new();
        let mut i = 0;
        while i < lines.len() {
            if let Some(after_colon) = match_yaml_top_level_key(&lines[i], &spec.name) {
                let value_part = strip_yaml_inline_comment(after_colon).trim();
                // Allow flush-left `- ` list items when value is empty, a YAML tag (`!!seq`), or an anchor (`&a`)
                let allow_flush_list = value_part.is_empty()
                    || value_part.starts_with("!!")
                    || value_part.starts_with('&');

                let mut end = i + 1;
                while end < lines.len() {
                    let next = &lines[end];
                    if is_yaml_continuation_line(next, allow_flush_list) {
                        end += 1;
                    } else if next.trim().is_empty() || next.trim_start().starts_with('#') {
                        let mut probe = end + 1;
                        while probe < lines.len()
                            && (lines[probe].trim().is_empty()
                                || lines[probe].trim_start().starts_with('#'))
                        {
                            probe += 1;
                        }
                        if probe < lines.len()
                            && is_yaml_continuation_line(&lines[probe], allow_flush_list)
                        {
                            end = probe + 1;
                        } else {
                            break;
                        }
                    } else {
                        break;
                    }
                }
                match_ranges.push((i, end));
                i = end;
            } else {
                i += 1;
            }
        }

        if match_ranges.is_empty() {
            lines.push(formatted);
        } else {
            // Replace first occurrence and remove any duplicate occurrences in reverse order
            for (idx, (start, end)) in match_ranges.into_iter().enumerate().rev() {
                if idx == 0 {
                    lines.splice(start..end, std::iter::once(formatted.clone()));
                } else {
                    lines.drain(start..end);
                }
            }
        }
    }

    lines.join("\n")
}

/// Match a top-level YAML key line (`key:`, `key :`, `"key":`, `'key':`), returning the slice after `:`.
fn match_yaml_top_level_key<'a>(line: &'a str, target_key: &str) -> Option<&'a str> {
    if line.starts_with(' ') || line.starts_with('\t') || line.starts_with('#') {
        return None;
    }
    let (raw_key, rest) = line.split_once(':')?;
    // In YAML mapping syntax, `:` must be followed by whitespace or EOL
    if !rest.is_empty() && !rest.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    let cleaned_key = raw_key.trim().trim_matches(['"', '\'']);
    if cleaned_key == target_key {
        Some(rest)
    } else {
        None
    }
}

fn strip_yaml_inline_comment(s: &str) -> &str {
    let trimmed = s.trim_start();
    if trimmed.starts_with('#') {
        return "";
    }
    if let Some(pos) = s.find(" #") {
        &s[..pos]
    } else {
        s
    }
}

fn is_yaml_continuation_line(line: &str, allow_flush_list: bool) -> bool {
    if line.starts_with(' ') || line.starts_with('\t') {
        return true;
    }
    if allow_flush_list && (line == "-" || line.starts_with("- ")) {
        return true;
    }
    false
}

fn format_yaml_field_line(spec: &FieldSpec, val: &FieldValue, quote_mode: QuoteMode) -> String {
    match val {
        FieldValue::Text(s) => {
            let trimmed = s.trim();
            if spec.kind == FieldKind::Date {
                let sanitized = trimmed.replace(['\r', '\n'], " ");
                format!("{}: {}", spec.name, sanitized)
            } else {
                format!("{}: {}", spec.name, format_yaml_scalar(trimmed, quote_mode))
            }
        }
        FieldValue::Bool(b) => format!("{}: {}", spec.name, b),
        FieldValue::List(items) => match spec.style {
            ListStyle::Csv => {
                let joined = items.join(", ");
                format!(
                    "{}: {}",
                    spec.name,
                    format_yaml_scalar(&joined, quote_mode)
                )
            }
            ListStyle::YamlArray => {
                let formatted_items: Vec<String> =
                    items.iter().map(|item| format_yaml_flow_item(item)).collect();
                format!("{}: [{}]", spec.name, formatted_items.join(", "))
            }
        },
    }
}

fn format_yaml_scalar(s: &str, quote_mode: QuoteMode) -> String {
    if quote_mode == QuoteMode::Never {
        // Never allow raw newlines or C0 control chars in single-line unquoted scalars
        return s
            .replace("\r\n", " ")
            .replace(['\r', '\n'], " ")
            .chars()
            .filter(|c| !c.is_control())
            .collect();
    }

    let lower = s.to_lowercase();
    let looks_radix_num = lower.starts_with("0x") || lower.starts_with("0o") || lower.starts_with("0b");
    let has_control = s.chars().any(|c| c.is_control());

    let needs_quotes = s.is_empty()
        || has_control
        || s.contains(": ")
        || s.ends_with(':')
        || s.contains(" #")
        || s.contains("\t#")
        || s.contains('"')
        || s.contains('\'')
        || s.starts_with([
            '-', '?', ':', ',', '[', ']', '{', '}', '#', '&', '*', '!', '|', '>', '%', '@', '`',
            ' ',
        ])
        || matches!(
            lower.as_str(),
            "true" | "false" | "null" | "~" | "yes" | "no" | "on" | "off"
        )
        || looks_radix_num
        || s.parse::<f64>().is_ok();

    if needs_quotes {
        let escaped = s
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n")
            .replace('\r', "\\r")
            .replace('\t', "\\t");
        format!("\"{escaped}\"")
    } else {
        s.to_string()
    }
}

fn format_yaml_flow_item(s: &str) -> String {
    let has_flow_chars = s.contains([',', '[', ']', '{', '}']) || s.trim() != s;
    if has_flow_chars {
        let escaped = s
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n");
        format!("\"{escaped}\"")
    } else {
        format_yaml_scalar(s, QuoteMode::Auto)
    }
}

/// Atomically write `content` to `path` (following non-dangling symlinks, refusing read-only files,
/// preserving permissions, fsyncing, and cleaning up temp files on failure).
pub fn write_file_atomic(path: &Path, content: &str) -> Result<()> {
    let target = if fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
    {
        fs::canonicalize(path)
            .with_context(|| format!("Cannot write through broken symlink {}", path.display()))?
    } else {
        path.to_path_buf()
    };

    if let Ok(meta) = fs::metadata(&target)
        && meta.permissions().readonly()
    {
        bail!("Refusing to overwrite read-only file {}", target.display());
    }

    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create directory {}", parent.display()))?;
    }

    let existing_perms = fs::metadata(&target).ok().map(|m| m.permissions());

    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_path = target.with_file_name(format!(".{file_name}.{pid}.{seq}.galley.tmp"));

    let write_res = (|| -> Result<()> {
        let mut f = File::create(&tmp_path)
            .with_context(|| format!("Failed to create temp file {}", tmp_path.display()))?;
        f.write_all(content.as_bytes())
            .with_context(|| format!("Failed to write temp file {}", tmp_path.display()))?;
        f.sync_all()
            .with_context(|| format!("Failed to sync temp file {}", tmp_path.display()))?;
        drop(f);

        if let Some(perms) = existing_perms {
            let _ = fs::set_permissions(&tmp_path, perms);
        }

        fs::rename(&tmp_path, &target).with_context(|| {
            format!(
                "Failed to atomically rename {} to {}",
                tmp_path.display(),
                target.display()
            )
        })?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }

    write_res
}

pub fn save_new_post(post: &Post, config: &GalleyConfig) -> Result<String> {
    let serialized = serialize_post_surgical(None, post, None, config)?;
    write_file_atomic(&post.path, &serialized)?;
    Ok(serialized)
}

pub fn save_edited_post(
    original: &Post,
    updated: &Post,
    dirty_keys: &HashSet<String>,
    config: &GalleyConfig,
) -> Result<String> {
    let serialized = serialize_post_surgical(Some(original), updated, Some(dirty_keys), config)?;
    write_file_atomic(&updated.path, &serialized)?;
    Ok(serialized)
}

const MAX_TRASH_PREVIEW_BYTES: u64 = 64 * 1024;
const LEGACY_TITLE_PROBE_BYTES: u64 = 4 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TrashMeta {
    original_rel_path: Option<String>,
    slug: String,
    title: String,
    trashed_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashedPost {
    pub trash_path: PathBuf,
    pub meta_path: PathBuf,
    pub slug: String,
    pub title: String,
    pub trashed_at: String,
    pub original_rel_path: Option<PathBuf>,
    pub size_bytes: u64,
    sort_ts_ms: i64,
    sort_seq: u64,
    sort_name: String,
}

/// Validate `.galley` and `.galley/trash` are non-symlink directories inside `repo_root`.
fn validated_trash_dir(repo_root: &Path, create_if_missing: bool) -> Result<Option<PathBuf>> {
    let canon_root = fs::canonicalize(repo_root)
        .with_context(|| format!("Failed to resolve repository root {}", repo_root.display()))?;

    let galley_dir = repo_root.join(".galley");
    match fs::symlink_metadata(&galley_dir) {
        Ok(meta) => {
            if !meta.file_type().is_dir() {
                bail!("Refusing to use non-directory or symlinked .galley path.");
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            if !create_if_missing {
                return Ok(None);
            }
            fs::create_dir(&galley_dir)
                .with_context(|| format!("Failed to create {}", galley_dir.display()))?;
        }
        Err(err) => {
            return Err(err)
                .with_context(|| format!("Failed to inspect {}", galley_dir.display()));
        }
    }

    let trash_dir = galley_dir.join("trash");
    match fs::symlink_metadata(&trash_dir) {
        Ok(meta) => {
            if !meta.file_type().is_dir() {
                bail!("Refusing to use non-directory or symlinked .galley/trash path.");
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            if !create_if_missing {
                return Ok(None);
            }
            fs::create_dir(&trash_dir)
                .with_context(|| format!("Failed to create {}", trash_dir.display()))?;
        }
        Err(err) => {
            return Err(err)
                .with_context(|| format!("Failed to inspect {}", trash_dir.display()));
        }
    }

    let canon_trash = fs::canonicalize(&trash_dir)
        .with_context(|| format!("Failed to resolve {}", trash_dir.display()))?;
    if !canon_trash.starts_with(&canon_root) {
        bail!("Refusing to use .galley/trash outside the repository root.");
    }
    Ok(Some(canon_trash))
}

fn is_safe_rel_path(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    if raw.is_empty() || raw.ends_with('/') || raw.ends_with('\\') {
        return false;
    }
    let mut has_normal = false;
    for comp in path.components() {
        match comp {
            Component::Normal(s) if !s.is_empty() => has_normal = true,
            Component::CurDir => {}
            _ => return false,
        }
    }
    has_normal
}

/// Sidecar path appended to the FULL filename (`foo.md` -> `foo.md.meta.json`) so files
/// differing only by extension (`foo.md` vs `foo.mdx`) never collide.
fn sidecar_meta_path(trash_file: &Path) -> PathBuf {
    let mut name = trash_file.as_os_str().to_os_string();
    name.push(".meta.json");
    PathBuf::from(name)
}

fn legacy_sidecar_meta_path(trash_file: &Path) -> PathBuf {
    trash_file.with_extension("meta.json")
}

/// Move a deleted post to `<repo_root>/.galley/trash/<timestamp>-<slug>-<seq>.<ext>`
/// and store a `.meta.json` sidecar with its original relative path and title for restoration.
pub fn trash_post(
    repo_root: &Path,
    content_dir: &Path,
    post_path: &Path,
    slug: &str,
    title: &str,
) -> Result<PathBuf> {
    let post_meta = fs::symlink_metadata(post_path)
        .with_context(|| format!("Failed to inspect {}", post_path.display()))?;
    if !post_meta.file_type().is_file() {
        bail!("Refusing to trash symlink or non-regular file '{}'.", post_path.display());
    }

    let trash_dir = validated_trash_dir(repo_root, true)?
        .context("Trash directory could not be initialized")?;

    let now = Local::now();
    let stamp = now.format("%Y%m%d-%H%M%S-%3f");
    let trashed_at = now.format("%Y-%m-%d %H:%M").to_string();
    let safe_slug: String = slug
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let safe_slug = if safe_slug.is_empty() {
        "post".to_string()
    } else {
        safe_slug
    };
    let ext = post_path
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| !e.is_empty() && e.chars().all(|c| c.is_ascii_alphanumeric()))
        .unwrap_or("md");

    let canon_content = fs::canonicalize(content_dir).unwrap_or_else(|_| content_dir.to_path_buf());
    let canon_post = fs::canonicalize(post_path).unwrap_or_else(|_| post_path.to_path_buf());
    let original_rel_path = canon_post
        .strip_prefix(&canon_content)
        .ok()
        .or_else(|| post_path.strip_prefix(content_dir).ok())
        .filter(|p| is_safe_rel_path(p))
        .map(|p| {
            p.components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/")
        });

    let mut dest = PathBuf::new();
    let mut meta_dest = PathBuf::new();
    for _ in 0..10_000 {
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = trash_dir.join(format!("{stamp}-{safe_slug}-{seq}.{ext}"));
        let candidate_meta = sidecar_meta_path(&candidate);
        if !candidate.exists() && !candidate_meta.exists() {
            dest = candidate;
            meta_dest = candidate_meta;
            break;
        }
    }
    if dest.as_os_str().is_empty() {
        bail!(
            "Could not allocate a unique filename inside {}",
            trash_dir.display()
        );
    }

    if fs::rename(post_path, &dest).is_err() {
        fs::copy(post_path, &dest)
            .with_context(|| format!("Failed to copy {} to trash", post_path.display()))?;
        fs::remove_file(post_path)
            .with_context(|| format!("Failed to remove {}", post_path.display()))?;
    }

    let meta = TrashMeta {
        original_rel_path,
        slug: slug.to_string(),
        title: if title.trim().is_empty() {
            slug.to_string()
        } else {
            title.to_string()
        },
        trashed_at,
    };
    if let Ok(json) = serde_json::to_string_pretty(&meta) {
        let _ = write_file_atomic(&meta_dest, &json);
    }

    Ok(dest)
}

/// List all trashed posts inside `<repo_root>/.galley/trash/`, sorted newest first.
/// Previews are loaded lazily via `load_trashed_preview` to avoid copying file contents on every frame.
pub fn list_trashed_posts(repo_root: &Path, config: &GalleyConfig) -> Result<Vec<TrashedPost>> {
    let Some(trash_dir) = validated_trash_dir(repo_root, false)? else {
        return Ok(Vec::new());
    };

    let mut items = Vec::new();
    for entry in fs::read_dir(&trash_dir)
        .with_context(|| format!("Failed to read {}", trash_dir.display()))?
    {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        let Ok(sym_meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !sym_meta.file_type().is_file() {
            continue;
        }
        let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if fname.starts_with('.') || fname.ends_with(".meta.json") {
            continue;
        }

        let primary_meta = sidecar_meta_path(&path);
        let legacy_meta = legacy_sidecar_meta_path(&path);
        let (meta_path, sidecar) = if let Some(m) = read_trash_meta(&primary_meta) {
            (primary_meta, Some(m))
        } else if let Some(m) = read_trash_meta(&legacy_meta) {
            (legacy_meta, Some(m))
        } else {
            (primary_meta, None)
        };

        let size_bytes = sym_meta.len();
        let mtime = sym_meta.modified().ok();
        let (fallback_ts, fallback_slug, sort_ts_ms, sort_seq) =
            parse_trash_filename(fname, mtime);

        let (slug, title, trashed_at, original_rel_path) = match sidecar {
            Some(m) => {
                let rel = m
                    .original_rel_path
                    .map(PathBuf::from)
                    .filter(|p| is_safe_rel_path(p));
                (m.slug, m.title, m.trashed_at, rel)
            }
            None => {
                let probe = read_capped_preview(&path, LEGACY_TITLE_PROBE_BYTES);
                let parsed = parse_post_str(
                    fallback_slug.clone(),
                    path.clone(),
                    &probe,
                    mtime,
                    config,
                );
                let title = parsed.title();
                (fallback_slug, title, fallback_ts, None)
            }
        };

        let sort_name = fname.to_string();
        items.push(TrashedPost {
            trash_path: path,
            meta_path,
            slug,
            title,
            trashed_at,
            original_rel_path,
            size_bytes,
            sort_ts_ms,
            sort_seq,
            sort_name,
        });
    }

    items.sort_by(|a, b| {
        b.sort_ts_ms
            .cmp(&a.sort_ts_ms)
            .then_with(|| b.sort_seq.cmp(&a.sort_seq))
            .then_with(|| b.sort_name.cmp(&a.sort_name))
    });
    Ok(items)
}

/// Lazily load a capped preview of a single trashed post (expanding tabs for terminal display).
pub fn load_trashed_preview(repo_root: &Path, item: &TrashedPost) -> String {
    match validate_trash_entry_path(repo_root, &item.trash_path) {
        Ok(valid_path) => read_capped_preview(&valid_path, MAX_TRASH_PREVIEW_BYTES).replace('\t', "    "),
        Err(err) => format!("(Preview unavailable: {err})"),
    }
}

fn read_trash_meta(meta_path: &Path) -> Option<TrashMeta> {
    let sym = fs::symlink_metadata(meta_path).ok()?;
    if !sym.file_type().is_file() {
        return None;
    }
    let raw = fs::read_to_string(meta_path).ok()?;
    serde_json::from_str::<TrashMeta>(&raw).ok()
}

/// Restore a trashed post back to `content_dir` without ever overwriting an existing file
/// or creating directories outside `content_dir`.
pub fn restore_trashed_post(
    repo_root: &Path,
    content_dir: &Path,
    item: &TrashedPost,
) -> Result<PathBuf> {
    let trash_file = validate_trash_entry_path(repo_root, &item.trash_path)?;
    fs::create_dir_all(content_dir)
        .with_context(|| format!("Failed to create content dir {}", content_dir.display()))?;
    let canon_content = fs::canonicalize(content_dir)
        .with_context(|| format!("Failed to resolve content dir {}", content_dir.display()))?;

    let fallback_rel = {
        let ext = trash_file
            .extension()
            .and_then(|e| e.to_str())
            .filter(|e| !e.is_empty() && e.chars().all(|c| c.is_ascii_alphanumeric()))
            .unwrap_or("md");
        let safe = slugify(&item.slug);
        let stem = if safe.is_empty() { "restored" } else { &safe };
        PathBuf::from(format!("{stem}.{ext}"))
    };

    let primary_rel = match &item.original_rel_path {
        Some(rel) if is_safe_rel_path(rel) => rel.clone(),
        _ => fallback_rel.clone(),
    };

    // Try the original relative path first; if a tampered/blocked directory structure prevents
    // restoring there, fall back cleanly to the content root using the slug filename.
    match try_restore_into_rel(repo_root, content_dir, &canon_content, &trash_file, item, &primary_rel) {
        Ok(path) => Ok(path),
        Err(primary_err) if primary_rel != fallback_rel => {
            try_restore_into_rel(
                repo_root,
                content_dir,
                &canon_content,
                &trash_file,
                item,
                &fallback_rel,
            )
            .map_err(|_| primary_err)
        }
        Err(err) => Err(err),
    }
}

fn try_restore_into_rel(
    repo_root: &Path,
    content_dir: &Path,
    canon_content: &Path,
    trash_file: &Path,
    item: &TrashedPost,
    desired_rel: &Path,
) -> Result<PathBuf> {
    for attempt in 0..10_000usize {
        let rel_candidate = candidate_restore_rel_path(desired_rel, attempt);
        let rel_parent = rel_candidate.parent().unwrap_or_else(|| Path::new(""));
        ensure_safe_parent_dir(content_dir, canon_content, rel_parent)?;

        let candidate = content_dir.join(&rel_candidate);

        // Prefer atomic hard-link + unlink so we never overwrite an existing file.
        match fs::hard_link(trash_file, &candidate) {
            Ok(()) => {
                if let Err(rm_err) = fs::remove_file(trash_file) {
                    let _ = fs::remove_file(&candidate);
                    return Err(rm_err).with_context(|| {
                        format!(
                            "Restore aborted because {} could not be removed from trash",
                            trash_file.display()
                        )
                    });
                }
                remove_trash_sidecar_if_valid(repo_root, &item.meta_path);
                return Ok(candidate);
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(_) => {
                // Cross-device fallback: open source BEFORE creating destination so an unreadable
                // source never leaves an empty 0-byte file in content_dir.
                let mut src = File::open(trash_file).with_context(|| {
                    format!("Failed to open trashed file {}", trash_file.display())
                })?;
                match OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&candidate)
                {
                    Ok(mut dst) => {
                        if let Err(copy_err) = std::io::copy(&mut src, &mut dst)
                            .and_then(|_| dst.sync_all())
                        {
                            drop(dst);
                            let _ = fs::remove_file(&candidate);
                            return Err(copy_err).with_context(|| {
                                format!("Failed to write restored file {}", candidate.display())
                            });
                        }
                        drop(dst);
                        if let Err(rm_err) = fs::remove_file(trash_file) {
                            let _ = fs::remove_file(&candidate);
                            return Err(rm_err).with_context(|| {
                                format!(
                                    "Restore aborted because {} could not be removed from trash",
                                    trash_file.display()
                                )
                            });
                        }
                        remove_trash_sidecar_if_valid(repo_root, &item.meta_path);
                        return Ok(candidate);
                    }
                    Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
                    Err(err) => {
                        return Err(err).with_context(|| {
                            format!("Failed to restore post to {}", candidate.display())
                        });
                    }
                }
            }
        }
    }

    bail!("Could not find a free filename to restore '{}'.", item.slug)
}

/// Create nested parent directories one component at a time, refusing to traverse any symlink
/// or create directories outside `canon_content`.
fn ensure_safe_parent_dir(
    content_dir: &Path,
    canon_content: &Path,
    rel_parent: &Path,
) -> Result<()> {
    let mut cur = content_dir.to_path_buf();
    for comp in rel_parent.components() {
        match comp {
            Component::CurDir => continue,
            Component::Normal(seg) => {
                cur.push(seg);
                match fs::symlink_metadata(&cur) {
                    Ok(meta) => {
                        if !meta.file_type().is_dir() {
                            bail!(
                                "Refusing to restore through symlink or non-directory '{}'.",
                                cur.display()
                            );
                        }
                    }
                    Err(err) if err.kind() == ErrorKind::NotFound => {
                        fs::create_dir(&cur).with_context(|| {
                            format!("Failed to create directory {}", cur.display())
                        })?;
                    }
                    Err(err) => {
                        return Err(err)
                            .with_context(|| format!("Failed to inspect {}", cur.display()));
                    }
                }
            }
            _ => bail!("Refusing unsafe restore path '{}'.", rel_parent.display()),
        }
    }
    let canon_cur = fs::canonicalize(&cur)
        .with_context(|| format!("Failed to resolve directory {}", cur.display()))?;
    if !canon_cur.starts_with(canon_content) {
        bail!("Refusing to restore outside the configured content directory.");
    }
    Ok(())
}

/// Permanently remove a single trashed post and its sidecar metadata from `.galley/trash/`.
pub fn permanently_delete_trashed(repo_root: &Path, item: &TrashedPost) -> Result<()> {
    let trash_file = validate_trash_entry_path(repo_root, &item.trash_path)?;
    fs::remove_file(&trash_file)
        .with_context(|| format!("Failed to delete {}", trash_file.display()))?;
    remove_trash_sidecar_if_valid(repo_root, &item.meta_path);
    Ok(())
}

/// Permanently remove every regular file inside `<repo_root>/.galley/trash/`.
pub fn empty_trash(repo_root: &Path) -> Result<usize> {
    let Some(trash_dir) = validated_trash_dir(repo_root, false)? else {
        return Ok(0);
    };

    let mut deleted_posts = 0usize;
    for entry in fs::read_dir(&trash_dir)
        .with_context(|| format!("Failed to read {}", trash_dir.display()))?
    {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        let Ok(sym_meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        // Never follow symlinks or recurse into subdirectories.
        if !sym_meta.file_type().is_file() {
            continue;
        }
        let fname = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
        fs::remove_file(&path).with_context(|| format!("Failed to delete {}", path.display()))?;
        if !fname.starts_with('.') && !fname.ends_with(".meta.json") {
            deleted_posts += 1;
        }
    }
    Ok(deleted_posts)
}

fn validate_trash_entry_path(repo_root: &Path, entry_path: &Path) -> Result<PathBuf> {
    let canon_trash = validated_trash_dir(repo_root, false)?
        .context("Trash directory does not exist")?;
    let sym_meta = fs::symlink_metadata(entry_path)
        .with_context(|| format!("Trashed file {} not found", entry_path.display()))?;
    if !sym_meta.file_type().is_file() {
        bail!("Refusing to operate on non-regular trash entry.");
    }
    let parent = entry_path
        .parent()
        .context("Trash entry missing parent directory")?;
    let canon_parent = fs::canonicalize(parent)
        .with_context(|| format!("Failed to resolve parent of {}", entry_path.display()))?;
    if canon_parent != canon_trash {
        bail!("Refusing to operate outside .galley/trash.");
    }
    let fname = entry_path
        .file_name()
        .context("Trash entry missing filename")?;
    Ok(canon_trash.join(fname))
}

fn remove_trash_sidecar_if_valid(repo_root: &Path, meta_path: &Path) {
    if let Ok(valid) = validate_trash_entry_path(repo_root, meta_path) {
        let _ = fs::remove_file(valid);
    }
}

fn candidate_restore_rel_path(desired_rel: &Path, attempt: usize) -> PathBuf {
    if attempt == 0 {
        return desired_rel.to_path_buf();
    }
    let suffix = if attempt == 1 {
        "-restored".to_string()
    } else {
        format!("-restored-{attempt}")
    };
    let stem = desired_rel
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("post");
    let ext = desired_rel
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("md");

    // Preserve page-bundle shape (`slug/index.md` -> `slug-restored/index.md`).
    if stem.eq_ignore_ascii_case("index")
        && let Some(parent) = desired_rel.parent()
        && let Some(dir_name) = parent.file_name().and_then(|n| n.to_str())
        && !dir_name.is_empty()
    {
        let new_dir = match parent.parent() {
            Some(grand) if !grand.as_os_str().is_empty() => {
                grand.join(format!("{dir_name}{suffix}"))
            }
            _ => PathBuf::from(format!("{dir_name}{suffix}")),
        };
        return new_dir.join(format!("{stem}.{ext}"));
    }

    let new_name = format!("{stem}{suffix}.{ext}");
    match desired_rel.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(new_name),
        _ => PathBuf::from(new_name),
    }
}

fn read_capped_preview(path: &Path, max_bytes: u64) -> String {
    let Ok(file) = File::open(path) else {
        return String::new();
    };
    let mut buf = Vec::new();
    let _ = file.take(max_bytes + 1).read_to_end(&mut buf);
    let truncated = buf.len() as u64 > max_bytes;
    if truncated {
        buf.truncate(max_bytes as usize);
    }
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if truncated {
        text.push_str("\n\n...(preview truncated at 64 KiB)...");
    }
    text
}

fn parse_trash_filename(fname: &str, mtime: Option<SystemTime>) -> (String, String, i64, u64) {
    let mtime_ms = mtime
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let stem = Path::new(fname)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(fname);
    // Pattern: YYYYMMDD-HHMMSS-mmm-<slug>-<seq>
    let parts: Vec<&str> = stem.splitn(4, '-').collect();
    if parts.len() == 4
        && parts[0].len() == 8
        && parts[0].chars().all(|c| c.is_ascii_digit())
        && parts[1].len() == 6
        && parts[1].chars().all(|c| c.is_ascii_digit())
        && parts[2].len() == 3
        && parts[2].chars().all(|c| c.is_ascii_digit())
    {
        let ts = format!(
            "{}-{}-{} {}:{}",
            &parts[0][0..4],
            &parts[0][4..6],
            &parts[0][6..8],
            &parts[1][0..2],
            &parts[1][2..4]
        );
        let parsed_ts_ms = chrono::NaiveDateTime::parse_from_str(
            &format!("{}-{}-{}", parts[0], parts[1], parts[2]),
            "%Y%m%d-%H%M%S-%3f",
        )
        .map(|dt| dt.and_utc().timestamp_millis())
        .unwrap_or(mtime_ms);
        let (slug_part, seq_num) = match parts[3].rsplit_once('-') {
            Some((prefix, seq)) if !prefix.is_empty() => match seq.parse::<u64>() {
                Ok(n) => (prefix, n),
                Err(_) => (parts[3], 0),
            },
            _ => (parts[3], 0),
        };
        return (ts, slug_part.to_string(), parsed_ts_ms, seq_num);
    }

    let ts = mtime
        .map(|t| {
            let dt: DateTime<Local> = t.into();
            dt.format("%Y-%m-%d %H:%M").to_string()
        })
        .unwrap_or_else(|| "unknown".to_string());
    (ts, stem.to_string(), mtime_ms, 0)
}

pub fn render_template(config: &GalleyConfig, title: &str, slug: &str, date: &str) -> String {
    // Replace single-pass so a title containing `{slug}` or `{date}` isn't re-expanded.
    let template = &config.template.body;
    let mut out = String::with_capacity(template.len() + title.len());
    let mut rest = template.as_str();
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("{title}") {
            out.push_str(title);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("{slug}") {
            out.push_str(slug);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("{date}") {
            out.push_str(date);
            rest = after;
        } else if let Some(ch) = rest.chars().next() {
            out.push(ch);
            rest = &rest[ch.len_utf8()..];
        }
    }
    out
}

pub fn empty_field_value(kind: FieldKind) -> FieldValue {
    match kind {
        FieldKind::String | FieldKind::Date => FieldValue::Text(String::new()),
        FieldKind::List => FieldValue::List(Vec::new()),
        FieldKind::Bool => FieldValue::Bool(false),
    }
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
        FieldKind::Bool => FieldValue::Bool(spec.default.as_deref() == Some("true")),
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

    let is_taken = |name: &str| {
        content_dir.join(format!("{name}.{ext}")).exists()
            || content_dir.join(name).join(format!("index.{ext}")).exists()
            || content_dir.join(name).join(format!("_index.{ext}")).exists()
    };

    if !is_taken(&base) {
        return Ok(base);
    }

    for n in 2..=999 {
        let candidate = format!("{base}-{n}");
        if !is_taken(&candidate) {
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

fn split_frontmatter(normalized: &str) -> (Option<FrontmatterFormat>, Option<String>, String) {
    let (format, delim) = if normalized.starts_with("---\n") {
        (FrontmatterFormat::Yaml, "---")
    } else if normalized.starts_with("+++\n") {
        (FrontmatterFormat::Toml, "+++")
    } else {
        return (None, None, normalized.to_string());
    };

    let lines: Vec<&str> = normalized.lines().collect();
    // Closing delimiter MUST start at column 0 (`trim_end()` only), never indented inside a block scalar!
    let Some(end_idx) = lines.iter().skip(1).position(|l| l.trim_end() == delim) else {
        return (None, None, normalized.to_string());
    };
    let closing_line = end_idx + 1;
    let fm = lines[1..closing_line].join("\n");
    let body = lines[closing_line + 1..]
        .join("\n")
        .trim_start_matches('\n')
        .to_string();
    (Some(format), Some(fm), body)
}

fn parse_toml_fields(
    fm: &str,
    specs: &[FieldSpec],
    present_keys: &mut HashSet<String>,
) -> HashMap<String, FieldValue> {
    let mut out = HashMap::new();
    let Ok(doc) = fm.parse::<DocumentMut>() else {
        return out;
    };

    for spec in specs {
        let Some(item) = doc.get(spec.name.as_str()) else {
            continue;
        };
        present_keys.insert(spec.name.clone());
        let val = match (spec.kind, item.as_value()) {
            (FieldKind::Bool, Some(TomlValue::Boolean(b))) => FieldValue::Bool(*b.value()),
            (FieldKind::List, Some(TomlValue::Array(arr))) => {
                let items = arr
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect();
                FieldValue::List(items)
            }
            (FieldKind::List, Some(TomlValue::String(s))) => {
                FieldValue::List(parse_csv_list(s.value()))
            }
            (FieldKind::Date, Some(TomlValue::Datetime(dt))) => {
                FieldValue::Text(dt.value().to_string())
            }
            (_, Some(TomlValue::String(s))) => FieldValue::Text(s.value().to_string()),
            (_, Some(other)) => FieldValue::Text(other.to_string().trim().to_string()),
            _ => empty_field_value(spec.kind),
        };
        out.insert(spec.name.clone(), val);
    }

    out
}

fn parse_yaml_fields(
    fm: &str,
    specs: &[FieldSpec],
    present_keys: &mut HashSet<String>,
) -> HashMap<String, FieldValue> {
    let mut out = HashMap::new();

    if let Ok(serde_yaml_ng::Value::Mapping(map)) =
        serde_yaml_ng::from_str::<serde_yaml_ng::Value>(fm)
    {
        for spec in specs {
            let key = serde_yaml_ng::Value::String(spec.name.clone());
            let Some(raw_val) = map.get(&key) else {
                continue;
            };
            present_keys.insert(spec.name.clone());
            let val = yaml_value_to_field(raw_val, spec.kind);
            out.insert(spec.name.clone(), val);
        }
        return out;
    }

    // Fallback path for non-strict hand-rolled YAML (e.g., unquoted colons like `title: Foo: Bar`)
    let mut fallback_map: HashMap<String, String> = HashMap::new();
    let mut current_list_key: Option<String> = None;
    for raw_line in fm.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with("- ")
            && let Some(key) = &current_list_key
        {
            let item = unquote(strip_yaml_inline_comment(trimmed[2..].trim()).trim());
            fallback_map
                .entry(key.clone())
                .and_modify(|e| {
                    if !e.is_empty() {
                        e.push_str(", ");
                    }
                    e.push_str(&item);
                })
                .or_insert(item);
            continue;
        }
        if !raw_line.starts_with(' ')
            && !raw_line.starts_with('\t')
            && let Some((k, v)) = raw_line.split_once(':')
        {
            let key = k.trim().trim_matches(['"', '\'']).to_string();
            let val = strip_yaml_inline_comment(v).trim();
            if val.is_empty() {
                current_list_key = Some(key.clone());
                fallback_map.entry(key).or_default();
            } else {
                current_list_key = None;
                fallback_map.insert(key, val.to_string());
            }
        }
    }

    for spec in specs {
        if let Some(raw_val) = fallback_map.get(&spec.name) {
            present_keys.insert(spec.name.clone());
            let val = match spec.kind {
                FieldKind::String | FieldKind::Date => FieldValue::Text(unquote(raw_val)),
                FieldKind::Bool => FieldValue::Bool(raw_val.eq_ignore_ascii_case("true")),
                FieldKind::List => FieldValue::List(parse_list_value(raw_val)),
            };
            out.insert(spec.name.clone(), val);
        }
    }

    out
}

fn yaml_value_to_field(val: &serde_yaml_ng::Value, kind: FieldKind) -> FieldValue {
    match kind {
        FieldKind::Bool => match val {
            serde_yaml_ng::Value::Bool(b) => FieldValue::Bool(*b),
            serde_yaml_ng::Value::String(s) => FieldValue::Bool(s.eq_ignore_ascii_case("true")),
            _ => FieldValue::Bool(false),
        },
        FieldKind::List => match val {
            serde_yaml_ng::Value::Sequence(seq) => FieldValue::List(
                seq.iter()
                    .filter_map(|v| match v {
                        serde_yaml_ng::Value::String(s) => Some(s.clone()),
                        serde_yaml_ng::Value::Number(n) => Some(n.to_string()),
                        serde_yaml_ng::Value::Bool(b) => Some(b.to_string()),
                        _ => None,
                    })
                    .collect(),
            ),
            serde_yaml_ng::Value::String(s) => FieldValue::List(parse_csv_list(s)),
            _ => FieldValue::List(Vec::new()),
        },
        FieldKind::String | FieldKind::Date => match val {
            serde_yaml_ng::Value::String(s) => FieldValue::Text(s.trim().to_string()),
            serde_yaml_ng::Value::Number(n) => FieldValue::Text(n.to_string()),
            serde_yaml_ng::Value::Bool(b) => FieldValue::Text(b.to_string()),
            serde_yaml_ng::Value::Null => FieldValue::Text(String::new()),
            other => FieldValue::Text(
                serde_yaml_ng::to_string(other)
                    .unwrap_or_default()
                    .trim()
                    .to_string(),
            ),
        },
    }
}

pub fn parse_csv_list(s: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    s.split(',')
        .map(|part| unquote(part.trim()))
        .filter(|part| !part.is_empty() && seen.insert(part.to_lowercase()))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::detect_config;

    #[test]
    fn slugifies_titles_cleanly() {
        assert_eq!(
            slugify("Distributed Chat App - Complete!"),
            "distributed-chat-app-complete"
        );
        assert_eq!(slugify("  Rust & Ratatui 101  "), "rust-ratatui-101");
    }

    #[test]
    fn indented_dashes_in_block_scalar_do_not_split_frontmatter() {
        let cfg = detect_config(Path::new("/tmp/none"));
        let raw = "---\ntitle: Demo\ndescription: |\n  intro\n  ---\n  more\ndate: 2026-01-01\n---\n\nBody.\n";
        let post = parse_post_str("d".into(), PathBuf::from("d.md"), raw, None, &cfg);
        assert_eq!(post.date(), "2026-01-01");
        assert!(post.description().contains("intro"));
        assert!(post.description().contains("more"));
        assert_eq!(post.body.trim(), "Body.");
    }

    #[test]
    fn quoted_keys_comments_on_flush_lists_and_dirty_only_patching_work() {
        let cfg = detect_config(Path::new("/tmp/none"));
        let raw = "---\n\"title\": Old\ndate: 2026-12-16\ntags: # mine\n- rust\n- go\n---\n\nBody.\n";
        let orig = parse_post_str("d".into(), PathBuf::from("d.md"), raw, None, &cfg);
        let mut updated = orig.clone();
        updated.fields[0].1 = FieldValue::Text("New Title".into());
        updated.fields[3].1 = FieldValue::List(vec!["#rust".into(), "c#".into()]);
        let dirty: HashSet<String> = ["title", "tags"].into_iter().map(String::from).collect();

        let out = serialize_post_surgical(Some(&orig), &updated, Some(&dirty), &cfg).unwrap();
        assert!(!out.contains("\"title\":"));
        assert!(out.contains("title: New Title\n"));
        assert!(!out.contains("\n- rust"));
        assert!(out.contains("tags: \"#rust, c#\"\n"));
        let fm_block = out.split("---\n").nth(1).unwrap();
        assert!(serde_yaml_ng::from_str::<serde_yaml_ng::Value>(fm_block).is_ok());
    }

    #[test]
    fn surgical_toml_roundtrip_preserves_zola_tables_and_datetimes() {
        let mut cfg = detect_config(Path::new("/tmp/none"));
        cfg.frontmatter.format = FrontmatterFormat::Toml;
        let raw = "+++\ntitle = \"Back\\\\slash\"\ndate = 2026-12-16\n\n[taxonomies]\ntags = [\"rust\", \"zola\"]\n\n[extra]\ncustom = true\n+++\n\nHello Zola\n";
        let orig = parse_post_str("z".into(), PathBuf::from("z.md"), raw, None, &cfg);
        let mut updated = orig.clone();
        updated.fields[0].1 = FieldValue::Text("Updated\\Title".into());
        let dirty: HashSet<String> = ["title".to_string()].into_iter().collect();

        let out = serialize_post_surgical(Some(&orig), &updated, Some(&dirty), &cfg).unwrap();
        let reparsed = parse_post_str("z".into(), PathBuf::from("z.md"), &out, None, &cfg);
        assert_eq!(reparsed.title(), "Updated\\Title");
        assert!(out.contains("date = 2026-12-16\n"));
        assert!(out.contains("[taxonomies]\ntags = [\"rust\", \"zola\"]"));
    }

    #[test]
    fn surgical_yaml_roundtrip_preserves_nested_blocks_comments_and_quotes() {
        let cfg = detect_config(Path::new("/tmp/none"));
        let raw = "\u{feff}---\n# Keep this comment\ntitle: \"Rust: a story\"\ndate: 2026-12-16\ntags: rust, ratatui\nauthor:\n  name: Kay\n  url: https://example.com\naliases:\n  - /old\n  - /older\n---\n\n## Hello\n\nBody text.\n";
        let orig = parse_post_str("hello".into(), PathBuf::from("hello.md"), raw, None, &cfg);
        assert_eq!(orig.title(), "Rust: a story");
        let mut updated = orig.clone();
        updated.fields[3].1 = FieldValue::List(vec!["rust".into(), "tui".into()]);
        let out = serialize_post_surgical(Some(&orig), &updated, None, &cfg).unwrap();
        assert!(!out.starts_with('\u{feff}'));
        assert!(out.contains("# Keep this comment\n"));
        assert!(out.contains("title: \"Rust: a story\"\n"));
        assert!(out.contains("tags: rust, tui\n"));
        assert!(out.contains("author:\n  name: Kay\n  url: https://example.com\n"));
        assert!(out.contains("aliases:\n  - /old\n  - /older\n"));
        assert!(!out.contains("description:"));
    }

    #[test]
    fn surgical_yaml_handles_comments_and_tags_before_flush_lists_and_quoting_modes() {
        let mut cfg = detect_config(Path::new("/tmp/none"));
        let raw = "---\ntitle: Old\ndate: 2026-12-16\ntags: !!seq\n# my tags\n- rust\n- go\ndescription: |\n  First para.\n\n  Second para.\n---\n\nHi\n";
        let orig = parse_post_str("p".into(), PathBuf::from("p.md"), raw, None, &cfg);
        let mut updated = orig.clone();
        updated.fields[0].1 = FieldValue::Text("Rust: a story".into());
        updated.fields[2].1 = FieldValue::Text("Short summary".into());
        updated.fields[3].1 = FieldValue::List(vec!["rust".into(), "tui".into()]);

        cfg.frontmatter.quote_strings = QuoteMode::Auto;
        let auto_out = serialize_post_surgical(Some(&orig), &updated, None, &cfg).unwrap();
        assert!(auto_out.contains("title: \"Rust: a story\"\n"));
        assert!(!auto_out.contains("- rust"));
        assert!(!auto_out.contains("Second para"));
        let fm_block = auto_out.split("---\n").nth(1).unwrap();
        assert!(serde_yaml_ng::from_str::<serde_yaml_ng::Value>(fm_block).is_ok());

        cfg.frontmatter.quote_strings = QuoteMode::Never;
        let never_out = serialize_post_surgical(Some(&orig), &updated, None, &cfg).unwrap();
        assert!(never_out.contains("title: Rust: a story\n"));
    }

    #[test]
    fn computes_unified_diff_hunks() {
        let lines = compute_diff_hunks("hello\nworld\n", "hello\ngalley\n");
        assert!(lines.iter().any(|l| l.tag == DiffTag::HunkHeader));
        assert!(lines.iter().any(|l| l.tag == DiffTag::Delete && l.content == "world"));
        assert!(lines.iter().any(|l| l.tag == DiffTag::Insert && l.content == "galley"));
    }

    #[test]
    fn trash_list_restore_collision_and_permanent_delete_work_safely() {
        let base = std::env::temp_dir().join(format!(
            "galley-trash-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let content_dir = base.join("posts");
        let nested_dir = content_dir.join("2026");
        fs::create_dir_all(&nested_dir).unwrap();
        let cfg = detect_config(&base);

        // 1. Trash a nested post and verify metadata sidecar + listing
        let post_path = nested_dir.join("hello.md");
        let body = "---\ntitle: Hello Trash\ndate: 2026-12-16\n---\n\nOriginal body.\n";
        fs::write(&post_path, body).unwrap();
        trash_post(&base, &content_dir, &post_path, "2026/hello", "Hello Trash").unwrap();
        assert!(!post_path.exists());

        // 2. Also drop a legacy trash file without a `.meta.json` sidecar
        let legacy = base
            .join(".galley/trash")
            .join("20260101-093000-000-old-note-0.md");
        fs::write(&legacy, "---\ntitle: Old Note\n---\n\nLegacy content.\n").unwrap();

        let listed = list_trashed_posts(&base, &cfg).unwrap();
        assert_eq!(listed.len(), 2);
        let newest = &listed[0];
        assert_eq!(newest.title, "Hello Trash");
        assert_eq!(
            newest.original_rel_path.as_deref(),
            Some(Path::new("2026/hello.md"))
        );
        let legacy_item = &listed[1];
        assert_eq!(legacy_item.slug, "old-note");
        assert_eq!(legacy_item.title, "Old Note");
        assert_eq!(legacy_item.trashed_at, "2026-01-01 09:30");

        // 3. Put a new file at 2026/hello.md before restoring -> must NOT overwrite it!
        fs::write(&post_path, "Do not overwrite me").unwrap();
        let restored = restore_trashed_post(&base, &content_dir, newest).unwrap();
        assert_eq!(restored, nested_dir.join("hello-restored.md"));
        assert_eq!(fs::read_to_string(&post_path).unwrap(), "Do not overwrite me");
        assert_eq!(fs::read_to_string(&restored).unwrap(), body);
        assert!(!newest.trash_path.exists());
        assert!(!newest.meta_path.exists());

        // 4. Permanently delete the remaining legacy item
        permanently_delete_trashed(&base, legacy_item).unwrap();
        assert!(list_trashed_posts(&base, &cfg).unwrap().is_empty());

        // 5. Empty trash removes multiple files cleanly
        let p1 = content_dir.join("a.md");
        let p2 = content_dir.join("b.md");
        fs::write(&p1, "a").unwrap();
        fs::write(&p2, "b").unwrap();
        trash_post(&base, &content_dir, &p1, "a", "A").unwrap();
        trash_post(&base, &content_dir, &p2, "b", "B").unwrap();
        assert_eq!(empty_trash(&base).unwrap(), 2);
        assert!(list_trashed_posts(&base, &cfg).unwrap().is_empty());

        // 6. Path traversal outside .galley/trash must be rejected
        let escape_item = TrashedPost {
            trash_path: post_path.clone(),
            meta_path: base.join(".galley/trash/none.md.meta.json"),
            slug: "evil".into(),
            title: "Evil".into(),
            trashed_at: String::new(),
            original_rel_path: None,
            size_bytes: 0,
            sort_ts_ms: 0,
            sort_seq: 0,
            sort_name: String::new(),
        };
        assert!(permanently_delete_trashed(&base, &escape_item).is_err());
        assert!(post_path.exists());

        // 7. L1: sidecars for foo.md and foo.mdx must not collide
        let md_f = base.join(".galley/trash/20261216-100000-000-foo-0.md");
        let mdx_f = base.join(".galley/trash/20261216-100000-000-foo-0.mdx");
        fs::write(&md_f, "md").unwrap();
        fs::write(&mdx_f, "mdx").unwrap();
        fs::write(
            sidecar_meta_path(&md_f),
            r#"{"original_rel_path":"foo.md","slug":"foo","title":"MD","trashed_at":"2026-12-16 10:00"}"#,
        )
        .unwrap();
        fs::write(
            sidecar_meta_path(&mdx_f),
            r#"{"original_rel_path":"foo.mdx","slug":"foo","title":"MDX","trashed_at":"2026-12-16 10:00"}"#,
        )
        .unwrap();
        let both = list_trashed_posts(&base, &cfg).unwrap();
        assert_eq!(both.len(), 2);
        let md_item = both.iter().find(|i| i.trash_path == md_f).unwrap();
        let mdx_item = both.iter().find(|i| i.trash_path == mdx_f).unwrap();
        assert_eq!(md_item.title, "MD");
        assert_eq!(mdx_item.title, "MDX");

        // 8. H1: symlinked .galley/trash must be rejected (never lists or deletes target)
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let outside = base.join("outside-secret");
            fs::create_dir_all(&outside).unwrap();
            let secret = outside.join("important.txt");
            fs::write(&secret, "keep me").unwrap();
            let sym_repo = base.join("sym-repo");
            fs::create_dir_all(sym_repo.join(".galley")).unwrap();
            symlink(&outside, sym_repo.join(".galley/trash")).unwrap();
            assert!(list_trashed_posts(&sym_repo, &cfg).is_err());
            assert!(empty_trash(&sym_repo).is_err());
            assert!(secret.exists());
        }

        let _ = fs::remove_dir_all(&base);
    }
}
