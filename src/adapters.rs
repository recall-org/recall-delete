use std::collections::HashSet;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use walkdir::WalkDir;

use crate::fs_ops::{canonical_path_is_within, expand_user_path, normalize_roots, remove_path};
use crate::recall_cli::SessionInfo;

#[derive(Debug, Clone)]
pub struct NativeCommand {
    pub program: String,
    pub args: Vec<String>,
}

impl NativeCommand {
    pub fn display(&self) -> String {
        let mut parts = Vec::with_capacity(self.args.len() + 1);
        parts.push(self.program.clone());
        parts.extend(self.args.iter().cloned());
        parts.join(" ")
    }

    pub fn run(&self) -> Result<()> {
        let output = Command::new(&self.program).args(&self.args).output().with_context(|| {
            format!("failed to start native delete command: {}", self.display())
        })?;
        if !output.status.success() {
            let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
            let msg = if !detail.is_empty() { detail } else { stdout };
            bail!(
                "native delete command failed with status {}: {}{}",
                output.status,
                self.display(),
                if msg.is_empty() { String::new() } else { format!(": {msg}") }
            );
        }
        Ok(())
    }
}

#[cfg(target_os = "windows")]
fn wrapped_cli_command(cli: &str, args: Vec<String>) -> NativeCommand {
    let mut wrapped = vec!["/D".to_string(), "/C".to_string(), cli.to_string()];
    wrapped.extend(args);
    NativeCommand { program: "cmd.exe".to_string(), args: wrapped }
}

#[cfg(not(target_os = "windows"))]
fn wrapped_cli_command(cli: &str, args: Vec<String>) -> NativeCommand {
    NativeCommand { program: cli.to_string(), args }
}

pub fn delete_command_for(source: &str, source_id: &str) -> Option<NativeCommand> {
    match source {
        "codex" => Some(wrapped_cli_command(
            "codex",
            vec!["delete".to_string(), "--force".to_string(), source_id.to_string()],
        )),
        "opencode" => Some(wrapped_cli_command(
            "opencode",
            vec!["session".to_string(), "delete".to_string(), source_id.to_string()],
        )),
        _ => None,
    }
}

