use std::collections::HashSet;
use std::fs;
use std::io::{self, BufRead, BufReader};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use walkdir::WalkDir;

use crate::fs_ops::{canonical_path_is_within, expand_user_path, normalize_roots};
use crate::recall_cli::SessionInfo;

pub fn resolve_pi_session_dirs() -> Result<Vec<PathBuf>> {
    let Some(home) = dirs::home_dir() else {
        return Ok(Vec::new());
    };
    let mut session_dirs = Vec::new();
    let mut seen = HashSet::new();

    if let Ok(raw) = std::env::var("PI_CODING_AGENT_SESSION_DIR") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let dir = expand_user_path(trimmed, Some(&home));
            if dir.is_dir() && seen.insert(dir.clone()) {
                session_dirs.push(dir);
            }
            return Ok(session_dirs);
        }
    }

    let agent_dir = std::env::var("PI_CODING_AGENT_DIR")
        .ok()
        .filter(|path| !path.trim().is_empty())
        .map(|path| expand_user_path(path.trim(), Some(&home)))
        .unwrap_or_else(|| home.join(".pi").join("agent"));
    let sessions = agent_dir.join("sessions");
    if sessions.is_dir() && seen.insert(sessions.clone()) {
        session_dirs.push(sessions);
    }
    Ok(session_dirs)
}

pub(super) fn pi_session_roots(session: &SessionInfo) -> Result<Vec<PathBuf>> {
    let session_dirs = resolve_pi_session_dirs()?;
    pi_session_roots_under(
        session.source_file_path.as_deref().map(Path::new),
        &session.source_id,
        &session_dirs,
    )
}

pub(super) fn pi_native_absence_confirmed(session: &SessionInfo) -> Result<bool> {
    let session_dirs = resolve_pi_session_dirs()?;
    let Some(indexed_path) = session.source_file_path.as_deref().map(Path::new) else {
        return Ok(false);
    };
    if session_dirs.is_empty() || !session_dirs.iter().any(|root| indexed_path.starts_with(root)) {
        return Ok(false);
    }
    Ok(pi_session_roots_under(Some(indexed_path), &session.source_id, &session_dirs)?.is_empty())
}

pub fn pi_session_roots_under(
    indexed_path: Option<&Path>,
    source_id: &str,
    session_dirs: &[PathBuf],
) -> Result<Vec<PathBuf>> {
    if let Some(path) = indexed_path
        && session_dirs.iter().any(|root| canonical_path_is_within(path, root))
        && let Some(file) = pi_session_file_checked(path, source_id)?
    {
        return Ok(vec![file]);
    }
    let mut matches = Vec::new();
    for session_dir in session_dirs {
        if !session_dir.exists() {
            continue;
        }
        for entry in WalkDir::new(session_dir).follow_links(false) {
            let entry = entry.with_context(|| {
                format!("failed to scan Pi session root {}", session_dir.display())
            })?;
            let path = entry.path();
            if !path.is_file() || path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
                continue;
            }
            if let Some(file) = pi_session_file_checked(path, source_id)? {
                matches.push(file);
            }
        }
    }
    let matches = normalize_roots(matches)?;
    if matches.len() > 1 {
        bail!(
            "multiple Pi session files matched source id {source_id}; refusing ambiguous native deletion"
        );
    }
    Ok(matches)
}

fn pi_session_file_checked(path: &Path, source_id: &str) -> Result<Option<PathBuf>> {
    if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") || !path.is_file() {
        return Ok(None);
    }
    let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
        return Ok(None);
    };
    let filename_id = stem
        .rsplit_once('_')
        .map(|(_, tail)| tail)
        .filter(|tail| uuid::Uuid::try_parse(tail).is_ok())
        .unwrap_or(stem);

    let file = fs::File::open(path)
        .with_context(|| format!("failed to read Pi session candidate {}", path.display()))?;
    for line in BufReader::new(file).lines().take(256) {
        let line = line
            .with_context(|| format!("failed to read Pi session candidate {}", path.display()))?;
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        if value.get("type").and_then(|value| value.as_str()) != Some("session") {
            continue;
        }
        return Ok((value.get("id").and_then(|value| value.as_str()) == Some(source_id))
            .then(|| path.to_path_buf()));
    }
    Ok((filename_id == source_id).then(|| path.to_path_buf()))
}

