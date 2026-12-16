mod adapters;
mod delete;
mod fs_ops;
mod recall_cli;
mod trash;

use std::fs;
use std::path::PathBuf;

use anyhow::{Result, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
use serde_json::{Value, json};

use crate::delete::{DeleteMode, execute_batch, resolve_targets};
use crate::recall_cli::RecallCli;

const EXTENSION_NAME: &str = "delete";
const PROTOCOL_VERSION: u32 = 2;
const MIN_RECALL: &str = "1.1.0-rc.3";

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum OutputFormat {
    Text,
    Json,
}

#[derive(Parser)]
#[command(
    name = "recall-delete",
    about = "Delete local coding sessions safely and manage the Recall trash",
    version
)]
struct Cli {
    #[arg(long = "recall-extension-manifest", hide = true)]
    print_manifest: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    #[command(about = "Delete one or more Recall sessions")]
    Delete(DeleteArgs),
    #[command(about = "List, restore, purge, or empty deleted sessions in the trash")]
    Trash(TrashArgs),
}

#[derive(Args)]
struct DeleteArgs {
    #[arg(long = "id", help = "Recall session id; may be repeated")]
    ids: Vec<String>,
    #[arg(long, help = "File containing newline-delimited session ids")]
    ids_file: Option<PathBuf>,
    #[arg(long, help = "Source id or label")]
    source: Option<String>,
    #[arg(long, help = "Source-native session id")]
    source_id: Option<String>,
    #[arg(
        long,
        conflicts_with_all = ["ids", "ids_file"],
        help = "Delete native files for sessions already forgotten in Recall"
    )]
    forgotten: bool,
    #[arg(long, help = "Do not cascade delete child subagent sessions")]
    no_children: bool,
    #[arg(
        long,
        conflicts_with = "index_only",
        help = "Permanently delete native session data instead of moving to trash"
    )]
    permanent: bool,
    #[arg(
        long,
        conflicts_with = "permanent",
        help = "Forget only the Recall index entry and leave native files untouched"
    )]
    index_only: bool,
    #[arg(long, help = "Show what would be deleted without changing anything")]
    dry_run: bool,
    #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
    format: OutputFormat,
}

#[derive(Args)]
struct TrashArgs {
    #[command(subcommand)]
    command: Option<TrashCommand>,
}

#[derive(Subcommand)]
enum TrashCommand {
    #[command(about = "List trashed sessions")]
    List {
        #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
        format: OutputFormat,
    },
    #[command(about = "Restore one trashed session or an entire deleted batch")]
    Restore {
        #[arg(help = "Trash entry name from recall session trash list")]
        entry: String,
        #[arg(long, help = "Restore all sessions sharing the same delete batch")]
        batch: bool,
        #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
        format: OutputFormat,
    },
    #[command(about = "Permanently remove one trashed session")]
    Purge {
        #[arg(help = "Trash entry name from recall session trash list")]
        entry: String,
        #[arg(long, help = "Confirm permanent removal of the trash entry")]
        yes: bool,
        #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
        format: OutputFormat,
    },
    #[command(about = "Permanently remove all trashed sessions")]
    Empty {
        #[arg(long, help = "Confirm permanent removal of all trash entries")]
        yes: bool,
        #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
        format: OutputFormat,
    },
}

fn manifest_json() -> Value {
    json!({
        "name": EXTENSION_NAME,
        "version": env!("CARGO_PKG_VERSION"),
        "protocol": PROTOCOL_VERSION,
        "min_recall": MIN_RECALL,
    })
}

