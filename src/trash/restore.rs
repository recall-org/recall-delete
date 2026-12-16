use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use walkdir::WalkDir;

use super::{
    BackupKind, RestoreResult, TrashEntry, TrashManifest, list_trash, trash_path_for_root,
};
use crate::adapters;
use crate::fs_ops::{
    copy_path, is_regular_non_symlink_file, open_regular_non_symlink_file, remove_path,
    resolve_nonexistent_target_within_any,
};
use crate::recall_cli::{RecallCli, UnforgetOutcome};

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

fn parse_and_validate_original_paths(raw_paths: &[String]) -> Result<Vec<PathBuf>> {
    let mut paths: Vec<PathBuf> = Vec::with_capacity(raw_paths.len());
    for raw in raw_paths {
        if raw.is_empty() {
            bail!("trash manifest contains an empty original path");
        }
        if raw.ends_with('/') || raw.ends_with('\\') {
            bail!("trash manifest contains a trailing separator in original path: {raw}");
        }
        let path = PathBuf::from(raw);
        if !path.is_absolute() || path.file_name().is_none() {
            bail!("trash manifest contains a relative or root original path: {}", path.display());
        }
        let normalized: PathBuf = path.components().collect();
        if normalized.as_os_str() != path.as_os_str()
            || !normalized.components().all(|comp| {
                matches!(comp, Component::Prefix(_) | Component::RootDir | Component::Normal(_))
            })
        {
            bail!("trash manifest contains a non-normalized original path: {}", path.display());
        }
        for existing in &paths {
            if normalized == *existing
                || normalized.starts_with(existing)
                || existing.starts_with(&normalized)
            {
                bail!(
                    "overlapping or duplicate original_paths in trash manifest: {} vs {}",
                    existing.display(),
                    normalized.display()
                );
            }
        }
        paths.push(normalized);
    }
    Ok(paths)
}

fn path_has_memory_component(path: &Path) -> bool {
    path.components()
        .any(|comp| comp.as_os_str().to_str().is_some_and(|s| s.eq_ignore_ascii_case("memory")))
}

fn validate_restore_target_within_roots(
    source: &str,
    original: &Path,
    backup: &Path,
    trusted_roots: &[PathBuf],
) -> Result<()> {
    let Some((resolved_target, resolved_root)) =
        resolve_nonexistent_target_within_any(original, trusted_roots)
    else {
        bail!(
            "refusing to restore {} outside trusted roots for source {}",
            original.display(),
            source
        );
    };
    if source == "claude-code" {
        let rel = resolved_target.strip_prefix(&resolved_root).unwrap_or(&resolved_target);
        if path_has_memory_component(rel) {
            bail!(
                "refusing to restore {} into protected Claude memory directory",
                original.display()
            );
        }
        if resolved_root.file_name().and_then(|name| name.to_str()) == Some("projects") {
            if rel.components().count() < 2 {
                bail!(
                    "refusing to restore {} directly under Claude projects root",
                    original.display()
                );
            }
            if fs::symlink_metadata(backup).is_ok_and(|meta| meta.is_dir()) {
                for item in WalkDir::new(backup).follow_links(false) {
                    let item = item.with_context(|| {
                        format!("failed to inspect Claude backup directory {}", backup.display())
                    })?;
                    let sub_rel = item.path().strip_prefix(backup).unwrap_or(item.path());
                    if path_has_memory_component(sub_rel) {
                        bail!(
                            "refusing to restore backup containing protected Claude memory path: {}",
                            item.path().display()
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

pub fn restore_single_entry_with_roots(
    cli: &RecallCli,
    entry: &TrashEntry,
    trusted_roots: &[PathBuf],
) -> Result<RestoreResult> {
    let manifest_file = open_regular_non_symlink_file(&entry.dir.join("manifest.json"))?;
    let manifest: TrashManifest = serde_json::from_reader(manifest_file)?;
    let originals = parse_and_validate_original_paths(&manifest.original_paths)?;

    for (index, original) in originals.iter().enumerate() {
        let backup = trash_path_for_root(&entry.dir, index, original);
        let backup_meta = fs::symlink_metadata(&backup).with_context(|| {
            format!(
                "incomplete trash backup in {}: missing expected backup {}",
                entry.dir.display(),
                backup.display()
            )
        })?;
        if backup_meta.file_type().is_symlink() {
            bail!("refusing to restore symlinked backup path: {}", backup.display());
        }
        validate_restore_target_within_roots(&manifest.source, original, &backup, trusted_roots)?;
        match fs::symlink_metadata(original) {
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
            if !is_regular_non_symlink_file(&export_path) {
                bail!(
                    "incomplete trash backup in {}: missing or unsafe recall-session.jsonl",
                    entry.dir.display()
                );
            }
        }
        BackupKind::Opencode => {
            if !is_regular_non_symlink_file(&opencode_export_path) {
                bail!(
                    "incomplete OpenCode trash backup in {}: missing or unsafe session-export.json",
                    entry.dir.display()
                );
            }
            if !manifest.recall_session_id.starts_with("forgotten:")
                && !is_regular_non_symlink_file(&export_path)
            {
                bail!(
                    "incomplete OpenCode trash backup in {}: missing or unsafe recall-session.jsonl",
                    entry.dir.display()
                );
            }
        }
        BackupKind::AlreadyForgotten => {}
    }

    let mut copied: Vec<PathBuf> = Vec::new();
    for (index, original) in originals.iter().enumerate() {
        let backup = trash_path_for_root(&entry.dir, index, original);
        if let Err(error) =
            validate_restore_target_within_roots(&manifest.source, original, &backup, trusted_roots)
        {
            for restored in copied.iter().rev() {
                let _ = remove_path(restored);
            }
            return Err(error);
        }
        match fs::symlink_metadata(original) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Ok(_) => {
                for restored in copied.iter().rev() {
                    let _ = remove_path(restored);
                }
                bail!(
                    "cannot restore {}; destination path or symlink already exists",
                    original.display()
                );
            }
            Err(error) => {
                for restored in copied.iter().rev() {
                    let _ = remove_path(restored);
                }
                return Err(error).with_context(|| {
                    format!("failed to inspect restore destination {}", original.display())
                });
            }
        }
        if let Err(error) = copy_path(&backup, original) {
            let _ = remove_path(original);
            for restored in copied.iter().rev() {
                let _ = remove_path(restored);
            }
            return Err(error);
        }
        copied.push(original.clone());
    }

    if manifest.source == "codex"
        && let Err(error) = adapters::restore_codex_session_index(&entry.dir, &manifest.source_id)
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