pub fn resolve_omp_session_dirs() -> Vec<PathBuf> {
    let home = dirs::home_dir();
    let mut dirs = Vec::new();
    let mut seen = HashSet::new();
    let mut push_dir = |dir: PathBuf| {
        if dir.is_dir() && seen.insert(dir.clone()) {
            dirs.push(dir);
        }
    };

    if let Ok(raw) = std::env::var("PI_CODING_AGENT_SESSION_DIR") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            push_dir(expand_user_path(trimmed, home.as_deref()));
        }
    }

    if let Some(home) = home.as_deref() {
        let omp_dir = home.join(".omp");
        push_dir(omp_dir.join("agent").join("sessions"));
        let profiles_dir = omp_dir.join("profiles");
        if let Ok(entries) = fs::read_dir(&profiles_dir) {
            for entry in entries.flatten() {
                if entry.file_type().is_ok_and(|ft| ft.is_dir() && !ft.is_symlink()) {
                    push_dir(entry.path().join("agent").join("sessions"));
                }
            }
        }
    }

    let xdg_data = std::env::var("XDG_DATA_HOME")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(|v| expand_user_path(v.trim(), home.as_deref()))
        .or_else(|| home.as_deref().map(|h| h.join(".local").join("share")));
    if let Some(xdg) = xdg_data {
        let xdg_omp = xdg.join("omp");
        push_dir(xdg_omp.join("sessions"));
        let xdg_profiles = xdg_omp.join("profiles");
        if let Ok(entries) = fs::read_dir(&xdg_profiles) {
            for entry in entries.flatten() {
                if entry.file_type().is_ok_and(|ft| ft.is_dir() && !ft.is_symlink()) {
                    push_dir(entry.path().join("sessions"));
                }
            }
        }
    }

    dirs
}

pub(super) fn omp_session_roots(session: &SessionInfo) -> Result<Vec<PathBuf>> {
    let session_dirs = resolve_omp_session_dirs();
    omp_session_roots_under(
        session.source_file_path.as_deref().map(Path::new),
        &session.source_id,
        &session_dirs,
    )
}

pub fn omp_session_roots_under(
    indexed_path: Option<&Path>,
    source_id: &str,
    session_dirs: &[PathBuf],
) -> Result<Vec<PathBuf>> {
    if let Some(path) = indexed_path
        && let Some(root) = session_dirs.iter().find(|root| canonical_path_is_within(path, root))
        && let Some(file) = pi_session_file_checked(path, source_id)?
    {
        return Ok(collect_omp_with_artifact(file, root));
    }
    let mut matches: Vec<(PathBuf, PathBuf)> = Vec::new();
    for session_dir in session_dirs {
        if !session_dir.is_dir() {
            continue;
        }
        for entry in WalkDir::new(session_dir).follow_links(false) {
            let entry = entry.with_context(|| {
                format!("failed to scan OMP session root {}", session_dir.display())
            })?;
            let path = entry.path();
            if !path.is_file() || path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
                continue;
            }
            if let Some(file) = pi_session_file_checked(path, source_id)? {
                matches.push((file, session_dir.clone()));
            }
        }
    }
    let unique_files = normalize_roots(matches.iter().map(|(f, _)| f.clone()).collect())?;
    if unique_files.len() > 1 {
        bail!(
            "multiple OMP session files matched source id {source_id}; refusing ambiguous native deletion"
        );
    }
    if let Some(file) = unique_files.into_iter().next() {
        let root = matches
            .into_iter()
            .find(|(f, _)| f == &file)
            .map(|(_, r)| r)
            .unwrap_or_else(|| file.parent().unwrap_or(Path::new(".")).to_path_buf());
        return Ok(collect_omp_with_artifact(file, &root));
    }
    Ok(Vec::new())
}

fn collect_omp_with_artifact(file: PathBuf, session_root: &Path) -> Vec<PathBuf> {
    let mut roots = vec![file.clone()];
    let artifact_dir = file.with_extension("");
    if artifact_dir.is_dir() && canonical_path_is_within(&artifact_dir, session_root) {
        roots.push(artifact_dir);
    }
    roots
}

pub(super) fn omp_native_absence_confirmed(session: &SessionInfo) -> Result<bool> {
    let session_dirs = resolve_omp_session_dirs();
    if session_dirs.is_empty() {
        return Ok(false);
    }
    let Some(indexed_path) = session.source_file_path.as_deref().map(Path::new) else {
        return Ok(false);
    };
    if !session_dirs.iter().any(|root| indexed_path.starts_with(root)) {
        return Ok(false);
    }
    Ok(omp_session_roots_under(Some(indexed_path), &session.source_id, &session_dirs)?.is_empty())
}

pub fn resolve_droid_sessions_dir() -> Option<PathBuf> {
    let home = dirs::home_dir();
    if let Ok(raw) = std::env::var("DROID_SESSIONS_DIR") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let dir = expand_user_path(trimmed, home.as_deref());
            return dir.exists().then_some(dir);
        }
    }
    let home = home?;
    let dir = home.join(".factory").join("sessions");
    dir.exists().then_some(dir)
}

