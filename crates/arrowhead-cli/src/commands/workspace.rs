//! `arrowhead workspace` command implementation.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use tempfile::NamedTempFile;

use arrowhead_core::{
    Vault, VaultConfig,
    sqlite::IndexDatabase,
    workspace::{WORKSPACE_CONFIG_FILE, WorkspaceFile, load_workspace_file},
};

use super::{CommandContext, index};
use crate::commands::paths::relative_path_string;

/// Workspace management commands.
#[derive(Debug, Args, Clone)]
pub struct WorkspaceCommand {
    /// Workspace action to run.
    #[command(subcommand)]
    pub action: WorkspaceAction,
}

/// Supported workspace subcommands.
#[derive(Debug, Subcommand, Clone)]
pub enum WorkspaceAction {
    /// Display the detected workspace configuration.
    Show,
    /// Update workspace settings stored in `.arrowhead/workspace.toml`.
    Set(WorkspaceSetCommand),
}

/// Arguments that mutate workspace configuration.
#[derive(Debug, Args, Clone, Default, PartialEq, Eq)]
pub struct WorkspaceSetCommand {
    /// Relative attachments directory for non-Obsidian workspaces.
    #[arg(long, value_name = "PATH")]
    pub attachments_dir: Option<PathBuf>,
    /// Remove the attachments directory override.
    #[arg(long)]
    pub clear_attachments: bool,
    /// Replace the ignored folders list.
    #[arg(long = "ignore", value_name = "PATH")]
    pub ignored_folders: Vec<PathBuf>,
    /// Remove all ignored folders.
    #[arg(long)]
    pub clear_ignored: bool,
    /// Set the daily note file-name format (e.g., `YYYY-MM-DD`).
    #[arg(long, value_name = "FORMAT")]
    pub daily_note_format: Option<String>,
    /// Remove the daily note format setting.
    #[arg(long)]
    pub clear_daily_note_format: bool,
    /// Set the preferred link style (e.g., `relative`, `absolute`).
    #[arg(long, value_name = "STYLE")]
    pub link_style: Option<String>,
    /// Remove the link style override.
    #[arg(long)]
    pub clear_link_style: bool,
}

impl WorkspaceSetCommand {
    fn affects_inventory(&self) -> bool {
        self.attachments_dir.is_some()
            || self.clear_attachments
            || !self.ignored_folders.is_empty()
            || self.clear_ignored
    }

    pub(super) fn has_mutations(&self) -> bool {
        self.affects_inventory()
            || self
                .daily_note_format
                .as_ref()
                .map(|value| !value.trim().is_empty())
                .unwrap_or(false)
            || self.clear_daily_note_format
            || self
                .link_style
                .as_ref()
                .map(|value| !value.trim().is_empty())
                .unwrap_or(false)
            || self.clear_link_style
    }
}

/// Execute the workspace command.
pub async fn run(ctx: &mut CommandContext, command: &WorkspaceCommand) -> Result<()> {
    match &command.action {
        WorkspaceAction::Show => handle_show(ctx),
        WorkspaceAction::Set(args) => handle_set(ctx, args).await,
    }
}

fn handle_show(ctx: &CommandContext) -> Result<()> {
    let vault_path = index::resolve_vault_path(ctx)?;
    let vault = Vault::new(VaultConfig::new(vault_path.clone()))?;

    println!("Workspace root: {}", vault_path.display());
    println!("Workspace kind: {:?}", vault.workspace_kind());
    println!("Workspace source: {:?}", vault.workspace_source());

    match load_workspace_file(&vault.paths().arrowhead_dir.join(WORKSPACE_CONFIG_FILE))? {
        Some(file) => {
            println!(
                "Configured attachments directory: {}",
                file.attachments_dir.as_deref().unwrap_or("<not set>")
            );
            if file.ignored_folders.is_empty() {
                println!("Ignored folders: <none>");
            } else {
                for folder in &file.ignored_folders {
                    println!("Ignored folder: {folder}");
                }
            }
            println!(
                "Daily note format: {}",
                file.daily_note_format.as_deref().unwrap_or("<not set>")
            );
            println!(
                "Link style: {}",
                file.link_style.as_deref().unwrap_or("<not set>")
            );
        }
        None => println!(
            "Workspace config: {} (missing)",
            vault
                .paths()
                .arrowhead_dir
                .join(WORKSPACE_CONFIG_FILE)
                .display()
        ),
    }

    Ok(())
}

