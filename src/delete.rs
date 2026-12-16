use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::adapters::{self, NativeCommand};
use crate::fs_ops::remove_path;
use crate::recall_cli::{RecallCli, SessionInfo};
use crate::trash::{self, TrashMove};

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteMode {
    Trash,
    Permanent,
    IndexOnly,
}

impl DeleteMode {
    pub fn as_str(self) -> &'static str {
        match self {
            DeleteMode::Trash => "trash",
            DeleteMode::Permanent => "permanent",
            DeleteMode::IndexOnly => "index-only",
        }
    }
}

#[derive(Debug, Clone)]
pub struct TargetEntry {
    pub session: SessionInfo,
    pub parent_session_id: Option<String>,
    pub depth: usize,
    pub already_forgotten: bool,
}

#[derive(Debug, Clone)]
pub struct DeletePlan {
    pub mode: DeleteMode,
    pub native_roots: Vec<PathBuf>,
    pub native_command: Option<NativeCommand>,
    pub native_already_missing: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeleteResult {
    pub session_id: String,
    pub source: String,
    pub source_id: String,
    pub parent_session_id: Option<String>,
    pub mode: &'static str,
    pub forgotten_from_index: bool,
    pub native_paths: Vec<String>,
    pub native_command: Option<String>,
    pub trash_dir: Option<String>,
    pub native_already_missing: bool,
    pub batch_id: Option<String>,
}

pub fn resolve_targets(
    cli: &RecallCli,
    ids: &[String],
    source: Option<&str>,
    source_id: Option<&str>,
    forgotten: bool,
    include_children: bool,
) -> Result<Vec<TargetEntry>> {
    if forgotten {
        let entries = cli.list_forgotten(source)?;
        let mut targets = Vec::new();
        for entry in entries {
            targets.push(TargetEntry {
                session: SessionInfo {
                    id: format!("forgotten:{}:{}", entry.source, entry.source_id),
                    source: entry.source,
                    source_id: entry.source_id,
                    title: String::new(),
                    is_import: false,
                    native_bound: true,
                    source_file_path: None,
                    children: Vec::new(),
                },
                parent_session_id: None,
                depth: 0,
                already_forgotten: true,
            });
        }
        return Ok(targets);
    }

    let mut seeds = Vec::new();
    for id in ids {
        let trimmed = id.trim();
        if trimmed.is_empty() {
            bail!("--id requires a non-empty Recall session id");
        }
        seeds.push(cli.show_by_id(trimmed)?);
    }
    match (source, source_id) {
        (Some(src), Some(sid)) => {
            seeds.push(cli.show_by_source(src, sid)?);
        }
        (Some(_), None) | (None, Some(_)) => {
            bail!("--source and --source-id must be provided together");
        }
        (None, None) => {}
    }

    if seeds.is_empty() {
        bail!(
            "missing session selector: pass --id, --ids-file, --source with --source-id, or --forgotten"
        );
    }

    let mut by_id: HashMap<String, TargetEntry> = HashMap::new();
    let mut order_seen: Vec<String> = Vec::new();
    let mut visited: HashSet<String> = HashSet::new();

    for seed in seeds {
        let seed_id = seed.id.clone();
        if visited.insert(seed_id.clone()) {
            order_seen.push(seed_id.clone());
            by_id.insert(
                seed_id.clone(),
                TargetEntry {
                    session: seed.clone(),
                    parent_session_id: None,
                    depth: 0,
                    already_forgotten: false,
                },
            );
        }
        if include_children {
            for child in &seed.children {
                if !visited.insert(child.id.clone()) {
                    if let Some(existing) = by_id.get_mut(&child.id) {
                        if child.depth > existing.depth {
                            existing.depth = child.depth;
                        }
                        if existing.parent_session_id.is_none() {
                            existing.parent_session_id =
                                child.parent_id.clone().or_else(|| Some(seed_id.clone()));
                        }
                    }
                    continue;
                }
                match cli.show_by_id(&child.id) {
                    Ok(child_info) => {
                        order_seen.push(child.id.clone());
                        by_id.insert(
                            child.id.clone(),
                            TargetEntry {
                                session: child_info,
                                parent_session_id: child
                                    .parent_id
                                    .clone()
                                    .or_else(|| Some(seed_id.clone())),
                                depth: child.depth.max(1),
                                already_forgotten: false,
                            },
                        );
                    }
                    Err(error) => {
                        eprintln!(
                            "warning: skipping unreadable child session {}: {error}",
                            child.id
                        );
                    }
                }
            }
        }
    }

    let index_map: HashMap<String, usize> =
        order_seen.into_iter().enumerate().map(|(i, id)| (id, i)).collect();
    let mut targets: Vec<TargetEntry> = by_id.into_values().collect();
    targets.sort_by(|a, b| {
        b.depth
            .cmp(&a.depth)
            .then_with(|| index_map.get(&a.session.id).cmp(&index_map.get(&b.session.id)))
    });
    Ok(targets)
}

pub fn plan_session(session: &SessionInfo, mode: DeleteMode) -> Result<DeletePlan> {
    if mode == DeleteMode::IndexOnly || session.is_import || !session.native_bound {
        return Ok(DeletePlan {
            mode: DeleteMode::IndexOnly,
            native_roots: Vec::new(),
            native_command: None,
            native_already_missing: false,
        });
    }

    let native_command = adapters::delete_command_for(&session.source, &session.source_id);
    let native_roots = adapters::native_roots_for_session(session)?;
    let native_already_missing =
        native_roots.is_empty() && adapters::native_absence_confirmed(session)?;

    if native_command.is_none() && native_roots.is_empty() && !native_already_missing {
        bail!(
            "native deletion is not supported or no trusted native files were found for source {} ({}); use --index-only explicitly to forget only the Recall index",
            session.source,
            session.source_id
        );
    }

    if mode == DeleteMode::Trash
        && native_command.is_some()
        && native_roots.is_empty()
        && session.source != "opencode"
        && !native_already_missing
    {
        bail!(
            "source {} has a native delete command but no safe backup path; use --permanent or --index-only explicitly",
            session.source
        );
    }

    Ok(DeletePlan { mode, native_roots, native_command, native_already_missing })
}

pub fn execute_batch(
    cli: &RecallCli,
    targets: &[TargetEntry],
    mode: DeleteMode,
    dry_run: bool,
) -> Result<Vec<DeleteResult>> {
    let batch_id = if targets.len() > 1 { Some(format!("batch-{}", now_ms())) } else { None };

    let mut results = Vec::with_capacity(targets.len());
    for target in targets {
        if target.already_forgotten {
            let native_roots = adapters::native_roots_for_session(&target.session)?;
            let native_command =
                adapters::delete_command_for(&target.session.source, &target.session.source_id);
            if native_roots.is_empty() && native_command.is_none() {
                continue;
            }
        }
        let plan = plan_session(&target.session, mode)?;
        let res = execute_one(cli, target, &plan, dry_run, batch_id.clone())?;
        results.push(res);
    }
    Ok(results)
}

fn execute_one(
    cli: &RecallCli,
    target: &TargetEntry,
    plan: &DeletePlan,
    dry_run: bool,
    batch_id: Option<String>,
) -> Result<DeleteResult> {
    let session = &target.session;
    let native_paths = plan
        .native_roots
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    let native_command_str = plan.native_command.as_ref().map(NativeCommand::display);

    if dry_run {
        return Ok(DeleteResult {
            session_id: session.id.clone(),
            source: session.source.clone(),
            source_id: session.source_id.clone(),
            parent_session_id: target.parent_session_id.clone(),
            mode: plan.mode.as_str(),
            forgotten_from_index: false,
            native_paths,
            native_command: native_command_str,
            trash_dir: None,
            native_already_missing: plan.native_already_missing,
            batch_id,
        });
    }

    if plan.mode == DeleteMode::IndexOnly {
        if !target.already_forgotten {
            cli.forget_ids(std::slice::from_ref(&session.id))?;
        }
        return Ok(DeleteResult {
            session_id: session.id.clone(),
            source: session.source.clone(),
            source_id: session.source_id.clone(),
            parent_session_id: target.parent_session_id.clone(),
            mode: plan.mode.as_str(),
            forgotten_from_index: !target.already_forgotten,
            native_paths,
            native_command: native_command_str,
            trash_dir: None,
            native_already_missing: false,
            batch_id,
        });
    }

    let prepared_trash = if plan.mode == DeleteMode::Trash {
        let deleted_at_ms = now_ms();
        let dir = trash::new_trash_dir(session, deleted_at_ms)?;
        let prep = trash::write_manifest(
            session,
            &plan.native_roots,
            &dir,
            deleted_at_ms,
            native_command_str.clone(),
            target.parent_session_id.clone(),
            batch_id.clone(),
        )
        .and_then(|()| {
            if !target.already_forgotten {
                cli.export_jsonl(&session.id, &dir.join("recall-session.jsonl"))
            } else {
                Ok(())
            }
        })
        .and_then(|()| {
            if session.source == "codex" {
                adapters::backup_codex_session_index(&session.source_id, &dir)
            } else {
                Ok(())
            }
        });
        if let Err(error) = prep {
            let _ = fs::remove_dir_all(&dir);
            return Err(error);
        }
        Some(dir)
    } else {
        None
    };

    let mut moved_trash: Option<TrashMove> = None;
    let mut trash_dir_out: Option<String> = None;

    let native_op: Result<()> = (|| {
        if plan.native_already_missing {
            if let Some(dir) = &prepared_trash {
                trash_dir_out = Some(dir.to_string_lossy().into_owned());
            }
            return Ok(());
        }

        if let Some(command) = &plan.native_command {
            if let Some(dir) = &prepared_trash {
                if session.source == "opencode" {
                    adapters::backup_opencode_export(&session.source_id, dir)?;
                } else {
                    trash::backup_roots(&plan.native_roots, dir)?;
                }
                trash_dir_out = Some(dir.to_string_lossy().into_owned());
            }
            match command.run() {
                Ok(()) => {}
                Err(error) if session.source == "codex" => {
                    if !adapters::reconcile_failed_codex_delete(session, &plan.native_roots)? {
                        return Err(error);
                    }
                }
                Err(error) => return Err(error),
            }
            for root in &plan.native_roots {
                if root.exists() {
                    if session.source == "codex" {
                        remove_path(root).with_context(|| {
                            format!(
                                "native delete command succeeded but failed to remove remaining rollout {}",
                                root.display()
                            )
                        })?;
                    } else {
                        bail!(
                            "native delete command succeeded but session path still exists: {}",
                            root.display()
                        );
                    }
                }
            }
            if session.source == "codex" {
                adapters::prune_codex_session_index(&session.source_id)?;
            }
            return Ok(());
        }

        if let Some(dir) = &prepared_trash {
            let moved = trash::move_roots_to_trash(&plan.native_roots, dir)?;
            trash_dir_out = Some(dir.to_string_lossy().into_owned());
            moved_trash = Some(moved);
            return Ok(());
        }

        for root in &plan.native_roots {
            remove_path(root)
                .with_context(|| format!("failed to permanently delete {}", root.display()))?;
        }
        Ok(())
    })();

    if let Err(error) = native_op {
        if let Some(moved) = &moved_trash {
            let _ = trash::rollback_trash_move(moved);
        } else if let Some(dir) = &prepared_trash {
            let _ = fs::remove_dir_all(dir);
        }
        return Err(error);
    }

    if !target.already_forgotten
        && let Err(error) = cli.forget_ids(std::slice::from_ref(&session.id))
    {
        if let Some(moved) = &moved_trash {
            let _ = trash::rollback_trash_move(moved);
        }
        return Err(error);
    }

    Ok(DeleteResult {
        session_id: session.id.clone(),
        source: session.source.clone(),
        source_id: session.source_id.clone(),
        parent_session_id: target.parent_session_id.clone(),
        mode: plan.mode.as_str(),
        forgotten_from_index: !target.already_forgotten,
        native_paths,
        native_command: native_command_str,
        trash_dir: trash_dir_out,
        native_already_missing: plan.native_already_missing,
        batch_id,
    })
}
