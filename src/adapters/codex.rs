use std::collections::HashSet;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use walkdir::WalkDir;

use super::validate_codex_source_id;
use crate::fs_ops::{canonical_path_is_within, expand_user_path, normalize_roots, remove_path};
use crate::recall_cli::SessionInfo;

pub fn resolve_codex_dir() -> Result<Option<PathBuf>> {
    let home = dirs::home_dir();
    if let Ok(raw) = std::env::var("CODEX_HOME") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let dir = expand_user_path(trimmed, home.as_deref());
            return Ok(dir.is_dir().then_some(dir));
        }
    }
    let Some(home) = home else {
        return Ok(None);
    };
    let dir = home.join(".codex");
    Ok(dir.is_dir().then_some(dir))
}

pub fn resolve_codex_session_dirs() -> Result<Vec<PathBuf>> {
    let Some(codex_dir) = resolve_codex_dir()? else {
        return Ok(Vec::new());
    };
    let mut dirs = Vec::new();
    for dir in [codex_dir.join("sessions"), codex_dir.join("archived_sessions")] {
        match fs::metadata(&dir) {
            Ok(meta) if meta.is_dir() => dirs.push(dir),
            Ok(_) => bail!("Codex session root is not a directory: {}", dir.display()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                bail!("failed to inspect Codex session root {}: {error}", dir.display())
            }
        }
    }
    Ok(dirs)
}

pub fn codex_session_roots(session: &SessionInfo) -> Result<Vec<PathBuf>> {
    let session_dirs = resolve_codex_session_dirs()?;
    codex_session_roots_under(
        session.source_file_path.as_deref().map(Path::new),
        &session.source_id,
        &session_dirs,
    )
}

#[derive(Debug, PartialEq, Eq)]
enum CodexRolloutKind {
    Primary,
    Segment(String),
}

fn classify_codex_session_file(path: &Path, source_id: &str) -> Option<CodexRolloutKind> {
    if !path.is_file() || uuid::Uuid::try_parse(source_id).is_err() {
        return None;
    }
    let name = path.file_name()?.to_str()?;
    let stem = [".jsonl.zst", ".jsonl.zstd", ".jsonl", ".json"]
        .into_iter()
        .find_map(|suffix| name.strip_suffix(suffix))?;
    if !stem.starts_with("rollout-") {
        return None;
    }
    if let Some(prefix) = stem.strip_suffix(source_id)
        && prefix.ends_with('-')
    {
        return Some(CodexRolloutKind::Primary);
    }
    let (before_seg, seg_id) = stem.rsplit_once('_')?;
    if uuid::Uuid::try_parse(seg_id).is_err() {
        return None;
    }
    let prefix = before_seg.strip_suffix(source_id)?;
    prefix.ends_with('-').then(|| CodexRolloutKind::Segment(seg_id.to_string()))
}

pub fn codex_session_roots_under(
    indexed_path: Option<&Path>,
    source_id: &str,
    session_dirs: &[PathBuf],
) -> Result<Vec<PathBuf>> {
    if uuid::Uuid::try_parse(source_id).is_err() {
        return Ok(Vec::new());
    }
    let mut matches = Vec::new();
    let mut primary_count = 0usize;
    let mut seen_segments = HashSet::new();

    for session_dir in session_dirs {
        if !session_dir.is_dir() {
            continue;
        }
        for entry in WalkDir::new(session_dir).follow_links(false) {
            let entry = entry.with_context(|| {
                format!("failed to scan Codex session root {}", session_dir.display())
            })?;
            let path = entry.path();
            if let Some(kind) = classify_codex_session_file(path, source_id) {
                if !canonical_path_is_within(path, session_dir) {
                    bail!("unsafe Codex rollout path: {}", path.display());
                }
                match kind {
                    CodexRolloutKind::Primary => primary_count += 1,
                    CodexRolloutKind::Segment(seg) => {
                        if !seen_segments.insert(seg) {
                            bail!(
                                "duplicate Codex segment matched source id {source_id}; refusing ambiguous native deletion"
                            );
                        }
                    }
                }
                matches.push(path.to_path_buf());
            }
        }
    }
    if let Some(path) = indexed_path
        && session_dirs.iter().any(|root| canonical_path_is_within(path, root))
        && classify_codex_session_file(path, source_id).is_some()
    {
        matches.push(path.to_path_buf());
    }
    if primary_count > 1 {
        bail!(
            "multiple Codex primary rollout files matched source id {source_id}; refusing ambiguous native deletion"
        );
    }
    normalize_roots(matches)
}

pub(super) fn codex_native_absence_confirmed(session: &SessionInfo) -> Result<bool> {
    if uuid::Uuid::try_parse(&session.source_id).is_err() {
        return Ok(false);
    }
    let session_dirs = resolve_codex_session_dirs()?;
    if session_dirs.is_empty() {
        return Ok(session.source_file_path.is_none() && resolve_codex_dir()?.is_some());
    }
    let indexed_ok = session
        .source_file_path
        .as_deref()
        .map(Path::new)
        .is_none_or(|path| session_dirs.iter().any(|root| path.starts_with(root)));
    if !indexed_ok {
        return Ok(false);
    }
    Ok(codex_session_roots_under(
        session.source_file_path.as_deref().map(Path::new),
        &session.source_id,
        &session_dirs,
    )?
    .is_empty())
}

