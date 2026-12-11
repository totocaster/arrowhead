//! `arrowhead init` command implementation.

use std::{fs, path::PathBuf};

use anyhow::{Context, Result, bail};
use clap::Args;

use arrowhead_core::{
    Vault, VaultConfig, embeddings::EmbeddingPreset, workspace::WORKSPACE_CONFIG_FILE,
};
use tracing::{info, warn};

use crate::commands::index::{self, InitOptions};
use crate::commands::workspace::{self, WorkspaceSetCommand};

use super::CommandContext;

/// Initialise a vault for Arrowhead usage.
#[derive(Debug, Args, Clone, PartialEq, Eq)]
pub struct InitCommand {
    /// Path to the vault that should be initialised.
    #[arg(long, value_name = "PATH")]
    pub vault: Option<PathBuf>,
    /// Embedding model identifier to store in the config.
    #[arg(long, value_name = "MODEL")]
    pub embeddings: Option<String>,
    /// Rebuild the index and update the supplied workspace settings.
    #[arg(long)]
    pub force: bool,
    /// Prepare the vault without starting the daemon (used for advanced setups).
    #[arg(long)]
    pub no_start: bool,
    /// Disable semantic indexing and configure the daemon for FTS-only operation.
    #[arg(long)]
    pub fts_only: bool,
    /// Relative directory storing attachments when outside Obsidian.
    #[arg(long, value_name = "PATH")]
    pub attachments_dir: Option<PathBuf>,
    /// Additional relative directories to ignore when indexing generic workspaces.
    #[arg(long = "ignore", value_name = "PATH")]
    pub ignored_folders: Vec<PathBuf>,
    /// Daily note naming format when initialising generic workspaces.
    #[arg(long, value_name = "FORMAT")]
    pub daily_note_format: Option<String>,
    /// Preferred link style when initialising generic workspaces.
    #[arg(long, value_name = "STYLE")]
    pub link_style: Option<String>,
}

