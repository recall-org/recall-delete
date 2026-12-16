use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::adapters;
use crate::fs_ops::{
    copy_path, ensure_dir_0700, move_path, nonexistent_target_is_within_any, remove_path,
    sanitize_component,
};
use crate::recall_cli::{RecallCli, SessionInfo, UnforgetOutcome};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum BackupKind {
    #[default]
    Normal,
    Opencode,
    AlreadyForgotten,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrashManifest {
    #[serde(default = "default_manifest_version")]
    pub version: u32,
    pub recall_session_id: String,
    pub source: String,
    pub source_id: String,
    pub deleted_at_ms: i64,
    pub original_paths: Vec<String>,
    pub native_delete_command: Option<String>,
    #[serde(default)]
    pub parent_session_id: Option<String>,
    #[serde(default)]
    pub batch_id: Option<String>,
    #[serde(default)]
    pub depth: usize,
    #[serde(default)]
    pub backup_kind: BackupKind,
}

fn default_manifest_version() -> u32 {
    1
}

#[derive(Debug, Clone, Serialize)]
pub struct TrashEntry {
    pub name: String,
    pub recall_session_id: String,
    pub source: String,
    pub source_id: String,
    pub deleted_at_ms: i64,
    pub dir: PathBuf,
    pub parent_session_id: Option<String>,
    pub batch_id: Option<String>,
    pub depth: usize,
    pub backup_kind: BackupKind,
}

#[derive(Debug, Clone, Serialize)]
pub struct RestoreResult {
    pub entry: String,
    pub source: String,
    pub source_id: String,
    pub restored_mode: Option<String>,
    pub session_id: Option<String>,
}

#[derive(Debug)]
pub struct TrashMove {
    pub dir: PathBuf,
    pub moved: Vec<(PathBuf, PathBuf)>,
}

#[derive(Debug)]
pub struct MoveTrashError {
    pub error: anyhow::Error,
    pub rollback_failed: bool,
}

pub fn trash_root() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("RECALL_TRASH_DIR").filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(path));
    }
    if let Some(path) = std::env::var_os("RECALL_DATA_DIR").filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(path).join("trash"));
    }
    let data_dir =
        dirs::data_dir().ok_or_else(|| anyhow::anyhow!("cannot determine data directory"))?;
    Ok(data_dir.join("recall").join("trash"))
}

pub fn new_trash_dir(session: &SessionInfo, deleted_at_ms: i64) -> Result<PathBuf> {
    let base = format!(
        "{}-{}-{}",
        deleted_at_ms,
        sanitize_component(&session.source),
        sanitize_component(&session.source_id)
    );
    let root = trash_root()?;
    ensure_dir_0700(&root)?;
    let mut candidate = root.join(&base);
    let mut suffix = 1u32;
    while fs::symlink_metadata(&candidate).is_ok() {
        candidate = root.join(format!("{base}-{suffix}"));
        suffix += 1;
    }
    ensure_dir_0700(&candidate)?;
    Ok(candidate)
}

#[allow(clippy::too_many_arguments)]
pub fn write_manifest(
    session: &SessionInfo,
    roots: &[PathBuf],
    trash_dir: &Path,
    deleted_at_ms: i64,
    native_delete_command: Option<String>,
    parent_session_id: Option<String>,
    batch_id: Option<String>,
    depth: usize,
    backup_kind: BackupKind,
) -> Result<()> {
    let manifest = TrashManifest {
        version: 3,
        recall_session_id: session.id.clone(),
        source: session.source.clone(),
        source_id: session.source_id.clone(),
        deleted_at_ms,
        original_paths: roots.iter().map(|path| path.to_string_lossy().into_owned()).collect(),
        native_delete_command,
        parent_session_id,
        batch_id,
        depth,
        backup_kind,
    };
    fs::write(trash_dir.join("manifest.json"), serde_json::to_vec_pretty(&manifest)?)?;
    Ok(())
}

