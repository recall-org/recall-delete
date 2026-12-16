use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use anyhow::{Result, bail};

pub fn canonical_path_is_within(path: &Path, root: &Path) -> bool {
    let Ok(canonical_root) = fs::canonicalize(root) else {
        return false;
    };
    let Ok(canonical_path) = fs::canonicalize(path) else {
        return false;
    };
    canonical_path.starts_with(&canonical_root)
}

pub fn ensure_dir_0700(path: &Path) -> Result<()> {
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

pub fn nonexistent_target_is_within_any(target: &Path, trusted_roots: &[PathBuf]) -> bool {
    if trusted_roots.is_empty() {
        return false;
    }
    let mut tail = Vec::new();
    let mut cursor = target;
    let ancestor = loop {
        match fs::symlink_metadata(cursor) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return false;
                }
                break cursor;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let Some(name) = cursor.file_name() else {
                    return false;
                };
                let mut comps = Path::new(name).components();
                match (comps.next(), comps.next()) {
                    (Some(Component::Normal(part)), None) => tail.push(part.to_os_string()),
                    _ => return false,
                }
                let Some(parent) = cursor.parent() else {
                    return false;
                };
                cursor = parent;
            }
            Err(_) => return false,
        }
    };
    let Ok(mut resolved) = fs::canonicalize(ancestor) else {
        return false;
    };
    for part in tail.into_iter().rev() {
        resolved.push(part);
    }
    trusted_roots.iter().any(|root| {
        fs::canonicalize(root).is_ok_and(|canonical_root| resolved.starts_with(&canonical_root))
    })
}

pub fn normalize_roots(roots: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
    let mut unique = Vec::new();
    let mut seen = HashSet::new();
    for root in roots {
        let metadata = match fs::symlink_metadata(&root) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if metadata.file_type().is_symlink() {
            bail!("refusing to delete symlinked session path: {}", root.display());
        }
        if metadata.is_dir() && root.parent().is_none() {
            bail!("refusing to delete a filesystem root: {}", root.display());
        }
        let key = fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
        if seen.insert(key) {
            unique.push(root);
        }
    }

    unique.sort_by_key(|path| path.components().count());
    let mut compact = Vec::new();
    for root in unique {
        if compact.iter().any(|parent: &PathBuf| root.starts_with(parent)) {
            continue;
        }
        compact.push(root);
    }
    Ok(compact)
}

pub fn move_path(source: &Path, dest: &Path) -> Result<()> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    match fs::rename(source, dest) {
        Ok(()) => return Ok(()),
        Err(error) if is_cross_device_error(&error) => {}
        Err(error) => return Err(error.into()),
    }

    if let Err(error) = copy_path(source, dest) {
        let _ = remove_path(dest);
        return Err(error);
    }
    if let Err(error) = remove_path(source) {
        bail!(
            "copied {} to {} across devices, but failed to remove source (backup preserved at {}): {error}",
            source.display(),
            dest.display(),
            dest.display()
        );
    }
    Ok(())
}

fn normalize_lexical(path: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    Some(out)
}

fn validate_internal_relative_symlink(
    entry_path: &Path,
    link_target: &Path,
    session_root: &Path,
) -> Result<PathBuf> {
    if link_target.is_absolute() {
        bail!(
            "refusing to copy absolute symlink {} -> {}",
            entry_path.display(),
            link_target.display()
        );
    }
    let parent = entry_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("symlink has no parent: {}", entry_path.display()))?;
    let canon_parent = fs::canonicalize(parent)?;
    if !canon_parent.starts_with(session_root) {
        bail!("symlink parent escapes session directory: {}", entry_path.display());
    }
    let joined = canon_parent.join(link_target);
    let lexical = normalize_lexical(&joined).ok_or_else(|| {
        anyhow::anyhow!(
            "relative symlink escapes session directory: {} -> {}",
            entry_path.display(),
            link_target.display()
        )
    })?;
    if !lexical.starts_with(session_root) {
        bail!(
            "relative symlink escapes session directory: {} -> {}",
            entry_path.display(),
            link_target.display()
        );
    }
    if let Ok(canon_target) = fs::canonicalize(&joined)
        && !canon_target.starts_with(session_root)
    {
        bail!(
            "resolved symlink escapes session directory: {} -> {}",
            entry_path.display(),
            link_target.display()
        );
    }
    Ok(lexical)
}

fn create_relative_symlink(link_target: &Path, dest: &Path, resolved_source: &Path) -> Result<()> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    #[cfg(unix)]
    {
        let _ = resolved_source;
        std::os::unix::fs::symlink(link_target, dest)?;
        Ok(())
    }
    #[cfg(windows)]
    {
        let is_dir = fs::metadata(resolved_source).is_ok_and(|meta| meta.is_dir());
        if is_dir {
            std::os::windows::fs::symlink_dir(link_target, dest)?;
        } else {
            std::os::windows::fs::symlink_file(link_target, dest)?;
        }
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (link_target, dest, resolved_source);
        bail!("symlinks are not supported on this platform")
    }
}

pub fn copy_path(source: &Path, dest: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(source)?;
    if metadata.file_type().is_symlink() {
        bail!("refusing to copy symlinked session path: {}", source.display());
    }
    if metadata.is_file() {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(source, dest)?;
        return Ok(());
    }
    if metadata.is_dir() {
        let canon_root = fs::canonicalize(source)?;
        return copy_dir_within(source, dest, &canon_root);
    }
    bail!("unsupported session path type: {}", source.display())
}

fn copy_dir_within(source: &Path, dest: &Path, session_root: &Path) -> Result<()> {
    fs::create_dir_all(dest)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let entry_path = entry.path();
        let entry_dest = dest.join(entry.file_name());
        let meta = fs::symlink_metadata(&entry_path)?;
        if meta.file_type().is_symlink() {
            let link_target = fs::read_link(&entry_path)?;
            let resolved =
                validate_internal_relative_symlink(&entry_path, &link_target, session_root)?;
            create_relative_symlink(&link_target, &entry_dest, &resolved)?;
        } else if meta.is_file() {
            fs::copy(&entry_path, &entry_dest)?;
        } else if meta.is_dir() {
            copy_dir_within(&entry_path, &entry_dest, session_root)?;
        } else {
            bail!("unsupported session path type: {}", entry_path.display());
        }
    }
    Ok(())
}

pub fn remove_path(path: &Path) -> Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_symlink() {
        bail!("refusing to delete symlinked session path: {}", path.display());
    }
    if metadata.is_dir() {
        fs::remove_dir_all(path)?;
    } else {
        fs::remove_file(path)?;
    }
    Ok(())
}

pub fn is_cross_device_error(error: &io::Error) -> bool {
    #[cfg(unix)]
    {
        error.raw_os_error() == Some(18)
    }
    #[cfg(windows)]
    {
        error.raw_os_error() == Some(17)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = error;
        false
    }
}

pub fn sanitize_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() { "session".to_string() } else { out }
}

pub fn expand_user_path(raw: &str, home: Option<&Path>) -> PathBuf {
    if raw == "~" {
        return home.map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from(raw));
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\"))
        && let Some(home) = home
    {
        return home.join(rest);
    }
    PathBuf::from(raw)
}
