use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::adapters;
use crate::fs_ops::{copy_path, move_path, remove_path, sanitize_component};
use crate::recall_cli::{RecallCli, SessionInfo, UnforgetOutcome};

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
    let mut candidate = root.join(&base);
    let mut suffix = 1u32;
    while candidate.exists() {
        candidate = root.join(format!("{base}-{suffix}"));
        suffix += 1;
    }
    fs::create_dir_all(&candidate)?;
    Ok(candidate)
}

pub fn write_manifest(
    session: &SessionInfo,
    roots: &[PathBuf],
    trash_dir: &Path,
    deleted_at_ms: i64,
    native_delete_command: Option<String>,
    parent_session_id: Option<String>,
    batch_id: Option<String>,
) -> Result<()> {
    let manifest = TrashManifest {
        version: 2,
        recall_session_id: session.id.clone(),
        source: session.source.clone(),
        source_id: session.source_id.clone(),
        deleted_at_ms,
        original_paths: roots.iter().map(|path| path.to_string_lossy().into_owned()).collect(),
        native_delete_command,
        parent_session_id,
        batch_id,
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

pub fn move_roots_to_trash(roots: &[PathBuf], trash_dir: &Path) -> Result<TrashMove> {
    let mut moved = Vec::new();
    for (index, root) in roots.iter().enumerate() {
        let dest = trash_path_for_root(trash_dir, index, root);
        if let Err(error) = move_path(root, &dest) {
            let rollback = TrashMove { dir: trash_dir.to_path_buf(), moved };
            let _ = rollback_trash_move(&rollback);
            return Err(error).with_context(|| {
                format!("failed to move {} to {}", root.display(), dest.display())
            });
        }
        moved.push((root.clone(), dest));
    }
    Ok(TrashMove { dir: trash_dir.to_path_buf(), moved })
}

pub fn rollback_trash_move(trash_move: &TrashMove) -> Result<()> {
    for (original, trashed) in trash_move.moved.iter().rev() {
        if trashed.exists() {
            move_path(trashed, original).with_context(|| {
                format!("failed to restore {} to {}", trashed.display(), original.display())
            })?;
        }
    }
    if trash_move.dir.exists() {
        fs::remove_dir_all(&trash_move.dir)?;
    }
    Ok(())
}

pub fn list_trash() -> Result<Vec<TrashEntry>> {
    let root = trash_root()?;
    let mut entries = Vec::new();
    let items = match fs::read_dir(&root) {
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
        });
    }
    entries.sort_by(|a, b| b.deleted_at_ms.cmp(&a.deleted_at_ms).then_with(|| a.name.cmp(&b.name)));
    Ok(entries)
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

    to_restore.sort_by_key(|entry| (entry.parent_session_id.is_some(), entry.deleted_at_ms));

    let mut results = Vec::with_capacity(to_restore.len());
    for entry in to_restore {
        results.push(restore_single_entry(cli, &entry)?);
    }
    Ok(results)
}

fn restore_single_entry(cli: &RecallCli, entry: &TrashEntry) -> Result<RestoreResult> {
    let manifest: TrashManifest =
        serde_json::from_reader(fs::File::open(entry.dir.join("manifest.json"))?)?;
    for (index, original) in manifest.original_paths.iter().enumerate() {
        let original = PathBuf::from(original);
        let backup = trash_path_for_root(&entry.dir, index, &original);
        if !backup.exists() {
            continue;
        }
        if original.exists() {
            bail!("cannot restore {}; native path already exists", original.display());
        }
    }

    let mut copied: Vec<PathBuf> = Vec::new();
    for (index, original) in manifest.original_paths.iter().enumerate() {
        let original = PathBuf::from(original);
        let backup = trash_path_for_root(&entry.dir, index, &original);
        if backup.exists() {
            if let Err(error) = copy_path(&backup, &original) {
                for restored in copied.iter().rev() {
                    let _ = remove_path(restored);
                }
                return Err(error);
            }
            copied.push(original);
        }
    }

    if manifest.source == "codex"
        && let Err(error) = adapters::restore_codex_session_index(&entry.dir)
    {
        for restored in copied.iter().rev() {
            let _ = remove_path(restored);
        }
        return Err(error);
    }

    let export_path = entry.dir.join("recall-session.jsonl");
    let outcome: UnforgetOutcome = if export_path.is_file() {
        match cli.unforget_restore(&export_path) {
            Ok(outcome) => outcome,
            Err(error) => {
                for restored in copied.iter().rev() {
                    let _ = remove_path(restored);
                }
                return Err(error);
            }
        }
    } else {
        UnforgetOutcome { restored_mode: Some("native_files_only".to_string()), session_id: None }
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

pub fn empty_trash() -> Result<usize> {
    let root = trash_root()?;
    let Ok(items) = fs::read_dir(&root) else {
        return Ok(0);
    };
    let mut removed = 0;
    for item in items {
        let item = item?;
        if item.file_type()?.is_dir() {
            fs::remove_dir_all(item.path())?;
            removed += 1;
        }
    }
    Ok(removed)
}