async fn handle_set(ctx: &mut CommandContext, command: &WorkspaceSetCommand) -> Result<()> {
    if !command.has_mutations() {
        bail!(
            "no workspace settings were provided; use --attachments-dir/--ignore/... to update values"
        );
    }

    let vault_path = index::resolve_vault_path(ctx)?;
    let obsidian_dir = vault_path.join(".obsidian");
    if obsidian_dir.exists() {
        bail!(
            "Obsidian metadata detected at {}. Edit settings inside Obsidian instead of using `arrowhead workspace`.",
            obsidian_dir.display()
        );
    }

    let (_, paths) = index::load_vault_environment(&vault_path)?;
    let update = stage_update(&vault_path, command)?;
    let reindex = command.affects_inventory();
    let previous = if reindex {
        index::stop_for_maintenance(&paths).await?
    } else {
        None
    };
    let result = update
        .map(WorkspaceUpdate::persist)
        .transpose()
        .and_then(|_| {
            if reindex {
                prune_excluded_notes(&vault_path, &paths.arrowhead_dir.join("index.db"))?;
            }
            Ok(())
        });
    let restart = match previous {
        Some(status) => index::resume_after_maintenance(ctx, &paths, status).await,
        None => Ok(()),
    };
    result?;
    restart?;
    if reindex {
        println!("Restart any open MCP servers for this vault to reload workspace settings.");
    }
    println!(
        "Updated workspace configuration at {}",
        paths.arrowhead_dir.join(WORKSPACE_CONFIG_FILE).display()
    );
    Ok(())
}

// The daemon's full startup pass indexes newly visible files. Drop excluded
// rows immediately, even when the daemon is stopped or fails to restart.
fn prune_excluded_notes(root: &Path, db_path: &Path) -> Result<()> {
    if db_path.try_exists()? {
        let vault = Vault::new(VaultConfig::new(root.to_path_buf()))?;
        let mut excluded = vault.settings().ignored_folders().to_vec();
        if let Some(dir) = vault.settings().attachments_folder() {
            excluded.push(dir.to_path_buf());
        }
        if excluded.is_empty() {
            return Ok(());
        }
        let db = IndexDatabase::open_for_client(db_path)?;
        for (id, _) in db.notes_within(&excluded)? {
            db.remove_note(&id)?;
        }
    }
    Ok(())
}

pub(super) struct WorkspaceUpdate {
    target: PathBuf,
    staged: NamedTempFile,
}

impl WorkspaceUpdate {
    pub(super) fn persist(self) -> Result<()> {
        self.staged
            .persist(&self.target)
            .with_context(|| format!("failed to save {}", self.target.display()))?;
        Ok(())
    }
}

pub(super) fn stage_update(
    root: &Path,
    args: &WorkspaceSetCommand,
) -> Result<Option<WorkspaceUpdate>> {
    let dir = root.join(".arrowhead");
    let target = dir.join(WORKSPACE_CONFIG_FILE);
    if dir.is_symlink() || target.is_symlink() {
        bail!("refusing to update workspace settings through a symbolic link");
    }
    let existing = target.try_exists()?;
    let text = if existing {
        fs::read_to_string(&target)?
    } else {
        String::new()
    };
    let before: WorkspaceFile = toml::from_str(&text)
        .with_context(|| format!("invalid workspace file {}", target.display()))?;
    let mut after = before.clone();
    apply_mutations(root, args, &mut after)?;
    if existing && before == after {
        return Ok(None);
    }
    let merged = merge_settings(text, &before, &after)?;
    if toml::from_str::<WorkspaceFile>(&merged)? != after {
        bail!(
            "could not apply the workspace overrides to {}",
            target.display()
        );
    }
    fs::create_dir_all(&dir)?;
    let mut staged = NamedTempFile::new_in(&dir)?;
    staged.write_all(merged.as_bytes())?;
    if existing {
        staged
            .as_file()
            .set_permissions(fs::metadata(&target)?.permissions())?;
    }
    Ok(Some(WorkspaceUpdate { staged, target }))
}

// Edit only the changed top-level values. Re-serialising WorkspaceFile would
// discard custom tables, comments and settings this version doesn't know.
fn merge_settings(
    mut text: String,
    before: &WorkspaceFile,
    after: &WorkspaceFile,
) -> Result<String> {
    let source = toml::de::DeTable::parse(&text)?.into_inner();
    let before = toml::Table::try_from(before)?;
    let after = toml::Table::try_from(after)?;
    let mut edits = Vec::new();
    let mut added = toml::Table::new();
    for key in [
        "ignored_folders",
        "attachments_dir",
        "daily_note_format",
        "link_style",
    ] {
        if before.get(key) == after.get(key) {
            continue;
        }
        match (source.get_key_value(key), after.get(key)) {
            (Some((_, value)), Some(new)) => edits.push((value.span(), new.to_string())),
            (Some((name, value)), None) => {
                edits.push((name.span().start..value.span().end, String::new()))
            }
            (None, Some(new)) => {
                added.insert(key.into(), new.clone());
            }
            (None, None) => {}
        }
    }
    edits.sort_by_key(|(span, _)| std::cmp::Reverse(span.start));
    for (span, value) in edits {
        text.replace_range(span, &value);
    }
    text.insert_str(0, &toml::to_string(&added)?);
    Ok(text)
}

