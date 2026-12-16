use std::fs;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use walkdir::WalkDir;

use crate::fs_ops::{canonical_path_is_within, expand_user_path, normalize_roots};
use crate::recall_cli::SessionInfo;

pub fn resolve_gemini_roots() -> Vec<PathBuf> {
    let home = dirs::home_dir();
    if let Ok(raw) = std::env::var("GEMINI_HOME") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let dir = expand_user_path(trimmed, home.as_deref());
            return if dir.is_dir() { vec![dir] } else { Vec::new() };
        }
    }
    if let Ok(raw) = std::env::var("GEMINI_CLI_HOME") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let dir = expand_user_path(trimmed, home.as_deref()).join(".gemini").join("tmp");
            return if dir.is_dir() { vec![dir] } else { Vec::new() };
        }
    }
    let Some(home) = home else {
        return Vec::new();
    };
    let dir = home.join(".gemini").join("tmp");
    if dir.is_dir() { vec![dir] } else { Vec::new() }
}

pub(super) fn gemini_session_roots(session: &SessionInfo) -> Result<Vec<PathBuf>> {
    let roots = resolve_gemini_roots();
    gemini_session_roots_under(&session.source_id, &roots)
}

fn extract_gemini_session_id(path: &Path) -> Result<Option<String>> {
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("json") => {
            let content = fs::read_to_string(path)?;
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&content) else {
                return Ok(None);
            };
            Ok(value.get("sessionId").and_then(|v| v.as_str()).map(str::to_string))
        }
        Some("jsonl") => {
            let file = fs::File::open(path)?;
            let mut session_id: Option<String> = None;
            for line in BufReader::new(file).lines() {
                let line = line?;
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                    continue;
                };
                if let Some(sid) = value.get("sessionId").and_then(|v| v.as_str()) {
                    session_id = Some(sid.to_string());
                }
                if let Some(set_obj) = value.get("$set").and_then(|v| v.as_object())
                    && let Some(sid) = set_obj.get("sessionId").and_then(|v| v.as_str())
                {
                    session_id = Some(sid.to_string());
                }
            }
            Ok(session_id)
        }
        _ => Ok(None),
    }
}

pub fn gemini_session_roots_under(source_id: &str, roots: &[PathBuf]) -> Result<Vec<PathBuf>> {
    if source_id.is_empty() {
        return Ok(Vec::new());
    }
    let mut matches = Vec::new();
    for root in roots {
        if !root.is_dir() {
            continue;
        }
        for entry in WalkDir::new(root).follow_links(false) {
            let entry =
                entry.with_context(|| format!("failed to scan Gemini root {}", root.display()))?;
            let path = entry.path();
            if !entry.file_type().is_file() {
                continue;
            }
            let ext = path.extension().and_then(|e| e.to_str());
            if !matches!(ext, Some("json" | "jsonl")) {
                continue;
            }
            let parent_is_chats =
                path.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()) == Some("chats");
            if !parent_is_chats {
                continue;
            }
            if !canonical_path_is_within(path, root) {
                bail!("unsafe Gemini session path: {}", path.display());
            }
            let matched = match extract_gemini_session_id(path)? {
                Some(sid) => sid == source_id,
                None => path.file_stem().and_then(|s| s.to_str()) == Some(source_id),
            };
            if matched {
                matches.push(path.to_path_buf());
            }
        }
    }
    let matches = normalize_roots(matches)?;
    if matches.len() > 1 {
        bail!(
            "multiple Gemini session files matched source id {source_id}; refusing ambiguous native deletion"
        );
    }
    Ok(matches)
}

pub fn resolve_antigravity_dirs(source: &str) -> Vec<PathBuf> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    let gemini = home.join(".gemini");
    match source {
        "antigravity" => {
            let dir = gemini.join("antigravity");
            if dir.is_dir() { vec![dir] } else { Vec::new() }
        }
        "antigravity-cli" => [gemini.join("antigravity-cli"), gemini.join("antigravity-acp")]
            .into_iter()
            .filter(|dir| dir.is_dir())
            .collect(),
        _ => Vec::new(),
    }
}

pub(super) fn antigravity_session_roots(session: &SessionInfo) -> Result<Vec<PathBuf>> {
    let dirs = resolve_antigravity_dirs(&session.source);
    antigravity_session_roots_under(&session.source, &session.source_id, &dirs)
}

pub fn antigravity_session_roots_under(
    source: &str,
    source_id: &str,
    base_dirs: &[PathBuf],
) -> Result<Vec<PathBuf>> {
    if uuid::Uuid::try_parse(source_id).is_err() {
        return Ok(Vec::new());
    }
    let mut matched_dirs = 0usize;
    let mut roots = Vec::new();
    for base_dir in base_dirs {
        let meta = match fs::symlink_metadata(base_dir) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if !meta.is_dir() || meta.file_type().is_symlink() {
            continue;
        }
        let mut dir_hits = Vec::new();
        let brain = base_dir.join("brain").join(source_id);
        if fs::symlink_metadata(&brain).is_ok() {
            if !canonical_path_is_within(&brain, base_dir) {
                bail!("unsafe Antigravity brain path: {}", brain.display());
            }
            dir_hits.push(brain);
        }
        let conv_dir = base_dir.join("conversations");
        let mut candidates = vec![
            conv_dir.join(format!("{source_id}.db")),
            conv_dir.join(format!("{source_id}.db-wal")),
            conv_dir.join(format!("{source_id}.db-shm")),
            conv_dir.join(format!("{source_id}.meta")),
        ];
        if source == "antigravity" {
            candidates.push(conv_dir.join(format!("{source_id}.pb")));
        }
        for candidate in candidates {
            if fs::symlink_metadata(&candidate).is_ok() {
                if !canonical_path_is_within(&candidate, base_dir) {
                    bail!("unsafe Antigravity conversation path: {}", candidate.display());
                }
                dir_hits.push(candidate);
            }
        }
        if !dir_hits.is_empty() {
            matched_dirs += 1;
            roots.extend(dir_hits);
        }
    }
    if matched_dirs > 1 {
        bail!(
            "multiple Antigravity storage roots matched session {source_id}; refusing ambiguous native deletion"
        );
    }
    normalize_roots(roots)
}