pub fn trash_path_for_root(trash_dir: &Path, index: usize, root: &Path) -> PathBuf {
    let name = root
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_string)
        .unwrap_or_else(|| "session-data".to_string());
    trash_dir.join(format!("{index}-{name}"))
}

pub fn backup_roots(roots: &[PathBuf], trash_dir: &Path) -> Result<()> {
    if roots.is_empty() {
        bail!("no native session files are available for a safety backup");
    }
    for (index, root) in roots.iter().enumerate() {
        let dest = trash_path_for_root(trash_dir, index, root);
        copy_path(root, &dest).with_context(|| {
            format!("failed to back up {} to {}", root.display(), dest.display())
        })?;
    }
    Ok(())
}

pub fn move_roots_to_trash(
    roots: &[PathBuf],
    trash_dir: &Path,
) -> std::result::Result<TrashMove, MoveTrashError> {
    let mut moved = Vec::new();
    for (index, root) in roots.iter().enumerate() {
        let dest = trash_path_for_root(trash_dir, index, root);
        if let Err(error) = move_path(root, &dest) {
            let rollback = TrashMove { dir: trash_dir.to_path_buf(), moved };
            return match rollback_trash_move(&rollback) {
                Ok(()) => Err(MoveTrashError {
                    error: error.context(format!(
                        "failed to move {} to {}",
                        root.display(),
                        dest.display()
                    )),
                    rollback_failed: false,
                }),
                Err(rollback_error) => Err(MoveTrashError {
                    error: anyhow::anyhow!(
                        "failed to move {} to {}: {error}; rollback also failed: {rollback_error}; preserved trash backup at {}",
                        root.display(),
                        dest.display(),
                        trash_dir.display()
                    ),
                    rollback_failed: true,
                }),
            };
        }
        moved.push((root.clone(), dest));
    }
    Ok(TrashMove { dir: trash_dir.to_path_buf(), moved })
}

pub fn rollback_trash_move(trash_move: &TrashMove) -> Result<()> {
    for (original, trashed) in trash_move.moved.iter().rev() {
        if fs::symlink_metadata(trashed).is_ok() {
            move_path(trashed, original).with_context(|| {
                format!("failed to restore {} to {}", trashed.display(), original.display())
            })?;
        }
    }
    if fs::symlink_metadata(&trash_move.dir).is_ok() {
        fs::remove_dir_all(&trash_move.dir)?;
    }
    Ok(())
}

pub fn list_trash() -> Result<Vec<TrashEntry>> {
    let root = trash_root()?;
    list_trash_under(&root)
}

pub fn list_trash_under(root: &Path) -> Result<Vec<TrashEntry>> {
    let mut entries = Vec::new();
    let items = match fs::read_dir(root) {
        Ok(items) => items,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(entries),
        Err(error) => return Err(error.into()),
    };
    for item in items {
        let item = item?;
        if !item.file_type()?.is_dir() {
            continue;
        }
        let dir = item.path();
        let manifest_path = dir.join("manifest.json");
        let Ok(file) = fs::File::open(&manifest_path) else {
            continue;
        };
        let Ok(manifest) = serde_json::from_reader::<_, TrashManifest>(file) else {
            continue;
        };
        entries.push(TrashEntry {
            name: item.file_name().to_string_lossy().into_owned(),
            recall_session_id: manifest.recall_session_id,
            source: manifest.source,
            source_id: manifest.source_id,
            deleted_at_ms: manifest.deleted_at_ms,
            dir,
            parent_session_id: manifest.parent_session_id,
            batch_id: manifest.batch_id,
            depth: manifest.depth,
            backup_kind: manifest.backup_kind,
        });
    }
    entries.sort_by(|a, b| b.deleted_at_ms.cmp(&a.deleted_at_ms).then_with(|| a.name.cmp(&b.name)));
    Ok(entries)
}

