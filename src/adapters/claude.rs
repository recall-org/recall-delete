use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use walkdir::WalkDir;

use crate::fs_ops::{canonical_path_is_within, expand_user_path, normalize_roots};
use crate::recall_cli::SessionInfo;

pub fn resolve_claude_dirs() -> Result<Vec<PathBuf>> {
    let home = dirs::home_dir();
    if let Ok(raw) = std::env::var("CLAUDE_CONFIG_DIR") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let dir = expand_user_path(trimmed, home.as_deref());
            return Ok(if dir.is_dir() { vec![dir] } else { Vec::new() });
        }
    }
    let mut dirs = Vec::new();
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|value| !value.is_empty()) {
        let dir = PathBuf::from(xdg).join("claude-code");
        if dir.is_dir() {
            dirs.push(dir);
        }
    }
    if let Some(home) = home {
        let dir = home.join(".claude");
        if dir.is_dir() && !dirs.iter().any(|existing| existing == &dir) {
            dirs.push(dir);
        }
    }
    Ok(dirs)
}

pub(super) fn claude_session_roots(session: &SessionInfo) -> Result<Vec<PathBuf>> {
    let claude_dirs = resolve_claude_dirs()?;
    claude_session_roots_under(
        &session.source_id,
        session.source_file_path.as_deref().map(Path::new),
        &claude_dirs,
    )
}

pub(super) fn claude_native_absence_confirmed(session: &SessionInfo) -> Result<bool> {
    let claude_dirs = resolve_claude_dirs()?;
    let Some(path) = session.source_file_path.as_deref().map(Path::new) else {
        return Ok(false);
    };
    if claude_dirs.is_empty()
        || !claude_dirs.iter().any(|claude_dir| {
            claude_indexed_path_has_trusted_shape(path, &session.source_id, claude_dir)
        })
    {
        return Ok(false);
    }
    Ok(claude_session_roots_under(&session.source_id, Some(path), &claude_dirs)?.is_empty())
}

fn push_claude_artifact_dir_entries(
    artifact_dir: &Path,
    projects_dir: &Path,
    roots: &mut Vec<PathBuf>,
) -> Result<()> {
    match fs::symlink_metadata(artifact_dir) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
            if !canonical_path_is_within(artifact_dir, projects_dir) {
                bail!("unsafe Claude session artifact directory: {}", artifact_dir.display());
            }
            for entry in fs::read_dir(artifact_dir)? {
                let entry = entry?;
                if entry.file_name().to_str() == Some("subagents") {
                    continue;
                }
                let child_path = entry.path();
                let child_meta = fs::symlink_metadata(&child_path)?;
                if child_meta.file_type().is_symlink() {
                    bail!("unsafe Claude artifact symlink: {}", child_path.display());
                }
                if !canonical_path_is_within(&child_path, projects_dir) {
                    bail!("unsafe Claude artifact path: {}", child_path.display());
                }
                roots.push(child_path);
            }
        }
        Ok(_) => {
            bail!("unsafe Claude session artifact directory: {}", artifact_dir.display());
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error)
                .with_context(|| format!("failed to inspect {}", artifact_dir.display()));
        }
    }
    Ok(())
}

