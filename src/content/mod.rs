use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};
use serde_yaml_ng::Value as YamlValue;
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
        self.display().into_owned()
    }

    fn display(&self) -> Cow<'_, str> {
        match self {
            FieldValue::Text(s) => s.into(),
            FieldValue::List(items) => items.join(", ").into(),
            FieldValue::Bool(b) => b.to_string().into(),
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
    fn field(&self, name: &str) -> Option<&FieldValue> {
        self.fields.iter().find(|(k, _)| k == name).map(|(_, v)| v)
    }

    fn field_display(&self, name: &str) -> Cow<'_, str> {
        self.field(name).map(FieldValue::display).unwrap_or_default()
    }

    pub fn field_str(&self, name: &str) -> String {
        self.field_display(name).into_owned()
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

    /// The post's `tags` or `categories`, or else its first list field (e.g. `technologies`).
    pub fn tags(&self) -> Vec<String> {
        self.fields
            .iter()
            .find(|(k, _)| k == "tags" || k == "categories")
            .or_else(|| self.fields.iter().find(|(_, v)| matches!(v, FieldValue::List(_))))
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
        for change in group.iter().flat_map(|op| diff.iter_changes(op)) {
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
        // Follows symlinks, so a failure on an existing link means its target is missing
        let Ok(meta) = fs::metadata(&path) else {
            if path.is_symlink() {
                warnings.push(format!("Broken symlink skipped: {}", path.display()));
            }
            continue;
        };

        if meta.is_dir() {
            collect_markdown_files(root, &path, ext, visited_dirs, out, warnings);
        } else if meta.is_file() && path.extension().and_then(|e| e.to_str()) == Some(ext) {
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

    let parent = rel
        .parent()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();

    if parent.is_empty() {
        stem.to_string()
    } else if stem == "index" {
        // Hugo/Astro page bundle: `my-post/index.md` -> `my-post`
        parent
    } else {
        format!("{parent}/{stem}")
    }
}

pub fn sort_posts(posts: &mut [Post], config: &GalleyConfig) {
    let key = &config.site.sort_by;
    let desc = config.site.sort_desc;
    let numeric = config
        .frontmatter
        .fields
        .iter()
        .any(|f| f.name == *key && f.kind == FieldKind::Number);
    posts.sort_by(|a, b| {
        let (a_val, b_val) = (a.field_display(key), b.field_display(key));
        let by_value = if numeric {
            // Posts without a number go last in either direction.
            let missing = if desc { f64::NEG_INFINITY } else { f64::INFINITY };
            let number = |val: &str| parse_number(val).unwrap_or(missing);
            number(&a_val).total_cmp(&number(&b_val))
        } else {
            a_val.cmp(&b_val)
        };
        let ord = by_value
            .then_with(|| a.slug.cmp(&b.slug))
            .then_with(|| a.path.cmp(&b.path));
        if desc { ord.reverse() } else { ord }
    });
}

pub fn load_post_with_slug(path: &Path, slug: String, config: &GalleyConfig) -> Result<Post> {
    let raw =
        fs::read_to_string(path).with_context(|| format!("Failed to read {}", path.display()))?;
    let modified = fs::metadata(path).ok().and_then(|m| m.modified().ok());
    Ok(parse_post_str(slug, path.to_path_buf(), raw, modified, config))
}

pub fn parse_post_str(
    slug: String,
    path: PathBuf,
    raw: impl Into<String>,
    modified: Option<SystemTime>,
    config: &GalleyConfig,
) -> Post {
    let raw = raw.into();
    // Detect CRLF by the file's primary line ending (first newline) so one stray CRLF in a code sample doesn't convert an LF file.
    let use_crlf = raw
        .split_once('\n')
        .is_some_and(|(first_line, _)| first_line.ends_with('\r'));
    let (detected_format, raw_frontmatter, body) =
        split_frontmatter(&unix_newlines(raw.strip_prefix('\u{feff}').unwrap_or(&raw)));

    let specs = &config.frontmatter.fields;
    let parsed = match (detected_format, raw_frontmatter.as_deref()) {
        (Some(FrontmatterFormat::Toml), Some(fm)) => parse_toml_fields(fm, specs),
        (Some(FrontmatterFormat::Yaml), Some(fm)) => parse_yaml_fields(fm, specs),
        _ => HashMap::new(),
    };
    let fields = specs
        .iter()
        .map(|spec| {
            let val = parsed.get(spec.name.as_str()).cloned();
            (spec.name.clone(), val.unwrap_or_else(|| empty_field_value(spec.kind)))
        })
        .collect();

    Post {
        slug,
        path,
        fields,
        present_keys: parsed.into_keys().map(String::from).collect(),
        raw_frontmatter,
        detected_format,
        use_crlf,
        body,
        raw,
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

    let changed_fields: Vec<(&FieldSpec, &FieldValue)> = config
        .frontmatter
        .fields
        .iter()
        .filter_map(|spec| {
            let new_val = updated.field(&spec.name)?;
            let has_value = !new_val.is_effectively_empty();
            let changed = match original {
                None => spec.required || has_value || spec.kind == FieldKind::Bool,
                Some(orig) => {
                    dirty_keys.is_none_or(|dirty| dirty.contains(&spec.name))
                        && orig.field(&spec.name) != Some(new_val)
                        && (has_value || orig.present_keys.contains(&spec.name))
                }
            };
            changed.then_some((spec, new_val))
        })
        .collect();

    // No-op edit on an existing file: return original bytes verbatim!
    if let Some(orig) = original
        && changed_fields.is_empty()
    {
        return Ok(orig.raw.clone());
    }

    let existing = original.and_then(|o| o.raw_frontmatter.as_deref());
    let fm_body = match format {
        FrontmatterFormat::Toml => {
            patch_toml_frontmatter(existing.unwrap_or_default(), &changed_fields)?
        }
        FrontmatterFormat::Yaml => {
            let quote_mode = config.frontmatter.quote_strings;
            let patched =
                patch_yaml_frontmatter(existing.unwrap_or_default(), &changed_fields, quote_mode);
            if let Some(existing) = existing
                && quote_mode == QuoteMode::Auto
                && serde_yaml_ng::from_str::<YamlValue>(&patched).is_err()
                && serde_yaml_ng::from_str::<YamlValue>(existing).is_ok()
            {
                bail!("Patched YAML frontmatter would be invalid; refusing to overwrite");
            }
            patched
        }
    };

    let mut out = format!(
        "{delim}\n{}{}{delim}\n\n{}",
        fm_body.trim_end_matches('\n'),
        if fm_body.is_empty() { "" } else { "\n" },
        updated.body.trim_start_matches('\n')
    );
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
        let key = spec.name.as_str();
        // TOML has no empty number, and `""` would turn the field into a string for good.
        if spec.kind == FieldKind::Number && val.is_effectively_empty() {
            doc.remove(key);
            continue;
        }
        let value = match val {
            FieldValue::Text(s) => {
                let trimmed = s.trim();
                if spec.kind == FieldKind::Date
                    && !doc.get(key).is_some_and(Item::is_str)
                    && let Ok(dt) = trimmed.parse::<toml_edit::Datetime>()
                {
                    TomlValue::from(dt)
                } else if spec.kind == FieldKind::Number
                    && !doc.get(key).is_some_and(Item::is_str)
                    && let Some(n) = parse_number(trimmed)
                {
                    trimmed.parse::<i64>().map_or(TomlValue::from(n), TomlValue::from)
                } else {
                    TomlValue::from(trimmed)
                }
            }
            FieldValue::Bool(b) => TomlValue::from(*b),
            FieldValue::List(items) => {
                TomlValue::from(items.iter().map(String::as_str).collect::<Array>())
            }
        };
        doc[key] = Item::Value(value);
    }

    Ok(doc.to_string())
}

fn patch_yaml_frontmatter(
    existing: &str,
    changed_fields: &[(&FieldSpec, &FieldValue)],
    quote_mode: QuoteMode,
) -> String {
    let mut lines: Vec<Cow<str>> = existing.lines().map(Cow::from).collect();

    for (spec, val) in changed_fields {
        // Replaces the first top-level occurrence; any duplicate occurrences are dropped,
        // and a cleared number is removed, as an empty one would read as null.
        let cleared = spec.kind == FieldKind::Number && val.is_effectively_empty();
        let mut replacement =
            (!cleared).then(|| Cow::from(format_yaml_field_line(spec, val, quote_mode)));
        let mut patched = Vec::with_capacity(lines.len() + 1);
        let mut i = 0;
        while i < lines.len() {
            if let Some(after_colon) = match_yaml_top_level_key(&lines[i], &spec.name) {
                let value_part = strip_yaml_inline_comment(after_colon).trim();
                // Allow flush-left `- ` list items when value is empty, a YAML tag (`!!seq`), or an anchor (`&a`)
                let allow_flush_list = value_part.is_empty()
                    || value_part.starts_with("!!")
                    || value_part.starts_with('&');
                patched.extend(replacement.take());
                i = yaml_entry_end(&lines, i, allow_flush_list);
            } else {
                patched.push(std::mem::take(&mut lines[i]));
                i += 1;
            }
        }
        patched.extend(replacement);
        lines = patched;
    }

    lines.join("\n")
}

/// Index just past the YAML entry starting at `start`. Blank and comment lines only belong to the
/// entry when a continuation line follows them.
fn yaml_entry_end(lines: &[Cow<str>], start: usize, allow_flush_list: bool) -> usize {
    let continues =
        |i: usize| lines.get(i).is_some_and(|l| is_yaml_continuation_line(l, allow_flush_list));
    let is_filler = |line: &&Cow<str>| {
        let trimmed = line.trim_start();
        trimmed.is_empty() || trimmed.starts_with('#')
    };

    let mut end = start + 1;
    loop {
        let mut next = end;
        if !continues(next) {
            next += lines[end..].iter().take_while(is_filler).count();
        }
        if !continues(next) {
            return end;
        }
        end = next + 1;
    }
}

/// Match a top-level YAML key line (`key:`, `key :`, `"key":`, `'key':`), returning the slice after `:`.
fn match_yaml_top_level_key<'a>(line: &'a str, target_key: &str) -> Option<&'a str> {
    if line.starts_with([' ', '\t', '#']) {
        return None;
    }
    let (raw_key, rest) = line.split_once(':')?;
    // In YAML mapping syntax, `:` must be followed by whitespace or EOL
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None;
    }
    (clean_yaml_key(raw_key) == target_key).then_some(rest)
}