pub fn sort_restore_entries_top_down(entries: &mut [TrashEntry]) {
    let parent_map: HashMap<String, Option<String>> = entries
        .iter()
        .map(|entry| (entry.recall_session_id.clone(), entry.parent_session_id.clone()))
        .collect();
    let mut computed_depth: HashMap<String, usize> = HashMap::new();
    for entry in entries.iter() {
        let mut depth = 0usize;
        let mut cursor = entry.parent_session_id.as_deref();
        let mut visited = HashSet::new();
        visited.insert(entry.recall_session_id.as_str());
        while let Some(parent_id) = cursor {
            if !visited.insert(parent_id) {
                break;
            }
            depth += 1;
            cursor = parent_map.get(parent_id).and_then(|p| p.as_deref());
        }
        let effective = if depth > 0 { depth } else { entry.depth };
        computed_depth.insert(entry.recall_session_id.clone(), effective);
    }
    entries.sort_by(|a, b| {
        let da = computed_depth.get(&a.recall_session_id).copied().unwrap_or(a.depth);
        let db = computed_depth.get(&b.recall_session_id).copied().unwrap_or(b.depth);
        da.cmp(&db)
            .then_with(|| a.deleted_at_ms.cmp(&b.deleted_at_ms))
            .then_with(|| a.name.cmp(&b.name))
    });
}

pub fn restore_trash(
    cli: &RecallCli,
    name: &str,
    restore_batch: bool,
) -> Result<Vec<RestoreResult>> {
    let all = list_trash()?;
    let target = all
        .iter()
        .find(|entry| entry.name == name)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("trash entry not found: {name}"))?;

    let mut to_restore = if restore_batch && let Some(batch_id) = target.batch_id.as_deref() {
        all.into_iter()
            .filter(|entry| entry.batch_id.as_deref() == Some(batch_id))
            .collect::<Vec<_>>()
    } else {
        vec![target]
    };

    sort_restore_entries_top_down(&mut to_restore);

    let mut results = Vec::with_capacity(to_restore.len());
    for entry in to_restore {
        let trusted_roots = adapters::trusted_roots_for_source(&entry.source)?;
        results.push(restore_single_entry_with_roots(cli, &entry, &trusted_roots)?);
    }
    Ok(results)
}

