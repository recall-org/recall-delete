use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use anyhow::{Result, bail};

const MAX_INTERNAL_SYMLINK_HOPS: usize = 32;

pub fn is_regular_non_symlink_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file() && !meta.file_type().is_symlink())
}

pub fn open_regular_non_symlink_file(path: &Path) -> Result<fs::File> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        bail!("refusing to read symlink or non-regular file: {}", path.display());
    }
    Ok(fs::File::open(path)?)
}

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

fn path_has_normalized_components(path: &Path) -> bool {
    if !path.is_absolute() {
        return false;
    }
    let normalized: PathBuf = path.components().collect();
    if normalized.as_os_str() != path.as_os_str() {
        return false;
    }
    path.components().all(|comp| {
        matches!(comp, Component::Prefix(_) | Component::RootDir | Component::Normal(_))
    })
}

fn resolve_canonical_non_symlink_path(path: &Path) -> Option<PathBuf> {
    if !path_has_normalized_components(path) {
        return None;
    }
    let mut tail = Vec::new();
    let mut cursor = path;
    let ancestor = loop {
        match fs::symlink_metadata(cursor) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return None;
                }
                break cursor;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let name = cursor.file_name()?;
                let mut comps = Path::new(name).components();
                match (comps.next(), comps.next()) {
                    (Some(Component::Normal(part)), None) => tail.push(part.to_os_string()),
                    _ => return None,
                }
                cursor = cursor.parent()?;
            }
            Err(_) => return None,
        }
    };
    let mut resolved = fs::canonicalize(ancestor).ok()?;
    for part in tail.into_iter().rev() {
        resolved.push(part);
    }
    Some(resolved)
}

fn resolve_canonical_trusted_root(root: &Path) -> Option<PathBuf> {
    if !root.is_absolute() {
        return None;
    }
    if root.components().any(|comp| matches!(comp, Component::ParentDir)) {
        return None;
    }
    let normalized: PathBuf = root.components().collect();
    resolve_canonical_non_symlink_path(&normalized)
}

pub fn resolve_nonexistent_target_within_any(
    target: &Path,
    trusted_roots: &[PathBuf],
) -> Option<(PathBuf, PathBuf)> {
    if trusted_roots.is_empty() {
        return None;
    }
    let resolved_target = resolve_canonical_non_symlink_path(target)?;
    for root in trusted_roots {
        if let Some(resolved_root) = resolve_canonical_trusted_root(root)
            && resolved_target != resolved_root
            && resolved_target.starts_with(&resolved_root)
        {
            return Some((resolved_target, resolved_root));
        }
    }
    None
}

#[cfg(test)]
pub fn nonexistent_target_is_within_any(target: &Path, trusted_roots: &[PathBuf]) -> bool {
    resolve_nonexistent_target_within_any(target, trusted_roots).is_some()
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
    validate_path_symlinks(source)?;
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

fn join_rel_parts(root: &Path, parts: &[OsString]) -> PathBuf {
    let mut out = root.to_path_buf();
    for part in parts {
        out.push(part);
    }
    out
}

fn resolve_relative_symlink_within_root(
    session_root: &Path,
    parent_rel: &[OsString],
    link_target: &Path,
    hops_left: &mut usize,
) -> Result<Vec<OsString>> {
    if *hops_left == 0 {
        bail!("symlink loop or excessive symlink depth in {}", session_root.display());
    }
    if link_target.is_absolute() {
        bail!("refusing to process absolute symlink -> {}", link_target.display());
    }
    let mut cursor = parent_rel.to_vec();
    for comp in link_target.components() {
        match comp {
            Component::Prefix(_) | Component::RootDir => {
                bail!("refusing to process rooted symlink -> {}", link_target.display());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if cursor.pop().is_none() {
                    bail!(
                        "relative symlink escapes session directory {}: {}",
                        session_root.display(),
                        link_target.display()
                    );
                }
            }
            Component::Normal(part) => {
                cursor.push(part.to_os_string());
                let disk_path = join_rel_parts(session_root, &cursor);
                match fs::symlink_metadata(&disk_path) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        if *hops_left == 0 {
                            bail!(
                                "symlink loop or excessive symlink depth in {}",
                                session_root.display()
                            );
                        }
                        *hops_left -= 1;
                        let next_target = fs::read_link(&disk_path)?;
                        cursor.pop();
                        cursor = resolve_relative_symlink_within_root(
                            session_root,
                            &cursor,
                            &next_target,
                            hops_left,
                        )?;
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
    }
    Ok(cursor)
}

pub fn validate_path_symlinks(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        bail!("refusing to process symlinked session path: {}", path.display());
    }
    if metadata.is_file() {
        return Ok(());
    }
    if metadata.is_dir() {
        let canon_root = fs::canonicalize(path)?;
        return validate_dir_symlinks_within(path, &[], &canon_root);
    }
    bail!("unsupported session path type: {}", path.display())
}

fn validate_dir_symlinks_within(
    dir: &Path,
    rel_dir: &[OsString],
    session_root: &Path,
) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let entry_path = entry.path();
        let meta = fs::symlink_metadata(&entry_path)?;
        if meta.file_type().is_symlink() {
            let link_target = fs::read_link(&entry_path)?;
            let mut hops_left = MAX_INTERNAL_SYMLINK_HOPS;
            resolve_relative_symlink_within_root(
                session_root,
                rel_dir,
                &link_target,
                &mut hops_left,
            )?;
        } else if meta.is_file() {
        } else if meta.is_dir() {
            let mut next_rel = rel_dir.to_vec();
            next_rel.push(entry.file_name());
            validate_dir_symlinks_within(&entry_path, &next_rel, session_root)?;
        } else {
            bail!("unsupported session path type: {}", entry_path.display());
        }
    }
    Ok(())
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
        return copy_dir_within(source, dest, &[], &canon_root);
    }
    bail!("unsupported session path type: {}", source.display())
}

fn copy_dir_within(
    source: &Path,
    dest: &Path,
    rel_dir: &[OsString],
    session_root: &Path,
) -> Result<()> {
    fs::create_dir_all(dest)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let entry_path = entry.path();
        let entry_name = entry.file_name();
        let entry_dest = dest.join(&entry_name);
        let meta = fs::symlink_metadata(&entry_path)?;
        if meta.file_type().is_symlink() {
            let link_target = fs::read_link(&entry_path)?;
            let mut hops_left = MAX_INTERNAL_SYMLINK_HOPS;
            let resolved_rel = resolve_relative_symlink_within_root(
                session_root,
                rel_dir,
                &link_target,
                &mut hops_left,
            )?;
            let resolved_source = join_rel_parts(session_root, &resolved_rel);
            create_relative_symlink(&link_target, &entry_dest, &resolved_source)?;
        } else if meta.is_file() {
            fs::copy(&entry_path, &entry_dest)?;
        } else if meta.is_dir() {
            let mut next_rel = rel_dir.to_vec();
            next_rel.push(entry_name);
            copy_dir_within(&entry_path, &entry_dest, &next_rel, session_root)?;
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