pub fn reconcile_failed_codex_delete(
    session: &SessionInfo,
    planned_roots: &[PathBuf],
) -> Result<bool> {
    let current_roots = codex_session_roots(session)?;
    if current_roots.is_empty() && codex_native_absence_confirmed(session)? {
        return Ok(true);
    }
    if !current_roots.is_empty() && current_roots == planned_roots {
        for root in &current_roots {
            remove_path(root).with_context(|| {
                format!(
                    "Codex delete command failed and fallback could not remove validated rollout {}",
                    root.display()
                )
            })?;
        }
        return Ok(true);
    }
    Ok(false)
}

fn read_regular_codex_index(path: &Path) -> Result<Option<String>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
            bail!("refusing to access symlinked or non-regular Codex index: {}", path.display());
        }
        Ok(_) => Ok(Some(fs::read_to_string(path)?)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub fn codex_session_index_has_id(source_id: &str) -> Result<bool> {
    let Some(codex_dir) = resolve_codex_dir()? else {
        return Ok(false);
    };
    codex_session_index_has_id_under(&codex_dir, source_id)
}

pub fn codex_session_index_has_id_under(codex_dir: &Path, source_id: &str) -> Result<bool> {
    let path = codex_dir.join("session_index.jsonl");
    let Some(content) = read_regular_codex_index(&path)? else {
        return Ok(false);
    };
    Ok(content.lines().any(|line| {
        serde_json::from_str::<serde_json::Value>(line)
            .ok()
            .and_then(|value| value.get("id").and_then(|id| id.as_str()).map(|id| id == source_id))
            == Some(true)
    }))
}

pub fn backup_codex_session_index(source_id: &str, trash_dir: &Path) -> Result<()> {
    let Some(codex_dir) = resolve_codex_dir()? else {
        return Ok(());
    };
    let path = codex_dir.join("session_index.jsonl");
    let Some(content) = read_regular_codex_index(&path)? else {
        return Ok(());
    };
    let mut matching = String::new();
    for line in content.lines() {
        if serde_json::from_str::<serde_json::Value>(line)
            .ok()
            .and_then(|value| value.get("id").and_then(|id| id.as_str()).map(|id| id == source_id))
            == Some(true)
        {
            matching.push_str(line);
            matching.push('\n');
        }
    }
    if !matching.is_empty() {
        fs::write(trash_dir.join("codex-session-index.jsonl"), matching)?;
    }
    Ok(())
}

pub fn restore_codex_session_index(trash_dir: &Path, expected_source_id: &str) -> Result<()> {
    let Some(codex_dir) = resolve_codex_dir()? else {
        return Ok(());
    };
    restore_codex_session_index_under(&codex_dir, trash_dir, expected_source_id)
}

pub fn restore_codex_session_index_under(
    codex_dir: &Path,
    trash_dir: &Path,
    expected_source_id: &str,
) -> Result<()> {
    validate_codex_source_id(expected_source_id)?;
    let backup = trash_dir.join("codex-session-index.jsonl");
    let Some(backup_content) = read_regular_codex_index(&backup)? else {
        return Ok(());
    };
    let mut validated_lines = Vec::new();
    for line in backup_content.lines() {
        if line.is_empty() {
            continue;
        }
        let value = serde_json::from_str::<serde_json::Value>(line).with_context(|| {
            format!("invalid JSON line in Codex index backup {}", backup.display())
        })?;
        if value.get("id").and_then(|id| id.as_str()) != Some(expected_source_id) {
            bail!(
                "Codex index backup {} contains an entry not matching source id {}",
                backup.display(),
                expected_source_id
            );
        }
        validated_lines.push(line);
    }
    if validated_lines.is_empty() {
        return Ok(());
    }
    fs::create_dir_all(codex_dir)?;
    let path = codex_dir.join("session_index.jsonl");
    let mut current = read_regular_codex_index(&path)?.unwrap_or_default();
    if !current.is_empty() && !current.ends_with('\n') {
        current.push('\n');
    }
    for line in validated_lines {
        if !current.lines().any(|existing| existing == line) {
            current.push_str(line);
            current.push('\n');
        }
    }
    let mut temp = tempfile::NamedTempFile::new_in(codex_dir)?;
    temp.write_all(current.as_bytes())?;
    temp.as_file().sync_all()?;
    temp.persist(&path).map_err(|error| error.error)?;
    Ok(())
}

pub fn prune_codex_session_index(source_id: &str) -> Result<()> {
    let Some(codex_dir) = resolve_codex_dir()? else {
        return Ok(());
    };
    prune_codex_session_index_under(&codex_dir, source_id)
}

pub fn prune_codex_session_index_under(codex_dir: &Path, source_id: &str) -> Result<()> {
    let path = codex_dir.join("session_index.jsonl");
    let Some(content) = read_regular_codex_index(&path)? else {
        return Ok(());
    };
    let mut kept = String::new();
    for line in content.lines() {
        let keep = serde_json::from_str::<serde_json::Value>(line)
            .ok()
            .and_then(|value| value.get("id").and_then(|id| id.as_str()).map(|id| id != source_id))
            .unwrap_or(true);
        if keep {
            kept.push_str(line);
            kept.push('\n');
        }
    }
    if kept == content {
        return Ok(());
    }
    let parent = path.parent().ok_or_else(|| anyhow::anyhow!("Codex index has no parent"))?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(kept.as_bytes())?;
    temp.as_file().sync_all()?;
    temp.persist(&path).map_err(|error| error.error)?;
    Ok(())
}