pub fn restore_single_entry_with_roots(
    cli: &RecallCli,
    entry: &TrashEntry,
    trusted_roots: &[PathBuf],
) -> Result<RestoreResult> {
    let manifest: TrashManifest =
        serde_json::from_reader(fs::File::open(entry.dir.join("manifest.json"))?)?;

    for (index, original) in manifest.original_paths.iter().enumerate() {
        let original = PathBuf::from(original);
        let backup = trash_path_for_root(&entry.dir, index, &original);
        if fs::symlink_metadata(&backup).is_err() {
            bail!(
                "incomplete trash backup in {}: missing expected backup {}",
                entry.dir.display(),
                backup.display()
            );
        }
        if !nonexistent_target_is_within_any(&original, trusted_roots) {
            bail!(
                "refusing to restore {} outside trusted roots for source {}",
                original.display(),
                manifest.source
            );
        }
        match fs::symlink_metadata(&original) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Ok(_) => {
                bail!(
                    "cannot restore {}; destination path or symlink already exists",
                    original.display()
                );
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("failed to inspect restore destination {}", original.display())
                });
            }
        }
    }

    let export_path = entry.dir.join("recall-session.jsonl");
    let opencode_export_path = entry.dir.join("session-export.json");
    match manifest.backup_kind {
        BackupKind::Normal => {
            if !export_path.is_file() {
                bail!(
                    "incomplete trash backup in {}: missing recall-session.jsonl",
                    entry.dir.display()
                );
            }
        }
        BackupKind::Opencode => {
            if !opencode_export_path.is_file() {
                bail!(
                    "incomplete OpenCode trash backup in {}: missing session-export.json",
                    entry.dir.display()
                );
            }
            if !manifest.recall_session_id.starts_with("forgotten:") && !export_path.is_file() {
                bail!(
                    "incomplete OpenCode trash backup in {}: missing recall-session.jsonl",
                    entry.dir.display()
                );
            }
        }
        BackupKind::AlreadyForgotten => {}
    }

    let mut copied: Vec<PathBuf> = Vec::new();
    for (index, original) in manifest.original_paths.iter().enumerate() {
        let original = PathBuf::from(original);
        let backup = trash_path_for_root(&entry.dir, index, &original);
        if let Err(error) = copy_path(&backup, &original) {
            for restored in copied.iter().rev() {
                let _ = remove_path(restored);
            }
            return Err(error);
        }
        copied.push(original);
    }

    if manifest.source == "codex"
        && let Err(error) = adapters::restore_codex_session_index(&entry.dir)
    {
        for restored in copied.iter().rev() {
            let _ = remove_path(restored);
        }
        return Err(error);
    }

    if manifest.backup_kind == BackupKind::Opencode {
        let native_ok =
            adapters::restore_opencode_export(&manifest.source_id, &opencode_export_path)?;
        if !native_ok {
            eprintln!(
                "OpenCode native import could not be verified; preserved export backup at {}",
                opencode_export_path.display()
            );
            bail!(
                "OpenCode native import did not confirm restore for {}; preserved {}",
                manifest.source_id,
                opencode_export_path.display()
            );
        }
    }

    let outcome: UnforgetOutcome = match manifest.backup_kind {
        BackupKind::AlreadyForgotten => {
            eprintln!(
                "restored native files for already-forgotten {} {}; tombstone kept. Run `recall session unforget --source {} --source-id {}` followed by `recall sync` to re-index.",
                manifest.source, manifest.source_id, manifest.source, manifest.source_id
            );
            UnforgetOutcome {
                restored_mode: Some("already_forgotten_native_only".to_string()),
                session_id: None,
            }
        }
        BackupKind::Opencode if manifest.recall_session_id.starts_with("forgotten:") => {
            eprintln!(
                "restored OpenCode session {} for already-forgotten entry; tombstone kept. Run `recall session unforget --source opencode --source-id {}` followed by `recall sync` to re-index.",
                manifest.source_id, manifest.source_id
            );
            UnforgetOutcome {
                restored_mode: Some("already_forgotten_native_only".to_string()),
                session_id: None,
            }
        }
        BackupKind::Normal | BackupKind::Opencode => match cli.unforget_restore(&export_path) {
            Ok(outcome) => outcome,
            Err(error) => {
                for restored in copied.iter().rev() {
                    let _ = remove_path(restored);
                }
                return Err(error);
            }
        },
    };

    fs::remove_dir_all(&entry.dir)?;
    Ok(RestoreResult {
        entry: entry.name.clone(),
        source: manifest.source,
        source_id: manifest.source_id,
        restored_mode: outcome.restored_mode,
        session_id: outcome.session_id,
    })
}

pub fn purge_trash(name: &str) -> Result<TrashEntry> {
    let root = trash_root()?;
    purge_trash_under(&root, name)
}

pub fn purge_trash_under(root: &Path, name: &str) -> Result<TrashEntry> {
    let entries = list_trash_under(root)?;
    let target = entries
        .into_iter()
        .find(|entry| entry.name == name)
        .ok_or_else(|| anyhow::anyhow!("trash entry not found: {name}"))?;
    fs::remove_dir_all(&target.dir)?;
    Ok(target)
}

pub fn empty_trash() -> Result<usize> {
    let root = trash_root()?;
    empty_trash_under(&root)
}

pub fn empty_trash_under(root: &Path) -> Result<usize> {
    let items = match fs::read_dir(root) {
        Ok(items) => items,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error.into()),
    };
    let mut removed = 0;
    for item in items {
        let item = item?;
        let path = item.path();
        if !item.file_type()?.is_dir() {
            continue;
        }
        let manifest_path = path.join("manifest.json");
        let valid = fs::File::open(&manifest_path)
            .ok()
            .and_then(|file| serde_json::from_reader::<_, TrashManifest>(file).ok())
            .is_some();
        if !valid {
            eprintln!("skipping unrecognized directory in trash root: {}", path.display());
            continue;
        }
        fs::remove_dir_all(&path)?;
        removed += 1;
    }
    Ok(removed)
}