fn apply_mutations(
    vault_root: &Path,
    args: &WorkspaceSetCommand,
    file: &mut WorkspaceFile,
) -> Result<()> {
    if args.clear_attachments && args.attachments_dir.is_some() {
        bail!("cannot set and clear the attachments directory simultaneously");
    }
    if args.clear_ignored && !args.ignored_folders.is_empty() {
        bail!("cannot set and clear the ignored folders simultaneously");
    }
    if args.clear_daily_note_format && args.daily_note_format.is_some() {
        bail!("cannot set and clear the daily note format simultaneously");
    }
    if args.clear_link_style && args.link_style.is_some() {
        bail!("cannot set and clear the link style simultaneously");
    }

    if args.clear_attachments {
        file.attachments_dir = None;
    } else if let Some(dir) = &args.attachments_dir {
        file.attachments_dir = Some(relative_path_string(vault_root, dir)?);
    }

    if args.clear_ignored {
        file.ignored_folders.clear();
    } else if !args.ignored_folders.is_empty() {
        let mut ignored = Vec::new();
        for folder in &args.ignored_folders {
            ignored.push(relative_path_string(vault_root, folder)?);
        }
        ignored.sort();
        ignored.dedup();
        file.ignored_folders = ignored;
    }

    if args.clear_daily_note_format {
        file.daily_note_format = None;
    } else if let Some(format) = &args.daily_note_format {
        file.daily_note_format = normalise_optional_string(format);
    }

    if args.clear_link_style {
        file.link_style = None;
    } else if let Some(style) = &args.link_style {
        file.link_style = normalise_optional_string(style);
    }

    Ok(())
}

fn normalise_optional_string(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn set_command_detects_mutations() {
        let cmd = WorkspaceSetCommand {
            attachments_dir: None,
            clear_attachments: false,
            ignored_folders: Vec::new(),
            clear_ignored: false,
            daily_note_format: None,
            clear_daily_note_format: false,
            link_style: None,
            clear_link_style: false,
        };
        assert!(
            !cmd.has_mutations(),
            "empty command should report no mutations"
        );

        let mut mutated = cmd.clone();
        mutated.attachments_dir = Some(PathBuf::from("Assets"));
        assert!(
            mutated.has_mutations(),
            "attachments dir counts as mutation"
        );
    }

    #[test]
    fn apply_mutations_updates_workspace_file() {
        let temp = TempDir::new().expect("tempdir");
        let args = WorkspaceSetCommand {
            attachments_dir: Some(PathBuf::from("Assets")),
            clear_attachments: false,
            ignored_folders: vec![PathBuf::from("Drafts"), PathBuf::from("Private")],
            clear_ignored: false,
            daily_note_format: Some("YYYY-MM-DD".to_string()),
            clear_daily_note_format: false,
            link_style: Some("relative".to_string()),
            clear_link_style: false,
        };
        let mut file = WorkspaceFile::default();

        apply_mutations(temp.path(), &args, &mut file).expect("mutations apply");
        assert_eq!(file.attachments_dir.as_deref(), Some("Assets"));
        assert_eq!(
            file.ignored_folders,
            vec!["Drafts".to_string(), "Private".to_string()]
        );
        assert_eq!(file.daily_note_format.as_deref(), Some("YYYY-MM-DD"));
        assert_eq!(file.link_style.as_deref(), Some("relative"));
    }

    #[test]
    fn apply_mutations_rejects_conflicting_flags() {
        let temp = TempDir::new().expect("tempdir");
        let args = WorkspaceSetCommand {
            attachments_dir: Some(PathBuf::from("Assets")),
            clear_attachments: true,
            ignored_folders: Vec::new(),
            clear_ignored: false,
            daily_note_format: None,
            clear_daily_note_format: false,
            link_style: None,
            clear_link_style: false,
        };
        let mut file = WorkspaceFile::default();
        let err = apply_mutations(temp.path(), &args, &mut file)
            .expect_err("conflicting flags should error");
        assert!(
            err.to_string()
                .contains("set and clear the attachments directory"),
            "unexpected error: {err}"
        );
    }
}