fn clean_yaml_key(raw_key: &str) -> &str {
    raw_key.trim().trim_matches(['"', '\''])
}

fn strip_yaml_inline_comment(s: &str) -> &str {
    if s.trim_start().starts_with('#') {
        return "";
    }
    s.split_once(" #").map_or(s, |(value, _)| value)
}

fn is_yaml_continuation_line(line: &str, allow_flush_list: bool) -> bool {
    line.starts_with([' ', '\t'])
        || (allow_flush_list && (line == "-" || line.starts_with("- ")))
}

fn format_yaml_field_line(spec: &FieldSpec, val: &FieldValue, quote_mode: QuoteMode) -> String {
    let value = match val {
        FieldValue::Text(s) if matches!(spec.kind, FieldKind::Date | FieldKind::Number) => {
            s.trim().replace(['\r', '\n'], " ")
        }
        FieldValue::Text(s) => format_yaml_scalar(s.trim(), quote_mode),
        FieldValue::Bool(b) => b.to_string(),
        FieldValue::List(items) => match spec.style {
            ListStyle::Csv => format_yaml_scalar(&items.join(", "), quote_mode),
            ListStyle::YamlArray => {
                let items: Vec<String> = items.iter().map(|i| format_yaml_flow_item(i)).collect();
                format!("[{}]", items.join(", "))
            }
        },
    };
    format!("{}: {value}", spec.name)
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

    let needs_quotes = s.is_empty()
        || s.contains(char::is_control)
        || s.contains(": ")
        || s.ends_with(':')
        || s.contains(" #")
        || s.contains("\t#")
        || s.contains(['"', '\''])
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
        quote_yaml(s).replace('\r', "\\r").replace('\t', "\\t")
    } else {
        s.to_string()
    }
}