pub(super) fn droid_session_roots(session: &SessionInfo) -> Result<Vec<PathBuf>> {
    let Some(root) = resolve_droid_sessions_dir() else {
        return Ok(Vec::new());
    };
    droid_session_roots_under(&session.source_id, &root)
}

pub fn droid_session_roots_under(source_id: &str, root: &Path) -> Result<Vec<PathBuf>> {
    if uuid::Uuid::try_parse(source_id).is_err() {
        bail!("Droid session ID is not a UUID: {source_id}");
    }
    let root_meta = match fs::symlink_metadata(root) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).context("failed to inspect Droid session root"),
    };
    if !root_meta.is_dir() || root_meta.file_type().is_symlink() {
        bail!("Droid session root is not a trusted directory: {}", root.display());
    }
    let mut transcripts = Vec::new();
    let name = format!("{source_id}.jsonl");
    for entry in WalkDir::new(root).min_depth(1).max_depth(3).follow_links(false) {
        let entry = entry
            .with_context(|| format!("failed to scan Droid sessions in {}", root.display()))?;
        if entry.file_name().to_str() != Some(name.as_str()) {
            continue;
        }
        let path = entry.path();
        if !entry.file_type().is_file() || !canonical_path_is_within(path, root) {
            bail!("unsafe Droid transcript path: {}", path.display());
        }
        let file = fs::File::open(path)
            .with_context(|| format!("failed to inspect Droid transcript {}", path.display()))?;
        let first = BufReader::new(file)
            .lines()
            .next()
            .transpose()?
            .ok_or_else(|| anyhow::anyhow!("Droid transcript is empty: {}", path.display()))?;
        let header: serde_json::Value = serde_json::from_str(first.trim_start_matches('\u{feff}'))
            .with_context(|| format!("invalid Droid session header: {}", path.display()))?;
        if header.get("type").and_then(|value| value.as_str()) != Some("session_start")
            || header.get("id").and_then(|value| value.as_str()) != Some(source_id)
        {
            bail!("Droid session header does not match {source_id}: {}", path.display());
        }
        transcripts.push(path.to_path_buf());
    }
    if transcripts.len() > 1 {
        bail!(
            "multiple Droid transcripts matched session {source_id}; refusing ambiguous native deletion"
        );
    }
    let Some(transcript) = transcripts.pop() else {
        return Ok(Vec::new());
    };
    let mut roots = vec![transcript.clone()];
    if let Some(parent) = transcript.parent() {
        for suffix in ["settings.json", "settings.json.bak"] {
            let sidecar = parent.join(format!("{source_id}.{suffix}"));
            match fs::symlink_metadata(&sidecar) {
                Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {
                    if !canonical_path_is_within(&sidecar, root) {
                        bail!(
                            "Droid settings file escapes trusted session root: {}",
                            sidecar.display()
                        );
                    }
                    roots.push(sidecar);
                }
                Ok(_) => bail!("unsafe Droid settings path: {}", sidecar.display()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error).context("failed to inspect Droid settings file"),
            }
        }
    }
    normalize_roots(roots)
}

pub(super) fn droid_native_absence_confirmed(session: &SessionInfo) -> Result<bool> {
    let Some(root) = resolve_droid_sessions_dir() else {
        return Ok(false);
    };
    if uuid::Uuid::try_parse(&session.source_id).is_err() {
        return Ok(false);
    }
    let Some(path) = session.source_file_path.as_deref().map(Path::new) else {
        return Ok(false);
    };
    if path.file_name().and_then(|name| name.to_str())
        != Some(format!("{}.jsonl", session.source_id).as_str())
    {
        return Ok(false);
    }
    let Ok(relative) = path.strip_prefix(&root) else {
        return Ok(false);
    };
    let parts = relative.components().collect::<Vec<_>>();
    if parts.is_empty()
        || parts.len() > 3
        || !parts.iter().all(|part| matches!(part, Component::Normal(_)))
    {
        return Ok(false);
    }
    if !droid_session_roots_under(&session.source_id, &root)?.is_empty() {
        return Ok(false);
    }
    for entry in WalkDir::new(&root).min_depth(1).max_depth(3).follow_links(false) {
        let entry = entry
            .with_context(|| format!("failed to scan Droid sessions in {}", root.display()))?;
        let file_name = entry.file_name().to_string_lossy();
        if file_name == format!("{}.settings.json", session.source_id)
            || file_name == format!("{}.settings.json.bak", session.source_id)
        {
            return Ok(false);
        }
    }
    Ok(true)
}