pub fn backup_opencode_export(source_id: &str, trash_dir: &Path) -> Result<()> {
    let command =
        wrapped_cli_command("opencode", vec!["export".to_string(), source_id.to_string()]);
    let export_path = trash_dir.join("session-export.json");
    let export_file = fs::File::create(&export_path)
        .with_context(|| format!("failed to create {}", export_path.display()))?;
    let output = Command::new(&command.program)
        .args(&command.args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(export_file))
        .stderr(Stdio::piped())
        .output()
        .context("failed to start opencode export for safety backup")?;
    if !output.status.success() {
        let _ = fs::remove_file(&export_path);
        bail!(
            "opencode export failed with status {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    if fs::metadata(&export_path).map(|meta| meta.len()).unwrap_or_default() == 0 {
        let _ = fs::remove_file(&export_path);
        bail!("opencode export returned an empty safety backup");
    }
    let file = fs::File::open(&export_path)
        .with_context(|| format!("failed to reopen {}", export_path.display()))?;
    if let Err(error) = serde_json::from_reader::<_, serde_json::Value>(file) {
        let _ = fs::remove_file(&export_path);
        return Err(error).context("opencode export returned invalid JSON");
    }
    Ok(())
}

pub fn native_roots_for_session(session: &SessionInfo) -> Result<Vec<PathBuf>> {
    let source_path = session.source_file_path.as_deref().map(PathBuf::from);
    let roots = match session.source.as_str() {
        "codex" => codex_session_roots(session)?,
        "pi" => pi_session_roots(session)?,
        "droid" => droid_session_roots(session)?,
        "omp" => omp_session_roots(session)?,
        "claude-code" => claude_session_roots(session)?,
        "gemini-cli" => source_path
            .and_then(|path| gemini_session_file(&path, &session.source_id))
            .into_iter()
            .collect(),
        "antigravity-cli" | "antigravity" => source_path
            .map(|path| antigravity_session_roots(&path, &session.source_id))
            .unwrap_or_default(),
        "cline" | "roo" => source_path
            .and_then(|path| cline_session_root(&path, &session.source_id))
            .into_iter()
            .collect(),
        "deepseek-harness" => source_path
            .and_then(|path| deepseek_session_root(&path, &session.source_id))
            .into_iter()
            .collect(),
        "kimi-code" => source_path
            .and_then(|path| kimi_session_root(&path, &session.source_id))
            .into_iter()
            .collect(),
        "opencode" | "cursor" | "kiro-cli" => Vec::new(),
        _ => Vec::new(),
    };
    normalize_roots(roots)
}

pub fn native_absence_confirmed(session: &SessionInfo) -> Result<bool> {
    match session.source.as_str() {
        "pi" => pi_native_absence_confirmed(session),
        "codex" => codex_native_absence_confirmed(session),
        "claude-code" => claude_native_absence_confirmed(session),
        "droid" => droid_native_absence_confirmed(session),
        "omp" => omp_native_absence_confirmed(session),
        _ => Ok(false),
    }
}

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

pub fn codex_session_roots_under(
    indexed_path: Option<&Path>,
    source_id: &str,
    session_dirs: &[PathBuf],
) -> Result<Vec<PathBuf>> {
    if let Some(path) = indexed_path
        && session_dirs.iter().any(|root| canonical_path_is_within(path, root))
        && let Some(file) = codex_session_file(path, source_id)
    {
        return Ok(vec![file]);
    }
    let mut matches = Vec::new();
    for session_dir in session_dirs {
        for entry in WalkDir::new(session_dir).follow_links(false) {
            let entry = entry.with_context(|| {
                format!("failed to scan Codex session root {}", session_dir.display())
            })?;
            if let Some(file) = codex_session_file(entry.path(), source_id) {
                matches.push(file);
            }
        }
    }
    let matches = normalize_roots(matches)?;
    if matches.len() > 1 {
        bail!(
            "multiple Codex rollout files matched source id {source_id}; refusing ambiguous native deletion"
        );
    }
    Ok(matches)
}

fn codex_session_file(path: &Path, source_id: &str) -> Option<PathBuf> {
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
    let prefix = stem.strip_suffix(source_id)?;
    prefix.ends_with('-').then(|| path.to_path_buf())
}

fn codex_native_absence_confirmed(session: &SessionInfo) -> Result<bool> {
    let session_dirs = resolve_codex_session_dirs()?;
    if uuid::Uuid::try_parse(&session.source_id).is_err() || session_dirs.is_empty() {
        return Ok(false);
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

pub fn backup_codex_session_index(source_id: &str, trash_dir: &Path) -> Result<()> {
    let Some(codex_dir) = resolve_codex_dir()? else {
        return Ok(());
    };
    let path = codex_dir.join("session_index.jsonl");
    if !path.is_file() {
        return Ok(());
    }
    let mut matching = String::new();
    for line in fs::read_to_string(&path)?.lines() {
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

pub fn restore_codex_session_index(trash_dir: &Path) -> Result<()> {
    let backup = trash_dir.join("codex-session-index.jsonl");
    if !backup.is_file() {
        return Ok(());
    }
    let Some(codex_dir) = resolve_codex_dir()? else {
        return Ok(());
    };
    fs::create_dir_all(&codex_dir)?;
    let path = codex_dir.join("session_index.jsonl");
    let mut current = if path.is_file() { fs::read_to_string(&path)? } else { String::new() };
    for line in fs::read_to_string(backup)?.lines() {
        if !current.lines().any(|existing| existing == line) {
            current.push_str(line);
            current.push('\n');
        }
    }
    fs::write(path, current)?;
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
    if !path.is_file() {
        return Ok(());
    }
    let content = fs::read_to_string(&path)?;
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

fn claude_session_roots(session: &SessionInfo) -> Result<Vec<PathBuf>> {
    let claude_dirs = resolve_claude_dirs()?;
    claude_session_roots_under(
        &session.source_id,
        session.source_file_path.as_deref().map(Path::new),
        &claude_dirs,
    )
}

fn claude_native_absence_confirmed(session: &SessionInfo) -> Result<bool> {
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
                    if !canonical_path_is_within(path, &base) {
                        bail!("unsafe Claude session directory: {}", path.display());
                    }
                    roots.push(path.to_path_buf());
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
        match fs::symlink_metadata(&artifact_dir) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
                if !canonical_path_is_within(&artifact_dir, &projects_dir) {
                    bail!("unsafe Claude session artifact directory: {}", artifact_dir.display());
                }
                roots.push(artifact_dir);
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

fn pi_session_roots(session: &SessionInfo) -> Result<Vec<PathBuf>> {
    let session_dirs = resolve_pi_session_dirs()?;
    pi_session_roots_under(
        session.source_file_path.as_deref().map(Path::new),
        &session.source_id,
        &session_dirs,
    )
}

fn pi_native_absence_confirmed(session: &SessionInfo) -> Result<bool> {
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

fn omp_root_dir() -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    let root = home.join(".omp");
    root.is_dir().then_some(root)
}

fn omp_session_roots(session: &SessionInfo) -> Result<Vec<PathBuf>> {
    let Some(omp_root) = omp_root_dir() else {
        return Ok(Vec::new());
    };
    omp_session_roots_under(
        session.source_file_path.as_deref().map(Path::new),
        &session.source_id,
        &omp_root,
    )
}

pub fn omp_session_roots_under(
    indexed_path: Option<&Path>,
    source_id: &str,
    omp_root: &Path,
) -> Result<Vec<PathBuf>> {
    if let Some(path) = indexed_path
        && canonical_path_is_within(path, omp_root)
        && let Some(file) = pi_session_file_checked(path, source_id)?
    {
        return Ok(collect_omp_with_artifact(file, omp_root));
    }
    let sessions_dir = omp_root.join("agent").join("sessions");
    if !sessions_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut matches = Vec::new();
    for entry in WalkDir::new(&sessions_dir).follow_links(false) {
        let entry = entry.with_context(|| {
            format!("failed to scan OMP session root {}", sessions_dir.display())
        })?;
        let path = entry.path();
        if !path.is_file() || path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
            continue;
        }
        if let Some(file) = pi_session_file_checked(path, source_id)? {
            matches.push(file);
        }
    }
    let matches = normalize_roots(matches)?;
    if matches.len() > 1 {
        bail!(
            "multiple OMP session files matched source id {source_id}; refusing ambiguous native deletion"
        );
    }
    Ok(matches
        .into_iter()
        .next()
        .map(|file| collect_omp_with_artifact(file, omp_root))
        .unwrap_or_default())
}

fn collect_omp_with_artifact(file: PathBuf, omp_root: &Path) -> Vec<PathBuf> {
    let mut roots = vec![file.clone()];
    let artifact_dir = file.with_extension("");
    if artifact_dir.is_dir() && canonical_path_is_within(&artifact_dir, omp_root) {
        roots.push(artifact_dir);
    }
    roots
}

fn omp_native_absence_confirmed(session: &SessionInfo) -> Result<bool> {
    let Some(omp_root) = omp_root_dir() else {
        return Ok(false);
    };
    let Some(indexed_path) = session.source_file_path.as_deref().map(Path::new) else {
        return Ok(false);
    };
    if !indexed_path.starts_with(&omp_root) {
        return Ok(false);
    }
    Ok(omp_session_roots_under(Some(indexed_path), &session.source_id, &omp_root)?.is_empty())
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

fn droid_session_roots(session: &SessionInfo) -> Result<Vec<PathBuf>> {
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

fn droid_native_absence_confirmed(session: &SessionInfo) -> Result<bool> {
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

fn gemini_session_file(path: &Path, source_id: &str) -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    let gemini_root = home.join(".gemini").join("tmp");
    if !path.is_file() || !canonical_path_is_within(path, &gemini_root) {
        return None;
    }
    let parent_is_chats =
        path.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()) == Some("chats");
    if !parent_is_chats {
        return None;
    }
    let file = fs::File::open(path).ok()?;
    let value: serde_json::Value = serde_json::from_reader(file).ok()?;
    let matches_id = value.get("sessionId").and_then(|v| v.as_str()) == Some(source_id)
        || path.file_stem().and_then(|s| s.to_str()).is_some_and(|s| s.contains(source_id));
    matches_id.then(|| path.to_path_buf())
}

fn antigravity_session_roots(path: &Path, source_id: &str) -> Vec<PathBuf> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    if uuid::Uuid::try_parse(source_id).is_err() {
        return Vec::new();
    }
    let agy_root = home.join(".gemini").join("antigravity");
    if !canonical_path_is_within(path, &agy_root) {
        return Vec::new();
    }
    let mut roots = Vec::new();
    let brain = agy_root.join("brain").join(source_id);
    if brain.exists() && canonical_path_is_within(&brain, &agy_root) {
        roots.push(brain);
    }
    let conv = agy_root.join("conversations").join(format!("{source_id}.pb"));
    if conv.exists() && canonical_path_is_within(&conv, &agy_root) {
        roots.push(conv);
    }
    roots
}

fn cline_session_root(path: &Path, source_id: &str) -> Option<PathBuf> {
    if !path.exists() {
        return None;
    }
    let parent = path.parent()?;
    if parent.file_name().and_then(|n| n.to_str()) == Some(source_id) && parent.is_dir() {
        return Some(parent.to_path_buf());
    }
    None
}

fn deepseek_session_root(path: &Path, source_id: &str) -> Option<PathBuf> {
    if path.is_file() && path.file_stem().and_then(|s| s.to_str()) == Some(source_id) {
        return Some(path.to_path_buf());
    }
    None
}

fn kimi_session_root(path: &Path, source_id: &str) -> Option<PathBuf> {
    let parent = path.parent()?;
    if parent.is_dir() && parent.file_name().and_then(|n| n.to_str()) == Some(source_id) {
        return Some(parent.to_path_buf());
    }
    None
}