fn format_yaml_flow_item(s: &str) -> String {
    let has_flow_chars = s.contains([',', '[', ']', '{', '}']) || s.trim() != s;
    if has_flow_chars {
        quote_yaml(s)
    } else {
        format_yaml_scalar(s, QuoteMode::Auto)
    }
}

fn quote_yaml(s: &str) -> String {
    let escaped = s
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n");
    format!("\"{escaped}\"")
}

/// Atomically write `content` to `path` (following non-dangling symlinks, refusing read-only files,
/// preserving permissions, fsyncing, and cleaning up temp files on failure).
pub fn write_file_atomic(path: &Path, content: &str) -> Result<()> {
    let target = if path.is_symlink() {
        fs::canonicalize(path)
            .with_context(|| format!("Cannot write through broken symlink {}", path.display()))?
    } else {
        path.to_path_buf()
    };

    let existing_perms = fs::metadata(&target).ok().map(|m| m.permissions());
    if existing_perms.as_ref().is_some_and(|perms| perms.readonly()) {
        bail!("Refusing to overwrite read-only file {}", target.display());
    }

    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create directory {}", parent.display()))?;
    }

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
        })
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
    /// Content folder the post came from, relative to the repository (absent in older sidecars).
    content_dir: Option<String>,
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
    pub content_dir: Option<PathBuf>,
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

    let trash_dir = repo_root.join(".galley/trash");
    for (dir, label) in [
        (&repo_root.join(".galley"), ".galley"),
        (&trash_dir, ".galley/trash"),
    ] {
        match probe_dir(dir)? {
            Some(true) => {}
            Some(false) => bail!("Refusing to use non-directory or symlinked {label} path."),
            None if !create_if_missing => return Ok(None),
            None => fs::create_dir(dir)
                .with_context(|| format!("Failed to create {}", dir.display()))?,
        }
    }

    let canon_trash = fs::canonicalize(&trash_dir)
        .with_context(|| format!("Failed to resolve {}", trash_dir.display()))?;
    if !canon_trash.starts_with(&canon_root) {
        bail!("Refusing to use .galley/trash outside the repository root.");
    }
    Ok(Some(canon_trash))
}