fn run(cli: Cli) -> Result<()> {
    if cli.print_manifest {
        println!("{}", serde_json::to_string(&manifest_json())?);
        return Ok(());
    }
    let recall = RecallCli::from_env();
    match cli.command {
        None => bail!("no command given; run recall session delete --help"),
        Some(Command::Delete(mut args)) => {
            if args.forgotten && (!args.ids.is_empty() || args.ids_file.is_some()) {
                bail!("--forgotten cannot be combined with --id or --ids-file");
            }
            if let Some(path) = args.ids_file.take() {
                let content = fs::read_to_string(&path)?;
                args.ids.extend(
                    content
                        .lines()
                        .map(str::trim)
                        .filter(|line| !line.is_empty() && !line.starts_with('#'))
                        .map(String::from),
                );
            }
            let mode = if args.index_only {
                DeleteMode::IndexOnly
            } else if args.permanent {
                DeleteMode::Permanent
            } else {
                DeleteMode::Trash
            };
            let include_children = !args.no_children;
            let targets = resolve_targets(
                &recall,
                &args.ids,
                args.source.as_deref(),
                args.source_id.as_deref(),
                args.forgotten,
                include_children,
            )?;
            let results = execute_batch(&recall, &targets, mode, include_children, args.dry_run)?;
            match args.format {
                OutputFormat::Json => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "dry_run": args.dry_run,
                            "count": results.len(),
                            "results": results,
                        }))?
                    );
                }
                OutputFormat::Text => {
                    if results.is_empty() {
                        println!("No sessions to delete.");
                    } else {
                        for item in &results {
                            let prefix = if args.dry_run { "would delete" } else { "deleted" };
                            let extra = item
                                .trash_dir
                                .as_deref()
                                .map(|dir| format!(" (trash: {dir})"))
                                .unwrap_or_default();
                            println!(
                                "{prefix} [{}] {} {} ({}){extra}",
                                item.mode, item.source, item.source_id, item.session_id
                            );
                        }
                    }
                }
            }
            Ok(())
        }
        Some(Command::Trash(args)) => match args.command {
            None => bail!("missing trash subcommand; use list, restore, purge, or empty"),
            Some(TrashCommand::List { format }) => {
                let entries = trash::list_trash()?;
                match format {
                    OutputFormat::Json => {
                        println!("{}", serde_json::to_string_pretty(&entries)?);
                    }
                    OutputFormat::Text => {
                        if entries.is_empty() {
                            println!("Trash is empty.");
                        } else {
                            for entry in &entries {
                                let batch = entry
                                    .batch_id
                                    .as_deref()
                                    .map(|b| format!(" [{b}]"))
                                    .unwrap_or_default();
                                println!(
                                    "{}  {}  {}{batch}",
                                    entry.name, entry.source, entry.source_id
                                );
                            }
                        }
                    }
                }
                Ok(())
            }
            Some(TrashCommand::Restore { entry, batch, format }) => {
                let restored = trash::restore_trash(&recall, &entry, batch)?;
                match format {
                    OutputFormat::Json => {
                        println!("{}", serde_json::to_string_pretty(&restored)?);
                    }
                    OutputFormat::Text => {
                        for item in &restored {
                            println!(
                                "restored {} {} (mode={})",
                                item.source,
                                item.source_id,
                                item.restored_mode.as_deref().unwrap_or("unknown")
                            );
                        }
                    }
                }
                Ok(())
            }
            Some(TrashCommand::Purge { entry, yes, format }) => {
                if !yes {
                    bail!("pass --yes to confirm permanent removal of trash entry {entry}");
                }
                let purged = trash::purge_trash(&entry)?;
                match format {
                    OutputFormat::Json => {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({
                                "purged": purged.name,
                                "source": purged.source,
                                "source_id": purged.source_id,
                            }))?
                        );
                    }
                    OutputFormat::Text => {
                        println!(
                            "Purged trash entry {} ({} {}).",
                            purged.name, purged.source, purged.source_id
                        );
                    }
                }
                Ok(())
            }
            Some(TrashCommand::Empty { yes, format }) => {
                if !yes {
                    bail!("pass --yes to confirm permanent removal of all trash entries");
                }
                let removed = trash::empty_trash()?;
                match format {
                    OutputFormat::Json => {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({ "removed": removed }))?
                        );
                    }
                    OutputFormat::Text => {
                        println!("Removed {removed} trash entries.");
                    }
                }
                Ok(())
            }
        },
    }
}