/// Run the init command.
pub async fn run(ctx: &mut CommandContext, command: &InitCommand) -> Result<()> {
    let vault_path = command
        .vault
        .clone()
        .or_else(|| ctx.config.vault.clone())
        .or_else(|| std::env::current_dir().ok())
        .context("vault path not provided and current directory unavailable")?;

    if !vault_path.exists() {
        if command.force {
            fs::create_dir_all(&vault_path).with_context(|| {
                format!("failed to create vault directory {}", vault_path.display())
            })?;
        } else {
            bail!(
                "vault directory {} does not exist (use --force to create it)",
                vault_path.display()
            );
        }
    }

    let vault = Vault::new(VaultConfig::new(vault_path.clone()))?;
    let overrides = WorkspaceSetCommand {
        attachments_dir: command.attachments_dir.clone(),
        ignored_folders: command.ignored_folders.clone(),
        daily_note_format: command.daily_note_format.clone(),
        link_style: command.link_style.clone(),
        ..Default::default()
    };
    let workspace_update = if vault_path.join(".obsidian").exists() {
        if overrides.has_mutations() {
            warn!("Obsidian workspace detected; ignoring generic workspace flags");
        }
        None
    } else {
        let path = vault.paths().arrowhead_dir.join(WORKSPACE_CONFIG_FILE);
        if path.exists() && overrides.has_mutations() && !command.force {
            bail!(
                "workspace config {} already exists; re-run with --force to update it",
                path.display()
            );
        }
        if path.exists() && !overrides.has_mutations() {
            None
        } else {
            workspace::stage_update(&vault_path, &overrides)?
        }
    };

    let logs_dir = vault.paths().logs_dir();
    let _logging_guard = crate::logging::scoped_file_logging(&logs_dir, ctx.verbosity())?;

    info!(path = %vault_path.display(), force = command.force, "initialising vault");

    ctx.config.vault = Some(vault.paths().root.clone());
    if command.fts_only && command.embeddings.is_some() {
        bail!("--fts-only cannot be used together with --embeddings");
    }
    if command.fts_only {
        ctx.config.embedding_model = None;
        info!("configured vault for full-text search only");
    }
    if let Some(model) = &command.embeddings {
        EmbeddingPreset::from_identifier(model)
            .with_context(|| format!("unknown embedding preset `{model}`"))?;
        ctx.config.embedding_model = Some(model.clone());
        info!(model = model.as_str(), "set default embedding model");
    }

    index::initialise_vault(
        ctx,
        InitOptions {
            force: command.force,
            no_start: command.no_start,
            model_override: command.fts_only || command.embeddings.is_some(),
        },
        workspace_update,
    )
    .await?;

    info!("initialisation complete");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    use tempfile::TempDir;

    use arrowhead_core::workspace::{WORKSPACE_CONFIG_FILE, load_workspace_file};

    use crate::commands::CommandContext;
    use crate::config::AppConfig;

    #[tokio::test]
    async fn init_creates_arrowhead_dirs_and_updates_config() {
        let vault_dir = TempDir::new().expect("temp vault");
        let config_dir = TempDir::new().expect("config dir");
        let config_path = config_dir.path().join("config.toml");

        let mut ctx = CommandContext::new(AppConfig::default(), Some(config_path.clone()), 0);
        let command = InitCommand {
            vault: Some(vault_dir.path().to_path_buf()),
            embeddings: Some("fast".to_string()),
            force: true,
            no_start: true,
            fts_only: false,
            attachments_dir: None,
            ignored_folders: Vec::new(),
            daily_note_format: None,
            link_style: None,
        };

        run(&mut ctx, &command).await.expect("init succeeds");
        ctx.persist().expect("config saved");

        assert!(vault_dir.path().join(".arrowhead").exists());

        let config_contents = fs::read_to_string(&config_path).expect("config readable");
        assert!(config_contents.contains("fast"));
    }

    #[tokio::test]
    async fn init_with_fts_only_disables_embeddings() {
        let vault_dir = TempDir::new().expect("temp vault");
        let config_dir = TempDir::new().expect("config dir");
        let config_path = config_dir.path().join("config.toml");

        let mut ctx = CommandContext::new(AppConfig::default(), Some(config_path.clone()), 0);
        let command = InitCommand {
            vault: Some(vault_dir.path().to_path_buf()),
            embeddings: None,
            force: true,
            no_start: true,
            fts_only: true,
            attachments_dir: None,
            ignored_folders: Vec::new(),
            daily_note_format: None,
            link_style: None,
        };

        run(&mut ctx, &command).await.expect("init succeeds");
        assert!(
            ctx.config.embedding_model.is_none(),
            "embedding model should be cleared when --fts-only is used"
        );

        ctx.persist().expect("config saved");
        let config_contents = fs::read_to_string(&config_path).expect("config readable");
        assert!(
            !config_contents.contains("embedding_model"),
            "config should not persist embedding model when disabled"
        );
    }

    #[tokio::test]
    async fn init_prepares_generic_workspace_config() {
        let vault_dir = TempDir::new().expect("temp vault");
        let config_dir = TempDir::new().expect("config dir");
        let config_path = config_dir.path().join("config.toml");

        let mut ctx = CommandContext::new(AppConfig::default(), Some(config_path), 0);
        let command = InitCommand {
            vault: Some(vault_dir.path().to_path_buf()),
            embeddings: None,
            force: true,
            no_start: true,
            fts_only: false,
            attachments_dir: Some(PathBuf::from("Assets")),
            ignored_folders: vec![PathBuf::from("Private"), PathBuf::from("Drafts")],
            daily_note_format: Some("YYYY-MM-DD".to_string()),
            link_style: Some("absolute".to_string()),
        };

        run(&mut ctx, &command).await.expect("init succeeds");

        let workspace_path = vault_dir
            .path()
            .join(".arrowhead")
            .join(WORKSPACE_CONFIG_FILE);
        assert!(workspace_path.exists(), "workspace config should exist");

        let file = load_workspace_file(&workspace_path)
            .expect("workspace file loads")
            .expect("workspace file present");

        assert_eq!(file.attachments_dir.as_deref(), Some("Assets"));
        assert_eq!(file.daily_note_format.as_deref(), Some("YYYY-MM-DD"));
        assert_eq!(file.link_style.as_deref(), Some("absolute"));
        assert_eq!(
            file.ignored_folders,
            vec!["Drafts".to_string(), "Private".to_string()]
        );
    }
}
