use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use walkdir::WalkDir;

use crate::fs_ops::{canonical_path_is_within, expand_user_path, normalize_roots};
use crate::recall_cli::SessionInfo;

fn is_single_normal_component(value: &str) -> bool {
    if value.is_empty() {
        return false;
    }
    let mut comps = Path::new(value).components();
    matches!(comps.next(), Some(Component::Normal(_))) && comps.next().is_none()
}

pub fn resolve_vscode_task_dirs(source: &str) -> Vec<PathBuf> {
    let Some(config_dir) = dirs::config_dir() else {
        return Vec::new();
    };
    let ext_id = match source {
        "cline" => "saoudrizwan.claude-dev",
        "roo" => "rooveterinaryinc.roo-cline",
        _ => return Vec::new(),
    };
    let hosts = [
        "Code",
        "Code - Insiders",
        "Cursor",
        "VSCodium",
        "VSCodium - Insiders",
        "Windsurf",
        "Code - OSS",
    ];
    hosts
        .into_iter()
        .map(|host| {
            config_dir.join(host).join("User").join("globalStorage").join(ext_id).join("tasks")
        })
        .filter(|dir| dir.is_dir())
        .collect()
}

pub fn resolve_cline_cli_session_dirs() -> Vec<PathBuf> {
    let home = dirs::home_dir();
    let mut dirs = Vec::new();
    let mut seen = HashSet::new();
    let mut push_dir = |dir: PathBuf| {
        if dir.is_dir() && seen.insert(dir.clone()) {
            dirs.push(dir);
        }
    };
    if let Ok(raw) = std::env::var("CLINE_DATA_DIR") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            push_dir(expand_user_path(trimmed, home.as_deref()).join("sessions"));
        }
    }
    if let Ok(raw) = std::env::var("CLINE_DIR") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            push_dir(expand_user_path(trimmed, home.as_deref()).join("data").join("sessions"));
        }
    }
    if let Some(home) = home {
        push_dir(home.join(".cline").join("data").join("sessions"));
    }
    dirs
}

pub(super) fn cline_roo_session_roots(session: &SessionInfo) -> Result<Vec<PathBuf>> {
    let vscode_dirs = resolve_vscode_task_dirs(&session.source);
    let cli_dirs =
        if session.source == "cline" { resolve_cline_cli_session_dirs() } else { Vec::new() };
    cline_roo_roots_under(&session.source, &session.source_id, &vscode_dirs, &cli_dirs)
}

pub fn cline_roo_roots_under(
    source: &str,
    source_id: &str,
    vscode_task_dirs: &[PathBuf],
    cli_session_dirs: &[PathBuf],
) -> Result<Vec<PathBuf>> {
    if !is_single_normal_component(source_id) {
        return Ok(Vec::new());
    }
    let mut matches = Vec::new();
    for tasks_dir in vscode_task_dirs {
        if !tasks_dir.is_dir() {
            continue;
        }
        let candidate = tasks_dir.join(source_id);
        let Ok(meta) = fs::symlink_metadata(&candidate) else {
            continue;
        };
        if !meta.is_dir() || meta.file_type().is_symlink() {
            continue;
        }
        if !canonical_path_is_within(&candidate, tasks_dir) {
            bail!("unsafe {source} session path: {}", candidate.display());
        }
        let has_plugin_marker =
            ["ui_messages.json", "api_conversation_history.json"].iter().any(|name| {
                fs::symlink_metadata(candidate.join(name))
                    .is_ok_and(|m| m.is_file() && !m.file_type().is_symlink())
            });
        if has_plugin_marker {
            matches.push(candidate);
        }
    }

    if source == "cline" {
        for sessions_dir in cli_session_dirs {
            if !sessions_dir.is_dir() {
                continue;
            }
            let candidate = sessions_dir.join(source_id);
            let Ok(meta) = fs::symlink_metadata(&candidate) else {
                continue;
            };
            if !meta.is_dir() || meta.file_type().is_symlink() {
                continue;
            }
            if !canonical_path_is_within(&candidate, sessions_dir) {
                bail!("unsafe cline CLI session path: {}", candidate.display());
            }
            let cli_marker = candidate.join(format!("{source_id}.messages.json"));
            let has_cli_marker = fs::symlink_metadata(&cli_marker)
                .is_ok_and(|m| m.is_file() && !m.file_type().is_symlink());
            if has_cli_marker {
                matches.push(candidate);
            }
        }
    }

    let matches = normalize_roots(matches)?;
    if matches.len() > 1 {
        bail!(
            "multiple {source} session directories matched source id {source_id}; refusing ambiguous native deletion"
        );
    }
    Ok(matches)
}

pub fn resolve_kimi_session_dirs() -> Vec<PathBuf> {
    let home = dirs::home_dir();
    if let Ok(raw) = std::env::var("KIMI_CODE_HOME") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let dir = expand_user_path(trimmed, home.as_deref()).join("sessions");
            return if dir.is_dir() { vec![dir] } else { Vec::new() };
        }
    }
    let Some(home) = home else {
        return Vec::new();
    };
    [home.join(".kimi-code").join("sessions"), home.join(".kimi").join("sessions")]
        .into_iter()
        .filter(|dir| dir.is_dir())
        .collect()
}

pub(super) fn kimi_session_roots(session: &SessionInfo) -> Result<Vec<PathBuf>> {
    let dirs = resolve_kimi_session_dirs();
    kimi_session_roots_under(&session.source_id, &dirs)
}