fn main() -> Result<()> {
    run(Cli::parse())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::adapters::{
        antigravity_session_roots_under, claude_session_roots_under, cline_roo_roots_under,
        codex_session_roots_under, decode_deepseek_id, deepseek_session_roots_under,
        delete_command_for, droid_session_roots_under, gemini_session_roots_under,
        kimi_session_roots_under, omp_session_roots_under, pi_session_roots_under,
        prune_codex_session_index_under, restore_codex_session_index_under,
    };
    use crate::delete::{expand_targets_with_loader, filter_forgotten_entries, plan_session};
    use crate::recall_cli::{ForgottenNativeEntry, SessionInfo, parse_session_show};
    use crate::trash::{
        BackupKind, TrashEntry, empty_trash_under, list_trash_under, move_roots_to_trash,
        purge_trash_under, restore_single_entry_with_roots, sort_restore_entries_top_down,
        trash_path_for_root, write_manifest,
    };

    #[test]
    fn manifest_matches_package_and_protocol_contract() {
        let manifest = manifest_json();
        assert_eq!(manifest["name"], "delete");
        assert_eq!(manifest["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(manifest["protocol"], 2);
        assert_eq!(manifest["min_recall"], "1.1.0-rc.3");
    }

    #[test]
    fn cli_parses_manifest_delete_and_trash_commands() {
        let manifest_cli = Cli::try_parse_from(["recall-delete", "--recall-extension-manifest"])
            .expect("manifest flag");
        assert!(manifest_cli.print_manifest);

        let delete_cli = Cli::try_parse_from([
            "recall-delete",
            "delete",
            "--id",
            "sess-1",
            "--id",
            "sess-2",
            "--dry-run",
            "--format",
            "json",
        ])
        .expect("delete subcommand");
        assert!(matches!(delete_cli.command, Some(Command::Delete(_))));

        assert!(
            Cli::try_parse_from(["recall-delete", "delete", "--forgotten", "--id", "sess-1"])
                .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "recall-delete",
                "delete",
                "--forgotten",
                "--ids-file",
                "ids.txt"
            ])
            .is_err()
        );

        let trash_cli = Cli::try_parse_from(["recall-delete", "trash", "list", "--format", "json"])
            .expect("trash list subcommand");
        assert!(matches!(
            trash_cli.command,
            Some(Command::Trash(TrashArgs { command: Some(TrashCommand::List { .. }) }))
        ));

        let purge_cli = Cli::try_parse_from([
            "recall-delete",
            "trash",
            "purge",
            "entry-1",
            "--yes",
            "--format",
            "json",
        ])
        .expect("trash purge subcommand");
        assert!(matches!(
            purge_cli.command,
            Some(Command::Trash(TrashArgs { command: Some(TrashCommand::Purge { .. }) }))
        ));
    }

    #[test]
    fn parse_session_show_requires_binding_fields_ignores_locations_and_related() {
        let missing_native = json!({
            "session": {
                "id": "p1",
                "source": "claude-code",
                "source_id": "11111111-1111-4111-8111-111111111111",
                "is_import": false
            }
        });
        assert!(parse_session_show(&missing_native).is_err());

        let missing_import = json!({
            "session": {
                "id": "p1",
                "source": "claude-code",
                "source_id": "11111111-1111-4111-8111-111111111111",
                "native_bound": true
            }
        });
        assert!(parse_session_show(&missing_import).is_err());

        let payload = json!({
            "session": {
                "id": "parent-1",
                "source": "claude-code",
                "source_id": "11111111-1111-4111-8111-111111111111",
                "title": "Parent",
                "is_import": false,
                "native_bound": true,
                "source_file_path": null,
                "locations": [
                    { "source_file_path": "/other-host/parent.jsonl" }
                ],
                "topology": {
                    "children": [
                        {
                            "id": "child-1",
                            "source": "claude-code",
                            "source_id": "agent-1",
                            "relation": "spawn"
                        },
                        {
                            "id": "child-2",
                            "source": "claude-code",
                            "source_id": "agent-2",
                            "relation": "fork"
                        }
                    ]
                }
            },
            "related": [
                {
                    "id": "peer-1",
                    "source": "claude-code",
                    "source_id": "peer-sid",
                    "parent_id": "parent-1",
                    "depth": 1,
                    "relation": "peer"
                },
                {
                    "id": "sibling-1",
                    "source": "claude-code",
                    "source_id": "sib-sid",
                    "parent_id": "root-0",
                    "depth": 1,
                    "relation": "spawn"
                }
            ]
        });
        let info = parse_session_show(&payload).expect("parsed show");
        assert_eq!(info.source_file_path, None);
        assert_eq!(info.children.len(), 2);
        let child_ids: Vec<&str> = info.children.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(child_ids, vec!["child-1", "child-2"]);
        assert!(!child_ids.contains(&"peer-1"));
        assert!(!child_ids.contains(&"sibling-1"));
    }

    #[test]
    fn expand_targets_walks_topology_children_recursively_deepest_first() {
        let parent = parse_session_show(&json!({
            "session": {
                "id": "parent",
                "source": "claude-code",
                "source_id": "11111111-1111-4111-8111-111111111111",
                "is_import": false,
                "native_bound": true,
                "source_file_path": null,
                "topology": { "children": [{ "id": "child", "relation": "spawn" }] }
            }
        }))
        .expect("parent");
        let child = parse_session_show(&json!({
            "session": {
                "id": "child",
                "source": "claude-code",
                "source_id": "agent-child",
                "is_import": false,
                "native_bound": true,
                "source_file_path": null,
                "topology": { "children": [{ "id": "grandchild", "relation": "fork" }] }
            }
        }))
        .expect("child");
        let grandchild = parse_session_show(&json!({
            "session": {
                "id": "grandchild",
                "source": "claude-code",
                "source_id": "agent-grandchild",
                "is_import": false,
                "native_bound": true,
                "source_file_path": null,
                "topology": { "children": [{ "id": "parent", "relation": "spawn" }] }
            }
        }))
        .expect("grandchild");

        let mut store = HashMap::new();
        store.insert("child".to_string(), child);
        store.insert("grandchild".to_string(), grandchild);

        let targets = expand_targets_with_loader(vec![parent], true, |id| {
            store.get(id).cloned().ok_or_else(|| anyhow::anyhow!("not found: {id}"))
        })
        .expect("expanded");
        let ids: Vec<&str> = targets.iter().map(|t| t.session.id.as_str()).collect();
        assert_eq!(ids, vec!["grandchild", "child", "parent"]);
        assert_eq!(targets[0].depth, 2);
        assert_eq!(targets[1].depth, 1);
        assert_eq!(targets[2].depth, 0);
    }

    #[test]
    fn delete_command_validation_rejects_bad_ids() {
        assert!(delete_command_for("codex", "not-a-uuid").is_err());
        assert!(delete_command_for("codex", "-flag").is_err());
        let cmd = delete_command_for("codex", "11111111-1111-4111-8111-111111111111")
            .expect("valid codex")
            .expect("some cmd");
        assert_ne!(cmd.program.to_ascii_lowercase(), "cmd.exe");
        assert!(delete_command_for("opencode", "-inject").is_err());
        assert!(delete_command_for("opencode", "bad&echo").is_err());
        assert!(delete_command_for("opencode", "ses_abc-123").expect("valid opencode").is_some());
    }

    #[test]
    fn claude_roots_preserve_subagents_dir_and_collect_other_artifacts() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let claude_dir = tmp.path().join(".claude");
        let proj = claude_dir.join("projects").join("demo");
        fs::create_dir_all(&proj).expect("mkdir");
        let sid = "22222222-2222-4222-8222-222222222222";
        let transcript = proj.join(format!("{sid}.jsonl"));
        let artifact = proj.join(sid);
        let subagents_dir = artifact.join("subagents");
        let tool_results_dir = artifact.join("tool-results");
        fs::create_dir_all(&subagents_dir).expect("mkdir subagents");
        fs::create_dir_all(&tool_results_dir).expect("mkdir tool-results");
        fs::write(&transcript, "{}\n").expect("write");
        fs::write(subagents_dir.join("agent-1.jsonl"), "{}\n").expect("write subagent");
        fs::write(tool_results_dir.join("out.txt"), "ok").expect("write tool");

        let roots =
            claude_session_roots_under(sid, Some(&transcript), &[claude_dir]).expect("roots");
        assert!(roots.contains(&transcript));
        assert!(roots.contains(&tool_results_dir));
        assert!(!roots.contains(&artifact));
        assert!(!roots.contains(&subagents_dir));
    }

    #[test]
    fn codex_segmented_rollouts_and_index_restore_with_newline_guard() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let codex_dir = tmp.path().join(".codex");
        let sessions = codex_dir.join("sessions").join("2026").join("12").join("16");
        fs::create_dir_all(&sessions).expect("mkdir");
        let sid = "33333333-3333-4333-8333-333333333333";
        let seg = "99999999-9999-4999-8999-999999999999";
        let primary = sessions.join(format!("rollout-2026-12-16-{sid}.jsonl"));
        let segment = sessions.join(format!("rollout-2026-12-16-{sid}_{seg}.jsonl.zst"));
        fs::write(&primary, "{}\n").expect("write primary");
        fs::write(&segment, "zst").expect("write segment");

        let roots = codex_session_roots_under(Some(&primary), sid, &[codex_dir.join("sessions")])
            .expect("codex roots");
        assert_eq!(roots.len(), 2);
        assert!(roots.contains(&primary));
        assert!(roots.contains(&segment));

        let index_path = codex_dir.join("session_index.jsonl");
        let line1 = serde_json::to_string(&json!({"id": sid})).expect("json");
        let line2 = serde_json::to_string(&json!({"id": "keep-me"})).expect("json");
        fs::write(&index_path, format!("{line1}\n{line2}")).expect("write index without newline");

        prune_codex_session_index_under(&codex_dir, sid).expect("prune");
        fs::write(&index_path, &line2).expect("strip trailing newline");
        let trash_dir = tmp.path().join("trash");
        fs::create_dir_all(&trash_dir).expect("mkdir trash");
        fs::write(trash_dir.join("codex-session-index.jsonl"), format!("{line1}\n"))
            .expect("write backup");
        restore_codex_session_index_under(&codex_dir, &trash_dir).expect("restore index");
        let after = fs::read_to_string(&index_path).expect("read index");
        let lines: Vec<&str> = after.lines().collect();
        assert_eq!(lines, vec![line2.as_str(), line1.as_str()]);
    }

    #[test]
    fn trusted_roots_and_layouts_for_kimi_deepseek_cline_roo_antigravity_gemini() {
        let tmp = tempfile::tempdir().expect("tempdir");

        let kimi_sessions = tmp.path().join("kimi-sessions");
        let kimi_dir = kimi_sessions.join("proj").join("session_abc");
        fs::create_dir_all(kimi_dir.join("agents").join("main")).expect("mkdir kimi");
        fs::write(kimi_dir.join("agents").join("main").join("wire.jsonl"), "{}\n").expect("wire");
        fs::write(kimi_dir.join("state.json"), r#"{"id":"kimi-real-id"}"#).expect("state");
        let kimi_roots =
            kimi_session_roots_under("kimi-real-id", std::slice::from_ref(&kimi_sessions))
                .expect("kimi");
        assert_eq!(kimi_roots, vec![kimi_dir]);
        assert!(
            kimi_session_roots_under("outside-id", std::slice::from_ref(&kimi_sessions))
                .expect("kimi miss")
                .is_empty()
        );

        assert_eq!(decode_deepseek_id("session~002Ftest").as_deref(), Some("session/test"));
        let dsh_sessions = tmp.path().join("dsh-sessions");
        let dsh_dir = dsh_sessions.join("proj").join("session~002Ftest");
        fs::create_dir_all(&dsh_dir).expect("mkdir dsh");
        let dsh_file = dsh_dir.join("session.jsonl");
        fs::write(&dsh_file, "{\"type\":\"session\",\"version\":0,\"id\":\"session/test\"}\n")
            .expect("write dsh");
        let dsh_roots =
            deepseek_session_roots_under("session/test", std::slice::from_ref(&dsh_sessions))
                .expect("dsh");
        assert_eq!(dsh_roots, vec![dsh_file]);

        let vscode_tasks = tmp.path().join("Code").join("tasks");
        let cline_task = vscode_tasks.join("task-1");
        fs::create_dir_all(&cline_task).expect("mkdir cline");
        fs::write(cline_task.join("ui_messages.json"), "[]").expect("write ui_messages");
        let cline_roots =
            cline_roo_roots_under("cline", "task-1", std::slice::from_ref(&vscode_tasks), &[])
                .expect("cline");
        assert_eq!(cline_roots, vec![cline_task]);
        assert!(
            cline_roo_roots_under("cline", "../escape", std::slice::from_ref(&vscode_tasks), &[])
                .expect("cline reject")
                .is_empty()
        );
        let roo_tasks = tmp.path().join("Roo").join("tasks");
        let roo_task = roo_tasks.join("roo-1");
        fs::create_dir_all(&roo_task).expect("mkdir roo");
        fs::write(roo_task.join("api_conversation_history.json"), "[]").expect("write roo");
        let roo_roots =
            cline_roo_roots_under("roo", "roo-1", std::slice::from_ref(&roo_tasks), &[])
                .expect("roo");
        assert_eq!(roo_roots, vec![roo_task]);

        let agy_cli_dir = tmp.path().join("antigravity-cli");
        let agy_uuid = "77777777-7777-4777-8777-777777777777";
        fs::create_dir_all(agy_cli_dir.join("conversations")).expect("mkdir agy");
        let agy_db = agy_cli_dir.join("conversations").join(format!("{agy_uuid}.db"));
        let agy_meta = agy_cli_dir.join("conversations").join(format!("{agy_uuid}.meta"));
        fs::write(&agy_db, "db").expect("db");
        fs::write(&agy_meta, "meta").expect("meta");
        let agy_roots = antigravity_session_roots_under(
            "antigravity-cli",
            agy_uuid,
            std::slice::from_ref(&agy_cli_dir),
        )
        .expect("agy");
        assert_eq!(agy_roots.len(), 2);
        assert!(agy_roots.contains(&agy_db));
        assert!(agy_roots.contains(&agy_meta));

        let gemini_home = tmp.path().join("gemini-home");
        let chats_dir = gemini_home.join("proj").join("chats");
        fs::create_dir_all(&chats_dir).expect("mkdir chats");
        let gemini_jsonl = chats_dir.join("chat-log.jsonl");
        fs::write(
            &gemini_jsonl,
            "{\"sessionId\":\"old\"}\n{\"$set\":{\"sessionId\":\"gem-final-id\"}}\n",
        )
        .expect("write gemini");
        let gemini_roots =
            gemini_session_roots_under("gem-final-id", std::slice::from_ref(&gemini_home))
                .expect("gemini");
        assert_eq!(gemini_roots, vec![gemini_jsonl]);
        assert!(
            gemini_session_roots_under("chat", std::slice::from_ref(&gemini_home))
                .expect("no substring match")
                .is_empty()
        );
    }

    #[test]
    fn forgotten_filter_opencode_no_children_and_three_level_batch_restore_order() {
        let entries = vec![
            ForgottenNativeEntry {
                source: "pi".to_string(),
                source_id: "sid-1".to_string(),
                ignored_at: 1,
            },
            ForgottenNativeEntry {
                source: "pi".to_string(),
                source_id: "sid-2".to_string(),
                ignored_at: 2,
            },
        ];
        assert!(filter_forgotten_entries(entries.clone(), None, Some("sid-1")).is_err());
        let filtered =
            filter_forgotten_entries(entries, Some("pi"), Some("sid-2")).expect("filtered");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].session.source_id, "sid-2");

        let opencode_parent = parse_session_show(&json!({
            "session": {
                "id": "oc-1",
                "source": "opencode",
                "source_id": "ses_123",
                "is_import": false,
                "native_bound": true,
                "source_file_path": null,
                "topology": { "children": [{ "id": "oc-child", "relation": "spawn" }] }
            }
        }))
        .expect("opencode");
        assert!(plan_session(&opencode_parent, DeleteMode::Trash, false).is_err());

        let mut batch_entries = vec![
            TrashEntry {
                name: "3-grandchild".to_string(),
                recall_session_id: "gc".to_string(),
                source: "claude-code".to_string(),
                source_id: "gc".to_string(),
                deleted_at_ms: 100,
                dir: PathBuf::from("gc"),
                parent_session_id: Some("c".to_string()),
                batch_id: Some("b1".to_string()),
                depth: 2,
                backup_kind: BackupKind::Normal,
            },
            TrashEntry {
                name: "2-child".to_string(),
                recall_session_id: "c".to_string(),
                source: "claude-code".to_string(),
                source_id: "c".to_string(),
                deleted_at_ms: 200,
                dir: PathBuf::from("c"),
                parent_session_id: Some("p".to_string()),
                batch_id: Some("b1".to_string()),
                depth: 1,
                backup_kind: BackupKind::Normal,
            },
            TrashEntry {
                name: "1-parent".to_string(),
                recall_session_id: "p".to_string(),
                source: "claude-code".to_string(),
                source_id: "p".to_string(),
                deleted_at_ms: 300,
                dir: PathBuf::from("p"),
                parent_session_id: None,
                batch_id: Some("b1".to_string()),
                depth: 0,
                backup_kind: BackupKind::Normal,
            },
        ];
        sort_restore_entries_top_down(&mut batch_entries);
        let order: Vec<&str> = batch_entries.iter().map(|e| e.recall_session_id.as_str()).collect();
        assert_eq!(order, vec!["p", "c", "gc"]);
    }

    #[test]
    fn trash_empty_and_purge_safety_and_restore_confinement() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let trash_root = tmp.path().join("trash");
        fs::create_dir_all(&trash_root).expect("mkdir trash");

        let unknown_dir = trash_root.join("unrelated-user-folder");
        fs::create_dir_all(&unknown_dir).expect("mkdir unknown");
        fs::write(unknown_dir.join("keep.txt"), "important").expect("write keep");

        let valid_dir = trash_root.join("1000-pi-sid1");
        fs::create_dir_all(&valid_dir).expect("mkdir valid");
        let session = SessionInfo {
            id: "s1".to_string(),
            source: "pi".to_string(),
            source_id: "sid1".to_string(),
            title: String::new(),
            is_import: false,
            native_bound: true,
            source_file_path: None,
            children: Vec::new(),
        };
        write_manifest(
            &session,
            &[],
            &valid_dir,
            1000,
            None,
            None,
            None,
            0,
            BackupKind::AlreadyForgotten,
        )
        .expect("manifest");

        assert!(purge_trash_under(&trash_root, "../escape").is_err());
        assert_eq!(list_trash_under(&trash_root).expect("list").len(), 1);
        let removed = empty_trash_under(&trash_root).expect("empty");
        assert_eq!(removed, 1);
        assert!(unknown_dir.is_dir());
        assert!(unknown_dir.join("keep.txt").is_file());

        let trusted = tmp.path().join("trusted-pi");
        fs::create_dir_all(&trusted).expect("mkdir trusted");
        let outside = tmp.path().join("outside.jsonl");
        let bad_trash = trash_root.join("2000-pi-sid2");
        fs::create_dir_all(&bad_trash).expect("mkdir bad trash");
        let backup_file = trash_path_for_root(&bad_trash, 0, &outside);
        fs::write(&backup_file, "{}\n").expect("write backup");
        write_manifest(
            &session,
            std::slice::from_ref(&outside),
            &bad_trash,
            2000,
            None,
            None,
            None,
            0,
            BackupKind::AlreadyForgotten,
        )
        .expect("manifest");
        let entry = TrashEntry {
            name: "2000-pi-sid2".to_string(),
            recall_session_id: "s1".to_string(),
            source: "pi".to_string(),
            source_id: "sid1".to_string(),
            deleted_at_ms: 2000,
            dir: bad_trash.clone(),
            parent_session_id: None,
            batch_id: None,
            depth: 0,
            backup_kind: BackupKind::AlreadyForgotten,
        };
        let cli = RecallCli::from_env();
        assert!(
            restore_single_entry_with_roots(&cli, &entry, std::slice::from_ref(&trusted)).is_err()
        );
        assert!(bad_trash.is_dir());

        let missing_src = tmp.path().join("does-not-exist.jsonl");
        let existing_src = tmp.path().join("exists.jsonl");
        fs::write(&existing_src, "{}\n").expect("write");
        let move_trash_dir = tmp.path().join("move-trash");
        fs::create_dir_all(&move_trash_dir).expect("mkdir move trash");
        let move_err = move_roots_to_trash(&[existing_src.clone(), missing_src], &move_trash_dir)
            .expect_err("should fail");
        assert!(!move_err.rollback_failed);
        assert!(existing_src.is_file());
    }

    #[test]
    fn pi_omp_and_droid_roots_validate_headers() {
        let tmp = tempfile::tempdir().expect("tempdir");

        let pi_sessions = tmp.path().join("pi-sessions");
        fs::create_dir_all(&pi_sessions).expect("mkdir pi");
        let pi_id = "44444444-4444-4444-8444-444444444444";
        let pi_file = pi_sessions.join(format!("2026_{pi_id}.jsonl"));
        let pi_hdr = serde_json::to_string(&json!({"type": "session", "id": pi_id})).expect("json");
        fs::write(&pi_file, format!("{pi_hdr}\n")).expect("write pi");
        let pi_roots = pi_session_roots_under(None, pi_id, &[pi_sessions]).expect("pi roots");
        assert_eq!(pi_roots, vec![pi_file]);

        let omp_sessions = tmp.path().join("omp-sessions").join("proj");
        fs::create_dir_all(&omp_sessions).expect("mkdir omp");
        let omp_id = "55555555-5555-4555-8555-555555555555";
        let omp_file = omp_sessions.join(format!("2026_{omp_id}.jsonl"));
        let omp_art = omp_file.with_extension("");
        let omp_hdr =
            serde_json::to_string(&json!({"type": "session", "id": omp_id})).expect("json");
        fs::write(&omp_file, format!("{omp_hdr}\n")).expect("write omp");
        fs::create_dir_all(&omp_art).expect("mkdir omp art");
        let omp_roots = omp_session_roots_under(None, omp_id, &[tmp.path().join("omp-sessions")])
            .expect("omp roots");
        assert_eq!(omp_roots.len(), 2);

        let droid_root = tmp.path().join("droid-sessions");
        let droid_proj = droid_root.join("proj");
        fs::create_dir_all(&droid_proj).expect("mkdir droid");
        let droid_id = "66666666-6666-4666-8666-666666666666";
        let droid_file = droid_proj.join(format!("{droid_id}.jsonl"));
        let droid_settings = droid_proj.join(format!("{droid_id}.settings.json"));
        let droid_hdr =
            serde_json::to_string(&json!({"type": "session_start", "id": droid_id})).expect("json");
        fs::write(&droid_file, format!("{droid_hdr}\n")).expect("write droid");
        fs::write(&droid_settings, "{}\n").expect("write settings");
        let droid_roots = droid_session_roots_under(droid_id, &droid_root).expect("droid roots");
        assert_eq!(droid_roots.len(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn internal_relative_symlink_round_trips_and_dangling_restore_target_fails() {
        use std::os::unix::fs::symlink;
        use std::path::Path;

        use crate::fs_ops::copy_path;

        let tmp = tempfile::tempdir().expect("tempdir");
        let src_dir = tmp.path().join("src-session");
        fs::create_dir_all(src_dir.join("sub")).expect("mkdir");
        fs::write(src_dir.join("sub").join("data.txt"), "hello").expect("write");
        symlink(Path::new("sub/data.txt"), src_dir.join("link.txt")).expect("symlink");

        let dst_dir = tmp.path().join("dst-session");
        copy_path(&src_dir, &dst_dir).expect("round-trip internal symlink");
        assert!(
            fs::symlink_metadata(dst_dir.join("link.txt")).expect("meta").file_type().is_symlink()
        );
        assert_eq!(fs::read_to_string(dst_dir.join("link.txt")).expect("read"), "hello");

        let escaping_dir = tmp.path().join("esc-session");
        fs::create_dir_all(&escaping_dir).expect("mkdir");
        symlink(Path::new("../../outside"), escaping_dir.join("bad-link")).expect("symlink");
        assert!(copy_path(&escaping_dir, &tmp.path().join("esc-dst")).is_err());

        let trusted = tmp.path().join("trusted");
        fs::create_dir_all(&trusted).expect("mkdir trusted");
        let dangling = trusted.join("target.jsonl");
        symlink(Path::new("/nonexistent/target"), &dangling).expect("dangling");
        let trash_dir = tmp.path().join("trash-dangling");
        fs::create_dir_all(&trash_dir).expect("mkdir trash");
        fs::write(trash_path_for_root(&trash_dir, 0, &dangling), "{}\n").expect("backup");
        let session = SessionInfo {
            id: "s-dang".to_string(),
            source: "pi".to_string(),
            source_id: "sid-dang".to_string(),
            title: String::new(),
            is_import: false,
            native_bound: true,
            source_file_path: None,
            children: Vec::new(),
        };
        write_manifest(
            &session,
            std::slice::from_ref(&dangling),
            &trash_dir,
            3000,
            None,
            None,
            None,
            0,
            BackupKind::AlreadyForgotten,
        )
        .expect("manifest");
        let entry = TrashEntry {
            name: "trash-dangling".to_string(),
            recall_session_id: "s-dang".to_string(),
            source: "pi".to_string(),
            source_id: "sid-dang".to_string(),
            deleted_at_ms: 3000,
            dir: trash_dir,
            parent_session_id: None,
            batch_id: None,
            depth: 0,
            backup_kind: BackupKind::AlreadyForgotten,
        };
        let cli = RecallCli::from_env();
        assert!(restore_single_entry_with_roots(&cli, &entry, &[trusted]).is_err());
    }
}