/// Whether `path` is a real directory (`Some(false)` for symlinks and other files), or `None` if
/// nothing exists there.
fn probe_dir(path: &Path) -> Result<Option<bool>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta.is_dir())),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => {
            Err(err).with_context(|| format!("Failed to inspect {}", path.display()))
        }
    }
}

/// The regular files directly inside the trash (never follows symlinks or recurses).
fn trash_files(trash_dir: &Path) -> Result<impl Iterator<Item = (PathBuf, fs::Metadata)>> {
    let entries = fs::read_dir(trash_dir)
        .with_context(|| format!("Failed to read {}", trash_dir.display()))?;
    Ok(entries.flatten().filter_map(|entry| {
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).ok()?;
        meta.is_file().then_some((path, meta))
    }))
}

/// False for sidecars and hidden (temp) files that live next to the trashed posts.
fn is_post_filename(name: &str) -> bool {
    !name.starts_with('.') && !name.ends_with(".meta.json")
}

fn is_safe_rel_path(path: &Path) -> bool {
    let is_normal = |c| matches!(c, Component::Normal(_));
    !path.to_string_lossy().ends_with(['/', '\\'])
        && path.components().all(|c| is_normal(c) || c == Component::CurDir)
        && path.components().any(is_normal)
}

/// The file's extension when it is safe to reuse in a generated filename, otherwise `md`.
fn safe_extension(path: &Path) -> &str {
    path.extension()
        .and_then(|e| e.to_str())
        .filter(|e| !e.is_empty() && e.chars().all(|c| c.is_ascii_alphanumeric()))
        .unwrap_or("md")
}

