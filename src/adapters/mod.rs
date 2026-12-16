mod claude;
mod codex;
mod google;
mod ide_wire;
mod jsonl_agents;

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};

use crate::fs_ops::{is_regular_non_symlink_file, normalize_roots};
use crate::recall_cli::SessionInfo;

pub use claude::resolve_claude_dirs;
pub use codex::{
    backup_codex_session_index, codex_session_index_has_id, codex_session_roots,
    prune_codex_session_index, reconcile_failed_codex_delete, resolve_codex_session_dirs,
    restore_codex_session_index,
};
pub use google::{resolve_antigravity_dirs, resolve_gemini_roots};
pub use ide_wire::{
    resolve_cline_cli_session_dirs, resolve_deepseek_session_dirs, resolve_kimi_session_dirs,
    resolve_vscode_task_dirs,
};
pub use jsonl_agents::{
    resolve_droid_sessions_dir, resolve_omp_session_dirs, resolve_pi_session_dirs,
};

#[cfg(test)]
pub use claude::claude_session_roots_under;
#[cfg(test)]
pub use codex::{
    codex_session_index_has_id_under, codex_session_roots_under, prune_codex_session_index_under,
    restore_codex_session_index_under,
};
#[cfg(test)]
pub use google::{antigravity_session_roots_under, gemini_session_roots_under};
#[cfg(test)]
pub use ide_wire::{
    cline_roo_roots_under, decode_deepseek_id, deepseek_session_roots_under,
    kimi_session_roots_under,
};
#[cfg(test)]
pub use jsonl_agents::{
    droid_session_roots_under, omp_session_roots_under, pi_session_roots_under,
};

use claude::{claude_native_absence_confirmed, claude_session_roots};
use codex::codex_native_absence_confirmed;
use google::{antigravity_session_roots, gemini_session_roots};
use ide_wire::{cline_roo_session_roots, deepseek_session_roots, kimi_session_roots};
use jsonl_agents::{
    droid_native_absence_confirmed, droid_session_roots, omp_native_absence_confirmed,
    omp_session_roots, pi_native_absence_confirmed, pi_session_roots,
};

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
        for dir in std::env::split_paths(&path_var).filter(|d| !d.as_os_str().is_empty()) {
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

pub fn opencode_forgotten_session_present(source_id: &str) -> Result<bool> {
    validate_opencode_source_id(source_id)?;
    let program = resolve_cli_program("opencode");
    Ok(opencode_session_exists(&program, source_id))
}

pub fn restore_opencode_export(source_id: &str, export_path: &Path) -> Result<bool> {
    validate_opencode_source_id(source_id)?;
    if !is_regular_non_symlink_file(export_path) {
        bail!("missing or unsafe OpenCode export backup: {}", export_path.display());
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

fn expand_trusted_subdirs(bases: &[PathBuf], subdirs: &[&str]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for base in bases {
        if !fs::symlink_metadata(base)
            .is_ok_and(|meta| meta.is_dir() && !meta.file_type().is_symlink())
        {
            continue;
        }
        for sub in subdirs {
            let child = base.join(sub);
            match fs::symlink_metadata(&child) {
                Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {}
                Ok(_) => out.push(child),
                Err(error) if error.kind() == io::ErrorKind::NotFound => out.push(child),
                Err(_) => {}
            }
        }
    }
    out
}

pub fn claude_trusted_roots_under(claude_dirs: &[PathBuf]) -> Vec<PathBuf> {
    expand_trusted_subdirs(claude_dirs, &["projects", "transcripts", "sessions", "jobs"])
}

pub fn antigravity_trusted_roots_under(base_dirs: &[PathBuf]) -> Vec<PathBuf> {
    expand_trusted_subdirs(base_dirs, &["brain", "conversations"])
}

pub fn trusted_roots_for_source(source: &str) -> Result<Vec<PathBuf>> {
    match source {
        "codex" => resolve_codex_session_dirs(),
        "pi" => resolve_pi_session_dirs(),
        "droid" => Ok(resolve_droid_sessions_dir().into_iter().collect()),
        "omp" => Ok(resolve_omp_session_dirs()),
        "claude-code" => Ok(claude_trusted_roots_under(&resolve_claude_dirs()?)),
        "gemini-cli" => Ok(resolve_gemini_roots()),
        "antigravity" | "antigravity-cli" => {
            Ok(antigravity_trusted_roots_under(&resolve_antigravity_dirs(source)))
        }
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
