use std::collections::HashSet;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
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
fn resolve_cli_program(cli: &str) -> String {
    let cli_path = Path::new(cli);
    if cli_path.components().count() > 1 {
        return cli.to_string();
    }
    let has_ext = cli_path.extension().is_some();
    let pathext_raw =
        std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());
    let exts: Vec<String> = pathext_raw
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| if s.starts_with('.') { s.to_string() } else { format!(".{s}") })
        .collect();
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if has_ext {
                let candidate = dir.join(cli);
                if candidate.is_file() {
                    return candidate.to_string_lossy().into_owned();
                }
            } else {
                for ext in &exts {
                    let candidate = dir.join(format!("{cli}{ext}"));
                    if candidate.is_file() {
                        return candidate.to_string_lossy().into_owned();
                    }
                }
                let exact = dir.join(cli);
                if exact.is_file() {
                    return exact.to_string_lossy().into_owned();
                }
            }
        }
    }
    cli.to_string()
}

#[cfg(not(target_os = "windows"))]
fn resolve_cli_program(cli: &str) -> String {
    cli.to_string()
}

pub fn validate_codex_source_id(source_id: &str) -> Result<()> {
    if uuid::Uuid::try_parse(source_id).is_err() {
        bail!("invalid Codex session id (expected UUID): {source_id}");
    }
    Ok(())
}

pub fn validate_opencode_source_id(source_id: &str) -> Result<()> {
    if source_id.is_empty()
        || source_id.starts_with('-')
        || !source_id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        bail!("invalid OpenCode session id: {source_id}");
    }
    Ok(())
}

pub fn delete_command_for(source: &str, source_id: &str) -> Result<Option<NativeCommand>> {
    match source {
        "codex" => {
            validate_codex_source_id(source_id)?;
            Ok(Some(NativeCommand {
                program: resolve_cli_program("codex"),
                args: vec!["delete".to_string(), "--force".to_string(), source_id.to_string()],
            }))
        }
        "opencode" => {
            validate_opencode_source_id(source_id)?;
            Ok(Some(NativeCommand {
                program: resolve_cli_program("opencode"),
                args: vec!["session".to_string(), "delete".to_string(), source_id.to_string()],
            }))
        }
        _ => Ok(None),
    }
}

pub fn backup_opencode_export(source_id: &str, trash_dir: &Path) -> Result<()> {
    validate_opencode_source_id(source_id)?;
    let program = resolve_cli_program("opencode");
    let export_path = trash_dir.join("session-export.json");
    let export_file = fs::File::create(&export_path)
        .with_context(|| format!("failed to create {}", export_path.display()))?;
    let output = Command::new(&program)
        .args(["export", source_id])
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

fn opencode_session_exists(program: &str, source_id: &str) -> bool {
    let Ok(output) = Command::new(program)
        .args(["export", source_id])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
    else {
        return false;
    };
    if !output.status.success() || output.stdout.is_empty() {
        return false;
    }
    serde_json::from_slice::<serde_json::Value>(&output.stdout).is_ok()
}

pub fn restore_opencode_export(source_id: &str, export_path: &Path) -> Result<bool> {
    validate_opencode_source_id(source_id)?;
    if !export_path.is_file() {
        bail!("missing OpenCode export backup: {}", export_path.display());
    }
    let program = resolve_cli_program("opencode");
    if opencode_session_exists(&program, source_id) {
        return Ok(false);
    }
    let path_str = export_path.to_str().ok_or_else(|| {
        anyhow::anyhow!("non-UTF-8 OpenCode export path: {}", export_path.display())
    })?;
    let mut imported = false;
    for args in [vec!["import", path_str], vec!["session", "import", path_str]] {
        let Ok(output) = Command::new(&program)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
        else {
            continue;
        };
        if output.status.success() {
            imported = true;
            break;
        }
    }
    if !imported {
        return Ok(false);
    }
    Ok(opencode_session_exists(&program, source_id))
}

pub fn trusted_roots_for_source(source: &str) -> Result<Vec<PathBuf>> {
    match source {
        "codex" => resolve_codex_session_dirs(),
        "pi" => resolve_pi_session_dirs(),
        "droid" => Ok(resolve_droid_sessions_dir().into_iter().collect()),
        "omp" => Ok(resolve_omp_session_dirs()),
        "claude-code" => resolve_claude_dirs(),
        "gemini-cli" => Ok(resolve_gemini_roots()),
        "antigravity" | "antigravity-cli" => Ok(resolve_antigravity_dirs(source)),
        "cline" => {
            let mut roots = resolve_vscode_task_dirs("cline");
            roots.extend(resolve_cline_cli_session_dirs());
            Ok(roots)
        }
        "roo" => Ok(resolve_vscode_task_dirs("roo")),
        "deepseek-harness" => Ok(resolve_deepseek_session_dirs()),
        "kimi-code" => Ok(resolve_kimi_session_dirs()),
        _ => Ok(Vec::new()),
    }
}

pub fn native_roots_for_session(session: &SessionInfo) -> Result<Vec<PathBuf>> {
    let roots = match session.source.as_str() {
        "codex" => codex_session_roots(session)?,
        "pi" => pi_session_roots(session)?,
        "droid" => droid_session_roots(session)?,
        "omp" => omp_session_roots(session)?,
        "claude-code" => claude_session_roots(session)?,
        "gemini-cli" => gemini_session_roots(session)?,
        "antigravity-cli" | "antigravity" => antigravity_session_roots(session)?,
        "cline" | "roo" => cline_roo_session_roots(session)?,
        "deepseek-harness" => deepseek_session_roots(session)?,
        "kimi-code" => kimi_session_roots(session)?,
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
    let Some(codex_dir) = resolve_codex_dir()? else {
        return Ok(());
    };
    restore_codex_session_index_under(&codex_dir, trash_dir)
}

pub fn restore_codex_session_index_under(codex_dir: &Path, trash_dir: &Path) -> Result<()> {
    let backup = trash_dir.join("codex-session-index.jsonl");
    if !backup.is_file() {
        return Ok(());
    }
    fs::create_dir_all(codex_dir)?;
    let path = codex_dir.join("session_index.jsonl");
    let mut current = if path.is_file() { fs::read_to_string(&path)? } else { String::new() };
    if !current.is_empty() && !current.ends_with('\n') {
        current.push('\n');
    }
    for line in fs::read_to_string(backup)?.lines() {
        if !line.is_empty() && !current.lines().any(|existing| existing == line) {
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

fn omp_session_roots(session: &SessionInfo) -> Result<Vec<PathBuf>> {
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

fn omp_native_absence_confirmed(session: &SessionInfo) -> Result<bool> {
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

fn gemini_session_roots(session: &SessionInfo) -> Result<Vec<PathBuf>> {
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

fn antigravity_session_roots(session: &SessionInfo) -> Result<Vec<PathBuf>> {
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

fn cline_roo_session_roots(session: &SessionInfo) -> Result<Vec<PathBuf>> {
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

fn kimi_session_roots(session: &SessionInfo) -> Result<Vec<PathBuf>> {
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

fn deepseek_session_roots(session: &SessionInfo) -> Result<Vec<PathBuf>> {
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