pub fn claude_session_roots_under(
    source_id: &str,
    indexed_path: Option<&Path>,
    claude_dirs: &[PathBuf],
) -> Result<Vec<PathBuf>> {
    if !claude_source_id_is_safe(source_id) {
        return Ok(Vec::new());
    }
    let mut roots = Vec::new();
    for claude_dir in claude_dirs {
        let dir_meta = match fs::symlink_metadata(claude_dir) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("failed to inspect {}", claude_dir.display()));
            }
        };
        if !dir_meta.is_dir() || dir_meta.file_type().is_symlink() {
            bail!("Claude session root is not a trusted directory: {}", claude_dir.display());
        }

        if let Some(path) = indexed_path {
            if claude_indexed_path_is_allowed(path, source_id, claude_dir) {
                roots.push(path.to_path_buf());
                push_claude_transcript_sidecars(path, source_id, claude_dir, &mut roots)?;
            } else if claude_indexed_path_has_trusted_shape(path, source_id, claude_dir) {
                push_claude_transcript_sidecars(path, source_id, claude_dir, &mut roots)?;
            }
        }

        for base in [claude_dir.join("projects"), claude_dir.join("transcripts")] {
            let base_meta = match fs::symlink_metadata(&base) {
                Ok(meta) => meta,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("failed to inspect {}", base.display()));
                }
            };
            if !base_meta.is_dir() || base_meta.file_type().is_symlink() {
                bail!("Claude transcript root is not a trusted directory: {}", base.display());
            }
            let is_projects = base.file_name().and_then(|name| name.to_str()) == Some("projects");
            for entry in WalkDir::new(&base).follow_links(false) {
                let entry = entry.with_context(|| {
                    format!("failed to scan Claude transcript root {}", base.display())
                })?;
                let path = entry.path();
                if entry.file_type().is_file()
                    && path.extension().and_then(|ext| ext.to_str()) == Some("jsonl")
                    && path.file_stem().and_then(|stem| stem.to_str()) == Some(source_id)
                {
                    if !canonical_path_is_within(path, &base) {
                        bail!("unsafe Claude transcript path: {}", path.display());
                    }
                    roots.push(path.to_path_buf());
                    push_claude_transcript_sidecars(path, source_id, claude_dir, &mut roots)?;
                } else if is_projects
                    && entry.depth() == 2
                    && entry.file_type().is_dir()
                    && uuid::Uuid::try_parse(source_id).is_ok()
                    && entry.file_name().to_str() == Some(source_id)
                {
                    push_claude_artifact_dir_entries(path, &base, &mut roots)?;
                }
            }
        }

        let live_meta = claude_dir.join("sessions").join(format!("{source_id}.json"));
        match fs::symlink_metadata(&live_meta) {
            Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {
                if !canonical_path_is_within(&live_meta, claude_dir) {
                    bail!("unsafe Claude session metadata path: {}", live_meta.display());
                }
                roots.push(live_meta);
            }
            Ok(_) => bail!("unsafe Claude session metadata path: {}", live_meta.display()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("failed to inspect {}", live_meta.display()));
            }
        }

        let jobs_dir = claude_dir.join("jobs");
        let entries = match fs::read_dir(&jobs_dir) {
            Ok(entries) => Some(entries),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("failed to scan {}", jobs_dir.display()));
            }
        };
        if let Some(entries) = entries {
            for entry in entries {
                let entry =
                    entry.with_context(|| format!("failed to scan {}", jobs_dir.display()))?;
                let file_type = entry
                    .file_type()
                    .with_context(|| format!("failed to inspect {}", entry.path().display()))?;
                if !file_type.is_dir() || file_type.is_symlink() {
                    continue;
                }
                let job_dir = entry.path();
                let state_path = job_dir.join("state.json");
                let state = match fs::read_to_string(&state_path) {
                    Ok(state) => state,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => {
                        return Err(error)
                            .with_context(|| format!("failed to read {}", state_path.display()));
                    }
                };
                let Ok(value) = serde_json::from_str::<serde_json::Value>(&state) else {
                    continue;
                };
                if value.get("sessionId").and_then(|value| value.as_str()) == Some(source_id) {
                    if !canonical_path_is_within(&job_dir, &jobs_dir) {
                        bail!("unsafe Claude job directory: {}", job_dir.display());
                    }
                    roots.push(job_dir);
                }
            }
        }
    }
    normalize_roots(roots)
}

fn push_claude_transcript_sidecars(
    transcript_path: &Path,
    source_id: &str,
    claude_dir: &Path,
    roots: &mut Vec<PathBuf>,
) -> Result<()> {
    let projects_dir = claude_dir.join("projects");
    if !transcript_path.starts_with(&projects_dir) {
        return Ok(());
    }
    let is_subagent = transcript_path.components().any(|c| c.as_os_str() == "subagents");
    if !is_subagent && uuid::Uuid::try_parse(source_id).is_ok() {
        let artifact_dir = transcript_path.with_extension("");
        push_claude_artifact_dir_entries(&artifact_dir, &projects_dir, roots)?;
    } else if is_subagent {
        let meta_path = transcript_path.with_extension("meta.json");
        match fs::symlink_metadata(&meta_path) {
            Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {
                if !canonical_path_is_within(&meta_path, &projects_dir) {
                    bail!("unsafe Claude subagent metadata path: {}", meta_path.display());
                }
                roots.push(meta_path);
            }
            Ok(_) => bail!("unsafe Claude subagent metadata path: {}", meta_path.display()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("failed to inspect {}", meta_path.display()));
            }
        }
    }
    Ok(())
}

fn claude_source_id_is_safe(source_id: &str) -> bool {
    if source_id.is_empty() || source_id == "memory" {
        return false;
    }
    let mut components = Path::new(source_id).components();
    matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

fn claude_indexed_path_has_trusted_shape(path: &Path, source_id: &str, claude_dir: &Path) -> bool {
    if !claude_source_id_is_safe(source_id) {
        return false;
    }
    if !fs::symlink_metadata(claude_dir)
        .is_ok_and(|meta| meta.is_dir() && !meta.file_type().is_symlink())
    {
        return false;
    }
    if path.file_name().and_then(|name| name.to_str())
        != Some(format!("{source_id}.jsonl").as_str())
    {
        return false;
    }
    for (base, min_parts) in
        [(claude_dir.join("projects"), 2usize), (claude_dir.join("transcripts"), 1usize)]
    {
        if let Ok(relative) = path.strip_prefix(&base) {
            let parts = relative.components().collect::<Vec<_>>();
            if parts.len() >= min_parts
                && parts.iter().all(|part| matches!(part, Component::Normal(_)))
            {
                return true;
            }
        }
    }
    false
}

fn claude_indexed_path_is_allowed(path: &Path, source_id: &str, claude_dir: &Path) -> bool {
    if !claude_indexed_path_has_trusted_shape(path, source_id, claude_dir) {
        return false;
    }
    [claude_dir.join("projects"), claude_dir.join("transcripts")]
        .iter()
        .any(|base| canonical_path_is_within(path, base))
}
