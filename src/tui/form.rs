use crate::config::{FieldKind, FieldSpec, GalleyConfig};
use crate::content::{FieldValue, Post, default_field_value, parse_csv_list, slugify};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormMode {
    NewPost,
    EditMetadata,
}

#[derive(Debug, Clone)]
pub struct FormField {
    pub spec: FieldSpec,
    pub value: String,
    pub bool_val: bool,
}

#[derive(Debug, Clone)]
pub struct PostForm {
    pub mode: FormMode,
    pub fields: Vec<FormField>,
    /// Custom slug override for new posts; when `slug_touched == false`, tracks `title`.
    pub slug: String,
    pub slug_touched: bool,
    /// Focused index: `0..fields.len()` are schema fields; for NewPost, `fields.len()` is the slug field.
    pub focused: usize,
    pub error: Option<String>,
}

impl PostForm {
    pub fn new_post(config: &GalleyConfig) -> Self {
        let fields = config
            .frontmatter
            .fields
            .iter()
            .map(|spec| {
                let def = default_field_value(spec);
                let bool_val = matches!(def, FieldValue::Bool(true));
                let value = match def {
                    FieldValue::Bool(b) => b.to_string(),
                    other => other.as_display_string(),
                };
                FormField {
                    spec: spec.clone(),
                    value,
                    bool_val,
                }
            })
            .collect();

        Self {
            mode: FormMode::NewPost,
            fields,
            slug: String::new(),
            slug_touched: false,
            focused: 0,
            error: None,
        }
    }

    pub fn edit_post(post: &Post, config: &GalleyConfig) -> Self {
        let fields = config
            .frontmatter
            .fields
            .iter()
            .map(|spec| {
                let val = post
                    .fields
                    .iter()
                    .find(|(k, _)| k == &spec.name)
                    .map(|(_, v)| v.clone())
                    .unwrap_or_else(|| default_field_value(spec));
                let bool_val = matches!(val, FieldValue::Bool(true));
                FormField {
                    spec: spec.clone(),
                    value: val.as_display_string(),
                    bool_val,
                }
            })
            .collect();

        Self {
            mode: FormMode::EditMetadata,
            fields,
            slug: post.slug.clone(),
            slug_touched: true,
            focused: 0,
            error: None,
        }
    }

    pub fn total_inputs(&self) -> usize {
        match self.mode {
            FormMode::NewPost => self.fields.len() + 1,
            FormMode::EditMetadata => self.fields.len(),
        }
    }

    pub fn is_on_slug(&self) -> bool {
        self.mode == FormMode::NewPost && self.focused == self.fields.len()
    }

    pub fn is_on_list_field(&self) -> bool {
        self.fields
            .get(self.focused)
            .is_some_and(|f| f.spec.kind == FieldKind::List)
    }

    pub fn next_field(&mut self) {
        let count = self.total_inputs();
        if count > 0 {
            self.focused = (self.focused + 1) % count;
        }
    }

    pub fn prev_field(&mut self) {
        let count = self.total_inputs();
        if count > 0 {
            self.focused = (self.focused + count - 1) % count;
        }
    }

    pub fn push_char(&mut self, c: char) {
        self.error = None;
        if self.is_on_slug() {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                self.slug.push(c.to_ascii_lowercase());
                self.slug_touched = true;
            }
            return;
        }

        if let Some(field) = self.fields.get_mut(self.focused) {
            if field.spec.kind == FieldKind::Bool {
                if c == ' ' {
                    field.bool_val = !field.bool_val;
                    field.value = field.bool_val.to_string();
                }
                return;
            }
            field.value.push(c);
            if field.spec.name == "title" && self.mode == FormMode::NewPost && !self.slug_touched {
                self.slug = slugify(&field.value);
            }
        }
    }

    pub fn backspace(&mut self) {
        self.error = None;
        if self.is_on_slug() {
            self.slug.pop();
            self.slug_touched = !self.slug.is_empty();
            return;
        }

        if let Some(field) = self.fields.get_mut(self.focused) {
            if field.spec.kind == FieldKind::Bool {
                return;
            }
            field.value.pop();
            if field.spec.name == "title" && self.mode == FormMode::NewPost && !self.slug_touched {
                self.slug = if field.value.trim().is_empty() {
                    String::new()
                } else {
                    slugify(&field.value)
                };
            }
        }
    }

    /// Return matching tag suggestions for the currently typed fragment in a list field.
    pub fn tag_suggestions(&self, all_tags: &[(String, usize)]) -> Vec<String> {
        let Some(field) = self.fields.get(self.focused) else {
            return Vec::new();
        };
        if field.spec.kind != FieldKind::List {
            return Vec::new();
        }

        let existing: Vec<String> = parse_csv_list(&field.value)
            .into_iter()
            .map(|t| t.to_lowercase())
            .collect();

        let current_fragment = field
            .value
            .rsplit(',')
            .next()
            .unwrap_or("")
            .trim()
            .to_lowercase();

        all_tags
            .iter()
            .map(|(tag, _)| tag)
            .filter(|tag| {
                let lower = tag.to_lowercase();
                // Don't suggest already-complete tags unless it's the fragment being typed
                let already_selected = existing.iter().any(|e| e == &lower) && lower != current_fragment;
                !already_selected && (current_fragment.is_empty() || lower.starts_with(&current_fragment))
            })
            .take(6)
            .cloned()
            .collect()
    }

    /// Insert the top tag suggestion into the active list field.
    pub fn apply_tag_suggestion(&mut self, all_tags: &[(String, usize)]) -> bool {
        let suggestions = self.tag_suggestions(all_tags);
        let Some(top) = suggestions.first() else {
            return false;
        };
        let Some(field) = self.fields.get_mut(self.focused) else {
            return false;
        };

        if let Some(last_comma) = field.value.rfind(',') {
            field.value.truncate(last_comma + 1);
            field.value.push(' ');
            field.value.push_str(top);
            field.value.push_str(", ");
        } else {
            field.value = format!("{top}, ");
        }
        true
    }

    pub fn validate(&mut self) -> Result<(), String> {
        for field in &self.fields {
            if field.spec.required && field.value.trim().is_empty() {
                let msg = format!("'{}' is required", field.spec.name);
                self.error = Some(msg.clone());
                return Err(msg);
            }
        }
        Ok(())
    }

    pub fn to_field_values(&self) -> Vec<(String, FieldValue)> {
        self.fields
            .iter()
            .map(|f| {
                let val = match f.spec.kind {
                    FieldKind::String | FieldKind::Date => FieldValue::Text(f.value.trim().to_string()),
                    FieldKind::Bool => FieldValue::Bool(f.bool_val),
                    FieldKind::List => FieldValue::List(parse_csv_list(&f.value)),
                };
                (f.spec.name.clone(), val)
            })
            .collect()
    }

    pub fn desired_slug(&self) -> String {
        if !self.slug.trim().is_empty() {
            slugify(&self.slug)
        } else {
            let title = self
                .fields
                .iter()
                .find(|f| f.spec.name == "title")
                .map(|f| f.value.as_str())
                .unwrap_or("new-post");
            slugify(title)
        }
    }
}
