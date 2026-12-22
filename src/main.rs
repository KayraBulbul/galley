mod config;
mod content;
mod git;
mod harness;
mod preview;
mod theme;
mod tui;

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

use crate::config::{
    CONFIG_FILENAME, ModelUpdate, detect_config, find_config, load_project, write_config,
};
use crate::content::{
    FieldValue, Post, default_field_value, render_template, save_new_post, unique_slug,
};

#[derive(Parser, Debug)]
#[command(
    name = "galley",
    version,
    about = "A keyboard-first TUI publishing studio for local Markdown blogs and devlogs"
)]
struct Cli {
    /// Path inside your site repository (defaults to current directory)
    #[arg(short, long, global = true)]
    dir: Option<PathBuf>,

    /// Override the configured AI provider (agy, claude, codex, opencode, or custom)
    #[arg(long)]
    provider: Option<String>,

    /// Override the model passed to the AI provider
    #[arg(long)]
    model: Option<String>,

    /// Auto-approve AI tool and edit permission requests for this session
    #[arg(long, visible_alias = "auto-approve")]
    auto: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Detect your site layout and generate a galley.toml config file
    Init {
        /// Overwrite an existing galley.toml
        #[arg(long)]
        force: bool,
    },
    /// Create a new post from the configured schema and template
    New {
        /// Title of the new post
        title: String,
        /// Optional custom slug (defaults to slugified title)
        #[arg(short, long)]
        slug: Option<String>,
        /// Comma-separated tags
        #[arg(short, long)]
        tags: Option<String>,
        /// Post description
        #[arg(short = 'D', long)]
        description: Option<String>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let target_dir = match cli.dir {
        Some(d) => d,
        None => std::env::current_dir().context("Failed to determine current directory")?,
    };

    match cli.command {
        Some(Commands::Init { force }) => cmd_init(&target_dir, force),
        Some(Commands::New {
            title,
            slug,
            tags,
            description,
        }) => cmd_new(
            &target_dir,
            &title,
            slug.as_deref(),
            tags.as_deref(),
            description.as_deref(),
        ),
        None => {
            let mut project = load_project(&target_dir)?;
            if let Some(provider) = cli.provider {
                let model_update = match cli.model {
                    Some(m) => ModelUpdate::Set(Some(m)),
                    None => ModelUpdate::Keep,
                };
                project
                    .config
                    .ai
                    .set_active_provider(&provider, model_update);
            } else if let Some(model) = cli.model {
                let current = project.config.ai.harness.clone();
                project
                    .config
                    .ai
                    .set_active_provider(&current, ModelUpdate::Set(Some(model)));
            }
            tui::run(project, cli.auto).await
        }
    }
}

fn cmd_init(target_dir: &Path, force: bool) -> Result<()> {
    if !target_dir.is_dir() {
        bail!(
            "Target directory '{}' does not exist or is not a directory.",
            target_dir.display()
        );
    }

    let config_path = target_dir.join(CONFIG_FILENAME);
    if config_path.exists() && !force {
        bail!(
            "{} already exists. Pass --force to overwrite it.",
            config_path.display()
        );
    }

    if !force
        && let Some(existing_parent) = find_config(target_dir)
        && existing_parent != config_path
    {
        eprintln!(
            "Note: parent config already exists at {} (creating a nested config here will shadow it).",
            existing_parent.display()
        );
    }

    let cfg = detect_config(target_dir);
    write_config(&config_path, &cfg)?;

    println!("Created {}", config_path.display());
    println!("  content_dir : {}", cfg.site.content_dir);
    println!("  extension   : {}", cfg.site.extension);
    println!("  preview     : {} -> {}", cfg.preview.command, cfg.preview.url);
    println!("  ai harness  : {}", cfg.ai.harness);
    println!("\nRun `galley` to launch the studio.");
    Ok(())
}

fn cmd_new(
    target_dir: &Path,
    title: &str,
    slug_override: Option<&str>,
    tags: Option<&str>,
    description: Option<&str>,
) -> Result<()> {
    let project = load_project(target_dir)?;
    let desired = slug_override.unwrap_or(title);
    let slug = unique_slug(
        &project.content_path(),
        desired,
        &project.config.site.extension,
    )?;

    let mut fields = Vec::new();
    let mut date = String::new();
    for spec in &project.config.frontmatter.fields {
        let val = match spec.name.as_str() {
            "title" => FieldValue::Text(title.to_string()),
            "description" if description.is_some() => {
                FieldValue::Text(description.unwrap_or_default().to_string())
            }
            "tags" if tags.is_some() => {
                FieldValue::List(content::parse_csv_list(tags.unwrap_or_default()))
            }
            _ => default_field_value(spec),
        };
        if spec.name == "date" {
            date = val.as_display_string();
        }
        fields.push((spec.name.clone(), val));
    }

    let body = render_template(&project.config, title, &slug, &date);
    let ext = project.config.site.extension.trim_start_matches('.');
    let path = project.content_path().join(format!("{slug}.{ext}"));

    let post = Post {
        slug: slug.clone(),
        path: path.clone(),
        fields,
        present_keys: HashSet::new(),
        raw_frontmatter: None,
        detected_format: Some(project.config.frontmatter.format),
        use_crlf: false,
        body,
        raw: String::new(),
        modified: None,
    };

    save_new_post(&post, &project.config)?;
    println!("Created {}", path.display());
    Ok(())
}