pub fn kimi_session_roots_under(source_id: &str, session_dirs: &[PathBuf]) -> Result<Vec<PathBuf>> {
    if source_id.is_empty() {
        return Ok(Vec::new());
    }
    let mut matches = Vec::new();
    for session_dir in session_dirs {
        if !session_dir.is_dir() {
            continue;
        }
        for entry in WalkDir::new(session_dir).min_depth(1).max_depth(3).follow_links(false) {
            let entry = entry.with_context(|| {
                format!("failed to scan Kimi session root {}", session_dir.display())
            })?;
            if !entry.file_type().is_dir() {
                continue;
            }
            let Some(dir_name) = entry.file_name().to_str() else {
                continue;
            };
            if !dir_name.starts_with("session_") {
                continue;
            }
            let candidate = entry.path();
            let wire = candidate.join("agents").join("main").join("wire.jsonl");
            if !fs::symlink_metadata(&wire)
                .is_ok_and(|m| m.is_file() && !m.file_type().is_symlink())
            {
                continue;
            }
            if !canonical_path_is_within(candidate, session_dir) {
                bail!("unsafe Kimi session directory: {}", candidate.display());
            }
            let state_id = fs::read_to_string(candidate.join("state.json"))
                .ok()
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
                .and_then(|val| val.get("id").and_then(|id| id.as_str()).map(str::to_string));
            let resolved_id = state_id.as_deref().unwrap_or(dir_name);
            if resolved_id == source_id {
                matches.push(candidate.to_path_buf());
            }
        }
    }
    let matches = normalize_roots(matches)?;
    if matches.len() > 1 {
        bail!(
            "multiple Kimi session directories matched source id {source_id}; refusing ambiguous native deletion"
        );
    }
    Ok(matches)
}

pub fn resolve_deepseek_session_dirs() -> Vec<PathBuf> {
    let home = dirs::home_dir();
    if let Ok(raw) = std::env::var("DSH_HOME") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let dir = expand_user_path(trimmed, home.as_deref()).join("sessions");
            return if dir.is_dir() { vec![dir] } else { Vec::new() };
        }
    }
    let Some(home) = home else {
        return Vec::new();
    };
    let dir = home.join(".dsh").join("sessions");
    if dir.is_dir() { vec![dir] } else { Vec::new() }
}

pub fn decode_deepseek_id(encoded: &str) -> Option<String> {
    let bytes = encoded.as_bytes();
    let mut units: Vec<u16> = Vec::with_capacity(encoded.len());
    let mut idx = 0usize;
    while idx < bytes.len() {
        if bytes[idx] == b'~' && idx + 5 <= bytes.len() {
            let hex = std::str::from_utf8(&bytes[idx + 1..idx + 5]).ok()?;
            if let Ok(unit) = u16::from_str_radix(hex, 16) {
                units.push(unit);
                idx += 5;
                continue;
            }
        }
        let ch = encoded[idx..].chars().next()?;
        let mut buf = [0u16; 2];
        units.extend_from_slice(ch.encode_utf16(&mut buf));
        idx += ch.len_utf8();
    }
    String::from_utf16(&units).ok()
}

pub(super) fn deepseek_session_roots(session: &SessionInfo) -> Result<Vec<PathBuf>> {
    let dirs = resolve_deepseek_session_dirs();
    deepseek_session_roots_under(&session.source_id, &dirs)
}

fn deepseek_file_matches_header(path: &Path, source_id: &str) -> Result<bool> {
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    if file_name == "session.jsonl" {
        let file = fs::File::open(path)?;
        let Some(first) = BufReader::new(file).lines().next().transpose()? else {
            return Ok(false);
        };
        let Ok(val) =
            serde_json::from_str::<serde_json::Value>(first.trim_start_matches('\u{feff}'))
        else {
            return Ok(false);
        };
        return Ok(val.get("type").and_then(|v| v.as_str()) == Some("session")
            && val.get("version").and_then(|v| v.as_u64()) == Some(0)
            && val.get("id").and_then(|v| v.as_str()) == Some(source_id));
    }
    if file_name == "session.jsonl.zstd" {
        let mut file = fs::File::open(path)?;
        let mut magic = [0u8; 4];
        if file.read_exact(&mut magic).is_err() {
            return Ok(false);
        }
        return Ok(magic == [0x28, 0xB5, 0x2F, 0xFD]);
    }
    Ok(false)
}

pub fn deepseek_session_roots_under(
    source_id: &str,
    session_dirs: &[PathBuf],
) -> Result<Vec<PathBuf>> {
    if source_id.is_empty() {
        return Ok(Vec::new());
    }
    let mut matches = Vec::new();
    for session_dir in session_dirs {
        if !session_dir.is_dir() {
            continue;
        }
        for entry in WalkDir::new(session_dir).min_depth(3).max_depth(3).follow_links(false) {
            let entry = entry.with_context(|| {
                format!("failed to scan DeepSeek session root {}", session_dir.display())
            })?;
            if !entry.file_type().is_file() {
                continue;
            }
            let file_name = entry.file_name().to_str().unwrap_or_default();
            if file_name != "session.jsonl" && file_name != "session.jsonl.zstd" {
                continue;
            }
            let path = entry.path();
            let Some(encoded_dir) =
                path.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str())
            else {
                continue;
            };
            if decode_deepseek_id(encoded_dir).as_deref() != Some(source_id) {
                continue;
            }
            if !canonical_path_is_within(path, session_dir) {
                bail!("unsafe DeepSeek session path: {}", path.display());
            }
            if deepseek_file_matches_header(path, source_id)? {
                matches.push(path.to_path_buf());
            }
        }
    }
    let matches = normalize_roots(matches)?;
    if matches.len() > 1 {
        bail!(
            "multiple DeepSeek session files matched source id {source_id}; refusing ambiguous native deletion"
        );
    }
    Ok(matches)
}