pub(crate) fn canonicalize_or_keep(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Join path components with `/` on every platform.
pub(crate) fn slash_path(path: &Path) -> String {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// Sidecar path appended to the FULL filename (`foo.md` -> `foo.md.meta.json`) so files
/// differing only by extension (`foo.md` vs `foo.mdx`) never collide.
fn sidecar_meta_path(trash_file: &Path) -> PathBuf {
    let mut name = trash_file.as_os_str().to_os_string();
    name.push(".meta.json");
    PathBuf::from(name)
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
    let safe_slug = if safe_slug.is_empty() { "post" } else { &safe_slug };
    let ext = safe_extension(post_path);

    let canon_post = canonicalize_or_keep(post_path);
    let original_rel_path = canon_post
        .strip_prefix(canonicalize_or_keep(content_dir))
        .ok()
        .or_else(|| post_path.strip_prefix(content_dir).ok())
        .filter(|p| is_safe_rel_path(p))
        .map(slash_path);

    let (dest, meta_dest) = (0..10_000)
        .map(|_| {
            let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = trash_dir.join(format!("{stamp}-{safe_slug}-{seq}.{ext}"));
            let candidate_meta = sidecar_meta_path(&candidate);
            (candidate, candidate_meta)
        })
        .find(|(candidate, candidate_meta)| !candidate.exists() && !candidate_meta.exists())
        .with_context(|| {
            format!("Could not allocate a unique filename inside {}", trash_dir.display())
        })?;

    if fs::rename(post_path, &dest).is_err() {
        fs::copy(post_path, &dest)
            .with_context(|| format!("Failed to copy {} to trash", post_path.display()))?;
        fs::remove_file(post_path)
            .with_context(|| format!("Failed to remove {}", post_path.display()))?;
    }

    let content_dir = content_dir.strip_prefix(repo_root).unwrap_or(content_dir);
    let meta = TrashMeta {
        content_dir: Some(content_dir.to_string_lossy().into_owned()),
        original_rel_path,
        slug: slug.to_string(),
        title: if title.trim().is_empty() { slug } else { title }.to_string(),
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
    for (path, file_meta) in trash_files(&trash_dir)? {
        let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !is_post_filename(fname) {
            continue;
        }

        let primary_meta = sidecar_meta_path(&path);
        let legacy_meta = path.with_extension("meta.json");
        let (meta_path, sidecar) = if let Some(m) = read_trash_meta(&primary_meta) {
            (primary_meta, Some(m))
        } else if let Some(m) = read_trash_meta(&legacy_meta) {
            (legacy_meta, Some(m))
        } else {
            (primary_meta, None)
        };

        let mtime = file_meta.modified().ok();
        let (fallback_ts, fallback_slug, sort_ts_ms, sort_seq) =
            parse_trash_filename(fname, mtime);

        let (slug, title, trashed_at, content_dir, original_rel_path) = match sidecar {
            Some(m) => {
                let rel = m
                    .original_rel_path
                    .map(PathBuf::from)
                    .filter(|p| is_safe_rel_path(p));
                (m.slug, m.title, m.trashed_at, m.content_dir.map(PathBuf::from), rel)
            }
            None => {
                let probe = read_capped_preview(&path, LEGACY_TITLE_PROBE_BYTES);
                let title =
                    parse_post_str(fallback_slug.clone(), path.clone(), probe, mtime, config)
                        .title();
                (fallback_slug, title, fallback_ts, None, None)
            }
        };

        let sort_name = fname.to_string();
        items.push(TrashedPost {
            trash_path: path,
            meta_path,
            slug,
            title,
            trashed_at,
            content_dir,
            original_rel_path,
            size_bytes: file_meta.len(),
            sort_ts_ms,
            sort_seq,
            sort_name,
        });
    }

    items.sort_by(|a, b| {
        (b.sort_ts_ms, b.sort_seq, &b.sort_name).cmp(&(a.sort_ts_ms, a.sort_seq, &a.sort_name))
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
    if !fs::symlink_metadata(meta_path).ok()?.is_file() {
        return None;
    }
    serde_json::from_str(&fs::read_to_string(meta_path).ok()?).ok()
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

    let fallback_rel =
        PathBuf::from(format!("{}.{}", slugify(&item.slug), safe_extension(&trash_file)));
    let primary_rel = item
        .original_rel_path
        .as_ref()
        .filter(|rel| is_safe_rel_path(rel))
        .unwrap_or(&fallback_rel);
    let restore_to = |rel: &Path| {
        try_restore_into_rel(repo_root, content_dir, &canon_content, &trash_file, item, rel)
    };

    // Try the original relative path first; if a tampered/blocked directory structure prevents
    // restoring there, fall back cleanly to the content root using the slug filename.
    restore_to(primary_rel).or_else(|primary_err| {
        if *primary_rel == fallback_rel {
            return Err(primary_err);
        }
        restore_to(&fallback_rel).map_err(|_| primary_err)
    })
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
        let created = match fs::hard_link(trash_file, &candidate) {
            Ok(()) => true,
            Err(err) if err.kind() == ErrorKind::AlreadyExists => false,
            Err(_) => copy_to_new_file(trash_file, &candidate)?,
        };
        if !created {
            continue;
        }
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

    bail!("Could not find a free filename to restore '{}'.", item.slug)
}

/// Cross-device fallback for restoring. Returns `false` if `dest` already exists.
fn copy_to_new_file(source: &Path, dest: &Path) -> Result<bool> {
    // Open source BEFORE creating destination so an unreadable source never leaves an empty
    // 0-byte file in content_dir.
    let mut src = File::open(source)
        .with_context(|| format!("Failed to open trashed file {}", source.display()))?;
    let mut dst = match OpenOptions::new().write(true).create_new(true).open(dest) {
        Ok(dst) => dst,
        Err(err) if err.kind() == ErrorKind::AlreadyExists => return Ok(false),
        Err(err) => {
            return Err(err)
                .with_context(|| format!("Failed to restore post to {}", dest.display()));
        }
    };
    if let Err(copy_err) = std::io::copy(&mut src, &mut dst).and_then(|_| dst.sync_all()) {
        drop(dst);
        let _ = fs::remove_file(dest);
        return Err(copy_err)
            .with_context(|| format!("Failed to write restored file {}", dest.display()));
    }
    Ok(true)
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
                match probe_dir(&cur)? {
                    Some(true) => {}
                    Some(false) => bail!(
                        "Refusing to restore through symlink or non-directory '{}'.",
                        cur.display()
                    ),
                    None => fs::create_dir(&cur).with_context(|| {
                        format!("Failed to create directory {}", cur.display())
                    })?,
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
    for (path, _) in trash_files(&trash_dir)? {
        fs::remove_file(&path).with_context(|| format!("Failed to delete {}", path.display()))?;
        if is_post_filename(path.file_name().and_then(|n| n.to_str()).unwrap_or_default()) {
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
    {
        return parent
            .with_file_name(format!("{dir_name}{suffix}"))
            .join(format!("{stem}.{ext}"));
    }

    desired_rel.with_file_name(format!("{stem}{suffix}.{ext}"))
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
    let is_digits = |s: &str, len: usize| s.len() == len && s.bytes().all(|b| b.is_ascii_digit());
    // Pattern: YYYYMMDD-HHMMSS-mmm-<slug>-<seq>
    let parts: Vec<&str> = stem.splitn(4, '-').collect();
    if let [date, time, millis, rest] = parts[..]
        && is_digits(date, 8)
        && is_digits(time, 6)
        && is_digits(millis, 3)
    {
        let ts = format!(
            "{}-{}-{} {}:{}",
            &date[..4],
            &date[4..6],
            &date[6..],
            &time[..2],
            &time[2..4]
        );
        let parsed_ts_ms = chrono::NaiveDateTime::parse_from_str(
            &format!("{date}-{time}-{millis}"),
            "%Y%m%d-%H%M%S-%3f",
        )
        .map(|dt| dt.and_utc().timestamp_millis())
        .unwrap_or(mtime_ms);
        let (slug, seq) = rest
            .rsplit_once('-')
            .filter(|(slug, _)| !slug.is_empty())
            .and_then(|(slug, seq)| Some((slug, seq.parse().ok()?)))
            .unwrap_or((rest, 0));
        return (ts, slug.to_string(), parsed_ts_ms, seq);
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
    let placeholders = [("{title}", title), ("{slug}", slug), ("{date}", date)];
    let mut rest = config.template.body.as_str();
    let mut out = String::with_capacity(rest.len() + title.len());
    while let Some(brace) = rest.find('{') {
        out.push_str(&rest[..brace]);
        rest = &rest[brace..];
        let (token, value) = placeholders
            .into_iter()
            .find(|(token, _)| rest.starts_with(token))
            .unwrap_or(("{", "{"));
        out.push_str(value);
        rest = &rest[token.len()..];
    }
    out + rest
}

pub fn empty_field_value(kind: FieldKind) -> FieldValue {
    match kind {
        FieldKind::String | FieldKind::Date | FieldKind::Number => FieldValue::Text(String::new()),
        FieldKind::List => FieldValue::List(Vec::new()),
        FieldKind::Bool => FieldValue::Bool(false),
    }
}

pub fn default_field_value(spec: &FieldSpec) -> FieldValue {
    let default = spec.default.as_deref().unwrap_or_default();
    match spec.kind {
        FieldKind::Date if default == "today" => FieldValue::Text(today_iso()),
        FieldKind::Date | FieldKind::String | FieldKind::Number => {
            FieldValue::Text(default.to_string())
        }
        FieldKind::List => FieldValue::List(parse_csv_list(default)),
        FieldKind::Bool => FieldValue::Bool(default == "true"),
    }
}

/// Parse a finite number, rejecting the `inf` and `nan` spellings Rust also accepts.
pub fn parse_number(s: &str) -> Option<f64> {
    s.trim().parse().ok().filter(|n: &f64| n.is_finite())
}

pub fn today_iso() -> String {
    Local::now().format("%Y-%m-%d").to_string()
}

pub fn slugify(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    if words.is_empty() {
        format!("post-{}", today_iso())
    } else {
        words.join("-")
    }
}

pub fn unique_slug(content_dir: &Path, desired: &str, extension: &str) -> Result<String> {
    let ext = extension.trim_start_matches('.');
    let base = slugify(desired);

    let is_taken = |name: &str| {
        content_dir.join(format!("{name}.{ext}")).exists()
            || content_dir.join(name).join(format!("index.{ext}")).exists()
            || content_dir.join(name).join(format!("_index.{ext}")).exists()
    };

    std::iter::once(base.clone())
        .chain((2..=999).map(|n| format!("{base}-{n}")))
        .find(|candidate| !is_taken(candidate))
        .with_context(|| format!("Could not find an unused slug for '{base}'"))
}

/// Collect tags across all posts, sorted by frequency descending then name ascending.
pub fn collect_all_tags(posts: &[Post]) -> Vec<(String, usize)> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for tag in posts.iter().flat_map(Post::tags) {
        let normalized = tag.trim();
        if !normalized.is_empty() {
            *counts.entry(normalized.to_string()).or_insert(0) += 1;
        }
    }
    let mut list: Vec<(String, usize)> = counts.into_iter().collect();
    list.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    list
}

fn unix_newlines(s: &str) -> Cow<'_, str> {
    if s.contains("\r\n") {
        s.replace("\r\n", "\n").into()
    } else {
        s.into()
    }
}

fn split_frontmatter(normalized: &str) -> (Option<FrontmatterFormat>, Option<String>, String) {
    let (format, delim) = if normalized.starts_with("---\n") {
        (FrontmatterFormat::Yaml, "---")
    } else if normalized.starts_with("+++\n") {
        (FrontmatterFormat::Toml, "+++")
    } else {
        return (None, None, normalized.to_string());
    };

    let after_open = &normalized[delim.len() + 1..];
    let mut offset = 0;
    // Closing delimiter MUST start at column 0 (`trim_end()` only), never indented inside a block scalar!
    let closing = after_open.split_inclusive('\n').find_map(|line| {
        let start = offset;
        offset += line.len();
        (line.trim_end() == delim).then_some((start, offset))
    });
    let Some((fm_end, body_start)) = closing else {
        return (None, None, normalized.to_string());
    };

    // A `\r\r\n` in the file is still `\r\n` after the caller's pass, hence the second one here.
    let fm = unix_newlines(&after_open[..fm_end]);
    let body = unix_newlines(&after_open[body_start..]);
    let without_final_newline = |s: &str| s.strip_suffix('\n').unwrap_or(s).to_string();
    (
        Some(format),
        Some(without_final_newline(&fm)),
        without_final_newline(&body).trim_start_matches('\n').to_string(),
    )
}

/// Values of the schema fields that are present in the frontmatter, keyed by field name.
type ParsedFields<'a> = HashMap<&'a str, FieldValue>;

fn parse_toml_fields<'a>(fm: &str, specs: &'a [FieldSpec]) -> ParsedFields<'a> {
    let Ok(doc) = fm.parse::<DocumentMut>() else {
        return HashMap::new();
    };

    specs
        .iter()
        .filter_map(|spec| {
            let item = doc.get(&spec.name)?;
            let val = match (spec.kind, item.as_value()) {
                (FieldKind::Bool, Some(TomlValue::Boolean(b))) => FieldValue::Bool(*b.value()),
                (FieldKind::List, Some(TomlValue::Array(arr))) => FieldValue::List(
                    arr.iter().filter_map(|v| v.as_str().map(String::from)).collect(),
                ),
                (FieldKind::List, Some(TomlValue::String(s))) => {
                    FieldValue::List(parse_csv_list(s.value()))
                }
                (FieldKind::Date, Some(TomlValue::Datetime(dt))) => {
                    FieldValue::Text(dt.value().to_string())
                }
                (FieldKind::Number, Some(TomlValue::Integer(n))) => {
                    FieldValue::Text(n.value().to_string())
                }
                (FieldKind::Number, Some(TomlValue::Float(n))) => {
                    FieldValue::Text(n.value().to_string())
                }
                (_, Some(TomlValue::String(s))) => FieldValue::Text(s.value().to_string()),
                (_, Some(other)) => FieldValue::Text(other.to_string().trim().to_string()),
                _ => empty_field_value(spec.kind),
            };
            Some((spec.name.as_str(), val))
        })
        .collect()
}

fn parse_yaml_fields<'a>(fm: &str, specs: &'a [FieldSpec]) -> ParsedFields<'a> {
    if let Ok(YamlValue::Mapping(map)) = serde_yaml_ng::from_str(fm) {
        return specs
            .iter()
            .filter_map(|spec| {
                let raw_val = map.get(spec.name.as_str())?;
                Some((spec.name.as_str(), yaml_value_to_field(raw_val, spec.kind)))
            })
            .collect();
    }

    // Fallback path for non-strict hand-rolled YAML (e.g., unquoted colons like `title: Foo: Bar`)
    let mut raw_values: HashMap<&str, String> = HashMap::new();
    let mut current_list_key = None;
    for raw_line in fm.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(item) = trimmed.strip_prefix("- ")
            && let Some(key) = current_list_key
        {
            let items = raw_values.entry(key).or_default();
            if !items.is_empty() {
                items.push_str(", ");
            }
            items.push_str(&unquote(strip_yaml_inline_comment(item.trim()).trim()));
            continue;
        }
        if !raw_line.starts_with([' ', '\t'])
            && let Some((k, v)) = raw_line.split_once(':')
        {
            let key = clean_yaml_key(k);
            let val = strip_yaml_inline_comment(v).trim();
            if val.is_empty() {
                current_list_key = Some(key);
                raw_values.entry(key).or_default();
            } else {
                current_list_key = None;
                raw_values.insert(key, val.to_string());
            }
        }
    }

    specs
        .iter()
        .filter_map(|spec| {
            let raw_val = raw_values.get(spec.name.as_str())?;
            let val = match spec.kind {
                FieldKind::String | FieldKind::Date | FieldKind::Number => {
                    FieldValue::Text(unquote(raw_val))
                }
                FieldKind::Bool => FieldValue::Bool(raw_val.eq_ignore_ascii_case("true")),
                FieldKind::List => FieldValue::List(parse_list_value(raw_val)),
            };
            Some((spec.name.as_str(), val))
        })
        .collect()
}

fn yaml_value_to_field(val: &YamlValue, kind: FieldKind) -> FieldValue {
    match (kind, val) {
        (FieldKind::Bool, YamlValue::Bool(b)) => FieldValue::Bool(*b),
        (FieldKind::Bool, YamlValue::String(s)) => FieldValue::Bool(s.eq_ignore_ascii_case("true")),
        (FieldKind::List, YamlValue::Sequence(seq)) => {
            FieldValue::List(seq.iter().filter_map(yaml_scalar_to_string).collect())
        }
        (FieldKind::List, YamlValue::String(s)) => FieldValue::List(parse_csv_list(s)),
        (FieldKind::Bool | FieldKind::List, _) | (_, YamlValue::Null) => empty_field_value(kind),
        (FieldKind::String | FieldKind::Date | FieldKind::Number, _) => {
            let text = yaml_scalar_to_string(val)
                .or_else(|| serde_yaml_ng::to_string(val).ok())
                .unwrap_or_default();
            FieldValue::Text(text.trim().to_string())
        }
    }
}

fn yaml_scalar_to_string(val: &YamlValue) -> Option<String> {
    match val {
        YamlValue::String(s) => Some(s.clone()),
        YamlValue::Number(n) => Some(n.to_string()),
        YamlValue::Bool(b) => Some(b.to_string()),
        _ => None,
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
    ['"', '\'']
        .into_iter()
        .find_map(|quote| s.strip_prefix(quote)?.strip_suffix(quote))
        .unwrap_or(s)
        .to_string()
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
    fn number_fields_sort_numerically_and_stay_unquoted() {
        let mut cfg = detect_config(Path::new("/tmp/none"));
        cfg.frontmatter.fields.push(FieldSpec {
            name: "order".into(),
            kind: FieldKind::Number,
            required: false,
            default: None,
            style: ListStyle::Csv,
        });
        cfg.site.sort_by = "order".into();
        cfg.site.sort_desc = false;
        let parse = |slug: &str, raw: &str| {
            parse_post_str(slug.into(), PathBuf::from(slug), raw, None, &cfg)
        };

        let mut posts = vec![
            parse("none", "---\ntitle: None\n---\n"),
            parse("ten", "---\norder: 10\n---\n"),
            parse("two", "---\norder: 2\n---\n"),
        ];
        sort_posts(&mut posts, &cfg);
        let slugs: Vec<&str> = posts.iter().map(|p| p.slug.as_str()).collect();
        assert_eq!(slugs, ["two", "ten", "none"]);
        let mut descending = cfg.clone();
        descending.site.sort_desc = true;
        sort_posts(&mut posts, &descending);
        let slugs: Vec<&str> = posts.iter().map(|p| p.slug.as_str()).collect();
        assert_eq!(slugs, ["ten", "two", "none"]);

        for (raw, value, expected) in [
            ("---\norder: 2\n---\n", "11", "order: 11\n"),
            ("+++\norder = 2 # second\n+++\n", "11", "order = 11\n"),
            ("---\norder: 2\n---\n", "", "---\n---\n"),
            ("+++\norder = 2\n+++\n", "", "+++\n+++\n"),
        ] {
            let orig = parse("p", raw);
            assert_eq!(orig.field_str("order"), "2");
            let mut updated = orig.clone();
            updated.fields.last_mut().unwrap().1 = FieldValue::Text(value.into());
            let out = serialize_post_surgical(Some(&orig), &updated, None, &cfg).unwrap();
            assert!(out.contains(expected), "{out}");
        }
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
            content_dir: None,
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
