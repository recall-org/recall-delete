use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::Serialize;

use crate::adapters::{self, NativeCommand};
use crate::fs_ops::remove_path;
use crate::recall_cli::{
    ChildSessionRef, ForgottenNativeEntry, ListedSession, RecallCli, SessionInfo,
};
use crate::trash::{self, BackupKind, TrashMove};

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

#[derive(Debug, Clone, Serialize)]
pub struct BatchFailure {
    pub session_id: String,
    pub source: Option<String>,
    pub source_id: Option<String>,
    pub stage: &'static str,
    pub error: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct BatchReport {
    pub results: Vec<DeleteResult>,
    pub failures: Vec<BatchFailure>,
}

#[derive(Debug, Clone)]
pub struct ResolvedTargets {
    pub targets: Vec<TargetEntry>,
    pub failures: Vec<BatchFailure>,
}

#[derive(Debug, Clone, Default)]
pub struct SessionFilter {
    pub project: Option<String>,
    pub max_messages: Option<u64>,
    pub title_contains: Vec<String>,
    pub older_than_days: Option<u64>,
}

impl SessionFilter {
    pub fn is_active(&self) -> bool {
        self.max_messages.is_some()
            || !self.title_contains.is_empty()
            || self.older_than_days.is_some()
    }
}

const MS_PER_DAY: i64 = 86_400_000;

pub fn filter_listed_sessions(
    sessions: &[ListedSession],
    filter: &SessionFilter,
    current_ms: i64,
) -> Result<Vec<String>> {
    let needles: Vec<String> = filter
        .title_contains
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    if !filter.title_contains.is_empty() && needles.is_empty() {
        bail!("--title-contains requires a non-empty substring");
    }
    let cutoff_ms = filter.older_than_days.map(|days| {
        let delta = i64::try_from(days).unwrap_or(i64::MAX).saturating_mul(MS_PER_DAY);
        current_ms.saturating_sub(delta)
    });

    let mut matched = Vec::new();
    for session in sessions {
        if let Some(max_msg) = filter.max_messages
            && session.message_count > max_msg
        {
            continue;
        }
        if let Some(cutoff) = cutoff_ms {
            let activity_ms =
                if session.updated_at > 0 { session.updated_at } else { session.started_at };
            if activity_ms <= 0 || activity_ms >= cutoff {
                continue;
            }
        }
        if !needles.is_empty() {
            let title_lower = session.title.to_ascii_lowercase();
            let custom_lower =
                session.custom_title.as_deref().map(str::to_ascii_lowercase).unwrap_or_default();
            if !needles
                .iter()
                .any(|needle| title_lower.contains(needle) || custom_lower.contains(needle))
            {
                continue;
            }
        }
        matched.push(session.id.clone());
    }
    Ok(matched)
}

pub fn filter_forgotten_entries(
    entries: Vec<ForgottenNativeEntry>,
    source: Option<&str>,
    source_id: Option<&str>,
) -> Result<Vec<TargetEntry>> {
    if source_id.is_some() && source.is_none() {
        bail!("--forgotten with --source-id requires --source");
    }
    let _ = source;
    let mut targets = Vec::new();
    for entry in entries {
        if let Some(expected_sid) = source_id
            && entry.source_id != expected_sid
        {
            continue;
        }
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
    Ok(targets)
}

pub fn expand_targets_with_loader<F>(
    seeds: Vec<SessionInfo>,
    include_children: bool,
    continue_on_error: bool,
    failures: &mut Vec<BatchFailure>,
    mut load_by_id: F,
) -> Result<Vec<TargetEntry>>
where
    F: FnMut(&str) -> Result<SessionInfo>,
{
    let mut nodes: HashMap<String, SessionInfo> = HashMap::new();
    let mut order_seen: Vec<String> = Vec::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    let mut failed_ids: HashSet<String> = failures.iter().map(|f| f.session_id.clone()).collect();
    let failed_source_keys: HashSet<(String, String)> =
        failures.iter().filter_map(|f| Some((f.source.clone()?, f.source_id.clone()?))).collect();

    for seed in seeds {
        let seed_id = seed.id.clone();
        if let std::collections::hash_map::Entry::Vacant(slot) = nodes.entry(seed_id.clone()) {
            slot.insert(seed);
            order_seen.push(seed_id.clone());
            if include_children {
                queue.push_back(seed_id);
            }
        }
    }

    while let Some(current_id) = queue.pop_front() {
        let children: Vec<ChildSessionRef> =
            nodes.get(&current_id).map(|node| node.children.clone()).unwrap_or_default();
        for child in children {
            if nodes.contains_key(&child.id) {
                continue;
            }
            let already_failed = failed_ids.contains(&child.id)
                || (!child.source_id.is_empty()
                    && failed_source_keys
                        .contains(&(child.source.clone(), child.source_id.clone())));
            if already_failed {
                continue;
            }
            match load_by_id(&child.id) {
                Ok(child_info) => {
                    order_seen.push(child.id.clone());
                    nodes.insert(child.id.clone(), child_info);
                    queue.push_back(child.id);
                }
                Err(error) if continue_on_error => {
                    if !child.source_id.is_empty() {
                        eprintln!(
                            "failed [resolve] {} {} ({}): {error}",
                            child.source, child.source_id, child.id
                        );
                    } else {
                        eprintln!("failed [resolve] {}: {error}", child.id);
                    }
                    failed_ids.insert(child.id.clone());
                    failures.push(BatchFailure {
                        session_id: child.id,
                        source: Some(child.source),
                        source_id: (!child.source_id.is_empty()).then_some(child.source_id),
                        stage: "resolve",
                        error: format!("{error:#}"),
                    });
                }
                Err(error) => {
                    return Err(
                        error.context(format!("failed to resolve child session {}", child.id))
                    );
                }
            }
        }
    }

    let mut parent_of: HashMap<String, String> = HashMap::new();
    for id in &order_seen {
        if let Some(node) = nodes.get(id) {
            for child in &node.children {
                if child.id == *id
                    || !nodes.contains_key(&child.id)
                    || parent_of.contains_key(&child.id)
                {
                    continue;
                }
                let mut creates_cycle = false;
                let mut cur = Some(id.as_str());
                while let Some(ancestor) = cur {
                    if ancestor == child.id {
                        creates_cycle = true;
                        break;
                    }
                    cur = parent_of.get(ancestor).map(String::as_str);
                }
                if !creates_cycle {
                    parent_of.insert(child.id.clone(), id.clone());
                }
            }
        }
    }

    let index_map: HashMap<String, usize> =
        order_seen.iter().enumerate().map(|(i, id)| (id.clone(), i)).collect();

    let mut targets = Vec::with_capacity(nodes.len());
    for id in &order_seen {
        let Some(session) = nodes.get(id).cloned() else {
            continue;
        };
        let parent_session_id = parent_of.get(id).cloned();
        let mut depth = 0usize;
        let mut seen_chain = HashSet::new();
        seen_chain.insert(id.as_str());
        let mut cur = parent_of.get(id).map(String::as_str);
        while let Some(p) = cur {
            if !seen_chain.insert(p) {
                break;
            }
            depth += 1;
            cur = parent_of.get(p).map(String::as_str);
        }
        targets.push(TargetEntry { session, parent_session_id, depth, already_forgotten: false });
    }

    targets.sort_by(|a, b| {
        b.depth
            .cmp(&a.depth)
            .then_with(|| index_map.get(&a.session.id).cmp(&index_map.get(&b.session.id)))
    });
    Ok(targets)
}

pub struct ResolveRequest<'a> {
    pub ids: &'a [String],
    pub source: Option<&'a str>,
    pub source_id: Option<&'a str>,
    pub forgotten: bool,
    pub filter: &'a SessionFilter,
    pub include_children: bool,
    pub continue_on_error: bool,
}

pub fn resolve_targets(cli: &RecallCli, req: &ResolveRequest<'_>) -> Result<ResolvedTargets> {
    let ids = req.ids;
    let source = req.source;
    let source_id = req.source_id;
    let forgotten = req.forgotten;
    let filter = req.filter;
    let include_children = req.include_children;
    let continue_on_error = req.continue_on_error;
    if forgotten {
        if !ids.is_empty() {
            bail!("--forgotten cannot be combined with --id or --ids-file");
        }
        if filter.is_active() || filter.project.is_some() {
            bail!(
                "--forgotten cannot be combined with --max-messages, --title-contains, --older-than-days, or --project"
            );
        }
        if source_id.is_some() && source.is_none() {
            bail!("--forgotten with --source-id requires --source");
        }
        let entries = cli.list_forgotten(source)?;
        let targets = filter_forgotten_entries(entries, source, source_id)?;
        return Ok(ResolvedTargets { targets, failures: Vec::new() });
    }

    if let Some(proj) = filter.project.as_deref()
        && proj.trim().is_empty()
    {
        bail!("--project requires a non-empty value");
    }

    if filter.project.is_some() && !filter.is_active() {
        bail!(
            "--project requires at least one filter (--max-messages, --title-contains, or --older-than-days)"
        );
    }

    if (filter.is_active() || filter.project.is_some()) && (!ids.is_empty() || source_id.is_some())
    {
        bail!(
            "session filters and --project cannot be combined with --id, --ids-file, or --source-id"
        );
    }

    let mut seeds = Vec::new();
    let mut failures = Vec::new();

    if filter.is_active() {
        let project = filter.project.as_deref().map(str::trim);
        let listed = cli.list_sessions(project, source)?;
        let matched_ids = filter_listed_sessions(&listed, filter, now_ms())?;
        for id in matched_ids {
            match cli.show_by_id(&id) {
                Ok(info) => seeds.push(info),
                Err(error) if continue_on_error => {
                    eprintln!("failed [resolve] {id}: {error}");
                    failures.push(BatchFailure {
                        session_id: id,
                        source: None,
                        source_id: None,
                        stage: "resolve",
                        error: format!("{error:#}"),
                    });
                }
                Err(error) => return Err(error),
            }
        }
        let targets = if seeds.is_empty() {
            Vec::new()
        } else {
            expand_targets_with_loader(
                seeds,
                include_children,
                continue_on_error,
                &mut failures,
                |id| cli.show_by_id(id),
            )?
        };
        return Ok(ResolvedTargets { targets, failures });
    }

    for id in ids {
        let trimmed = id.trim();
        if trimmed.is_empty() {
            bail!("--id requires a non-empty Recall session id");
        }
        match cli.show_by_id(trimmed) {
            Ok(info) => seeds.push(info),
            Err(error) if continue_on_error => {
                eprintln!("failed [resolve] {trimmed}: {error}");
                failures.push(BatchFailure {
                    session_id: trimmed.to_string(),
                    source: None,
                    source_id: None,
                    stage: "resolve",
                    error: format!("{error:#}"),
                });
            }
            Err(error) => return Err(error),
        }
    }
    match (source, source_id) {
        (Some(src), Some(sid)) => match cli.show_by_source(src, sid) {
            Ok(info) => seeds.push(info),
            Err(error) if continue_on_error => {
                eprintln!("failed [resolve] {src} {sid}: {error}");
                failures.push(BatchFailure {
                    session_id: format!("{src}:{sid}"),
                    source: Some(src.to_string()),
                    source_id: Some(sid.to_string()),
                    stage: "resolve",
                    error: format!("{error:#}"),
                });
            }
            Err(error) => return Err(error),
        },
        (Some(_), None) | (None, Some(_)) => {
            bail!("--source and --source-id must be provided together");
        }
        (None, None) => {}
    }

    if seeds.is_empty() && failures.is_empty() {
        bail!(
            "missing session selector: pass --id, --ids-file, --source with --source-id, --forgotten, or a filter (--max-messages, --title-contains, --older-than-days)"
        );
    }

    let targets = if seeds.is_empty() {
        Vec::new()
    } else {
        expand_targets_with_loader(
            seeds,
            include_children,
            continue_on_error,
            &mut failures,
            |id| cli.show_by_id(id),
        )?
    };
    Ok(ResolvedTargets { targets, failures })
}

pub fn plan_session(
    session: &SessionInfo,
    mode: DeleteMode,
    include_children: bool,
) -> Result<DeletePlan> {
    if mode == DeleteMode::IndexOnly || session.is_import || !session.native_bound {
        return Ok(DeletePlan {
            mode: DeleteMode::IndexOnly,
            native_roots: Vec::new(),
            native_command: None,
            native_already_missing: false,
        });
    }

    if !include_children && session.source == "opencode" && !session.children.is_empty() {
        bail!(
            "refusing --no-children for OpenCode session {} because `opencode session delete` deletes {} child session(s) natively",
            session.id,
            session.children.len()
        );
    }

    let native_command = adapters::delete_command_for(&session.source, &session.source_id)?;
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

fn check_overlapping_plans(planned: &[(&TargetEntry, DeletePlan)]) -> Result<()> {
    let mut seen: Vec<(PathBuf, String)> = Vec::new();
    for (target, plan) in planned {
        for root in &plan.native_roots {
            let canon = fs::canonicalize(root).unwrap_or_else(|_| root.clone());
            for (existing_path, existing_id) in &seen {
                if canon == *existing_path
                    || canon.starts_with(existing_path)
                    || existing_path.starts_with(&canon)
                {
                    bail!(
                        "overlapping native deletion paths between {} and {}: {} vs {}",
                        existing_id,
                        target.session.id,
                        existing_path.display(),
                        canon.display()
                    );
                }
            }
            seen.push((canon, target.session.id.clone()));
        }
    }
    Ok(())
}

pub fn forgotten_target_has_local_native_data(session: &SessionInfo) -> Result<bool> {
    let native_command = adapters::delete_command_for(&session.source, &session.source_id)?;
    let native_roots = adapters::native_roots_for_session(session)?;
    match session.source.as_str() {
        "codex" => {
            Ok(!native_roots.is_empty()
                || adapters::codex_session_index_has_id(&session.source_id)?)
        }
        "opencode" => adapters::opencode_forgotten_session_present(&session.source_id),
        _ => Ok(!native_roots.is_empty() || native_command.is_some()),
    }
}

fn build_children_map(targets: &[TargetEntry]) -> HashMap<String, Vec<String>> {
    let mut children_by_id: HashMap<String, Vec<String>> = HashMap::new();
    for target in targets {
        let entry = children_by_id.entry(target.session.id.clone()).or_default();
        for child in &target.session.children {
            if !entry.contains(&child.id) {
                entry.push(child.id.clone());
            }
        }
        if let Some(parent_id) = &target.parent_session_id {
            let parent_entry = children_by_id.entry(parent_id.clone()).or_default();
            if !parent_entry.contains(&target.session.id) {
                parent_entry.push(target.session.id.clone());
            }
        }
    }
    children_by_id
}

fn first_failed_descendant(
    session_id: &str,
    children_by_id: &HashMap<String, Vec<String>>,
    failed_ids: &HashSet<String>,
) -> Option<String> {
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    visited.insert(session_id.to_string());
    if let Some(children) = children_by_id.get(session_id) {
        for child in children {
            if visited.insert(child.clone()) {
                queue.push_back(child.as_str());
            }
        }
    }
    while let Some(current) = queue.pop_front() {
        if failed_ids.contains(current) {
            return Some(current.to_string());
        }
        if let Some(children) = children_by_id.get(current) {
            for child in children {
                if visited.insert(child.clone()) {
                    queue.push_back(child.as_str());
                }
            }
        }
    }
    None
}

pub fn execute_batch(
    cli: &RecallCli,
    targets: &[TargetEntry],
    prior_failures: &[BatchFailure],
    mode: DeleteMode,
    include_children: bool,
    dry_run: bool,
    continue_on_error: bool,
) -> Result<BatchReport> {
    let children_by_id = build_children_map(targets);
    let mut failed_ids: HashSet<String> =
        prior_failures.iter().map(|f| f.session_id.clone()).collect();
    let prior_source_keys: HashSet<(&str, &str)> = prior_failures
        .iter()
        .filter_map(|f| Some((f.source.as_deref()?, f.source_id.as_deref()?)))
        .collect();
    if !prior_source_keys.is_empty() {
        for target in targets {
            for child in &target.session.children {
                if !child.source_id.is_empty()
                    && prior_source_keys
                        .contains(&(child.source.as_str(), child.source_id.as_str()))
                {
                    failed_ids.insert(child.id.clone());
                }
            }
        }
    }
    let mut planned: Vec<(&TargetEntry, DeletePlan)> = Vec::with_capacity(targets.len());
    let mut failures = Vec::new();
    for target in targets {
        if continue_on_error
            && let Some(desc_id) =
                first_failed_descendant(&target.session.id, &children_by_id, &failed_ids)
        {
            let msg = format!("skipped because descendant session {desc_id} failed");
            eprintln!(
                "failed [plan] {} {} ({}): {msg}",
                target.session.source, target.session.source_id, target.session.id
            );
            failed_ids.insert(target.session.id.clone());
            failures.push(BatchFailure {
                session_id: target.session.id.clone(),
                source: Some(target.session.source.clone()),
                source_id: Some(target.session.source_id.clone()),
                stage: "plan",
                error: msg,
            });
            continue;
        }
        if target.already_forgotten {
            match forgotten_target_has_local_native_data(&target.session) {
                Ok(false) => {
                    eprintln!(
                        "skipping forgotten {} {}: no local native files found",
                        target.session.source, target.session.source_id
                    );
                    continue;
                }
                Ok(true) => {}
                Err(error) if continue_on_error => {
                    eprintln!(
                        "failed [plan] {} {} ({}): {error}",
                        target.session.source, target.session.source_id, target.session.id
                    );
                    failed_ids.insert(target.session.id.clone());
                    failures.push(BatchFailure {
                        session_id: target.session.id.clone(),
                        source: Some(target.session.source.clone()),
                        source_id: Some(target.session.source_id.clone()),
                        stage: "plan",
                        error: format!("{error:#}"),
                    });
                    continue;
                }
                Err(error) => return Err(error),
            }
        }
        match plan_session(&target.session, mode, include_children) {
            Ok(plan) => planned.push((target, plan)),
            Err(error) if continue_on_error => {
                eprintln!(
                    "failed [plan] {} {} ({}): {error}",
                    target.session.source, target.session.source_id, target.session.id
                );
                failed_ids.insert(target.session.id.clone());
                failures.push(BatchFailure {
                    session_id: target.session.id.clone(),
                    source: Some(target.session.source.clone()),
                    source_id: Some(target.session.source_id.clone()),
                    stage: "plan",
                    error: format!("{error:#}"),
                });
            }
            Err(error) => return Err(error),
        }
    }

    check_overlapping_plans(&planned)?;

    let batch_id = if planned.len() > 1 { Some(format!("batch-{}", now_ms())) } else { None };

    let mut results = Vec::with_capacity(planned.len());
    for (target, plan) in planned {
        if continue_on_error
            && let Some(desc_id) =
                first_failed_descendant(&target.session.id, &children_by_id, &failed_ids)
        {
            let msg = format!("skipped because descendant session {desc_id} failed");
            eprintln!(
                "failed [execute] {} {} ({}): {msg}",
                target.session.source, target.session.source_id, target.session.id
            );
            failed_ids.insert(target.session.id.clone());
            failures.push(BatchFailure {
                session_id: target.session.id.clone(),
                source: Some(target.session.source.clone()),
                source_id: Some(target.session.source_id.clone()),
                stage: "execute",
                error: msg,
            });
            continue;
        }
        match execute_one(cli, target, &plan, dry_run, batch_id.clone()) {
            Ok(res) => results.push(res),
            Err(error) if continue_on_error => {
                eprintln!(
                    "failed [execute] {} {} ({}): {error}",
                    target.session.source, target.session.source_id, target.session.id
                );
                failed_ids.insert(target.session.id.clone());
                failures.push(BatchFailure {
                    session_id: target.session.id.clone(),
                    source: Some(target.session.source.clone()),
                    source_id: Some(target.session.source_id.clone()),
                    stage: "execute",
                    error: format!("{error:#}"),
                });
            }
            Err(error) => return Err(error),
        }
    }
    Ok(BatchReport { results, failures })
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

    let backup_kind = if session.source == "opencode" {
        BackupKind::Opencode
    } else if target.already_forgotten {
        BackupKind::AlreadyForgotten
    } else {
        BackupKind::Normal
    };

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
            target.depth,
            backup_kind,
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
    let mut native_command_started = false;
    let mut rollback_failed = false;

    let native_op: Result<()> = (|| {
        if plan.native_already_missing {
            if let Some(dir) = &prepared_trash {
                trash_dir_out = Some(dir.to_string_lossy().into_owned());
            }
            if session.source == "codex" {
                adapters::prune_codex_session_index(&session.source_id)?;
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
            native_command_started = true;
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
                if fs::symlink_metadata(root).is_ok() {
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
            match trash::move_roots_to_trash(&plan.native_roots, dir) {
                Ok(moved) => {
                    trash_dir_out = Some(dir.to_string_lossy().into_owned());
                    moved_trash = Some(moved);
                    return Ok(());
                }
                Err(move_err) => {
                    rollback_failed = move_err.rollback_failed;
                    return Err(move_err.error);
                }
            }
        }

        for root in &plan.native_roots {
            remove_path(root)
                .with_context(|| format!("failed to permanently delete {}", root.display()))?;
        }
        Ok(())
    })();

    if let Err(error) = native_op {
        if let Some(moved) = &moved_trash {
            if let Err(rb_err) = trash::rollback_trash_move(moved) {
                return Err(anyhow::anyhow!(
                    "{error}; rollback failed: {rb_err}; preserved trash backup at {}",
                    moved.dir.display()
                ));
            }
            return Err(error);
        }
        if let Some(dir) = &prepared_trash {
            if native_command_started || rollback_failed {
                return Err(anyhow::anyhow!(
                    "{error}; preserved trash backup at {}",
                    dir.display()
                ));
            }
            let _ = fs::remove_dir_all(dir);
        }
        return Err(error);
    }

    if !target.already_forgotten
        && let Err(error) = cli.forget_ids(std::slice::from_ref(&session.id))
    {
        if let Some(moved) = &moved_trash {
            if let Err(rb_err) = trash::rollback_trash_move(moved) {
                return Err(anyhow::anyhow!(
                    "{error}; rollback failed: {rb_err}; preserved trash backup at {}",
                    moved.dir.display()
                ));
            }
            return Err(error);
        }
        if let Some(dir) = &prepared_trash {
            return Err(anyhow::anyhow!("{error}; preserved trash backup at {}", dir.display()));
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
