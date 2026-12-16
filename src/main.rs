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
const MIN_RECALL: &str = "1.1.0-rc.2";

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
    #[command(about = "List, restore, or empty deleted sessions in the trash")]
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
    #[arg(long, help = "Delete native files for sessions already forgotten in Recall")]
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
    #[command(about = "Permanently remove trashed sessions")]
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
            let targets = resolve_targets(
                &recall,
                &args.ids,
                args.source.as_deref(),
                args.source_id.as_deref(),
                args.forgotten,
                !args.no_children,
            )?;
            let results = execute_batch(&recall, &targets, mode, args.dry_run)?;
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
            None => bail!("missing trash subcommand; use list, restore, or empty"),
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
    use super::*;
    use crate::adapters::{
        claude_session_roots_under, codex_session_roots_under, droid_session_roots_under,
        omp_session_roots_under, pi_session_roots_under, prune_codex_session_index_under,
    };
    use crate::recall_cli::parse_session_show;

    #[test]
    fn manifest_matches_package_and_protocol_contract() {
        let manifest = manifest_json();
        assert_eq!(manifest["name"], "delete");
        assert_eq!(manifest["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(manifest["protocol"], 2);
        assert_eq!(manifest["min_recall"], "1.1.0-rc.2");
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

        let trash_cli = Cli::try_parse_from(["recall-delete", "trash", "list", "--format", "json"])
            .expect("trash list subcommand");
        assert!(matches!(
            trash_cli.command,
            Some(Command::Trash(TrashArgs { command: Some(TrashCommand::List { .. }) }))
        ));
    }

    #[test]
    fn parse_session_show_extracts_children_deepest_first() {
        let payload = json!({
            "session": {
                "id": "parent-1",
                "source": "claude-code",
                "source_id": "11111111-1111-4111-8111-111111111111",
                "title": "Parent",
                "is_import": false,
                "native_bound": true,
                "locations": [
                    { "source_file_path": "/tmp/parent.jsonl" }
                ],
                "topology": {
                    "children": [
                        {
                            "id": "child-1",
                            "source": "claude-code",
                            "source_id": "agent-1",
                            "relation": "subagent"
                        }
                    ]
                }
            },
            "related": [
                {
                    "id": "grandchild-1",
                    "source": "claude-code",
                    "source_id": "agent-2",
                    "parent_id": "child-1",
                    "depth": 2,
                    "relation": "subagent"
                },
                {
                    "id": "child-1",
                    "source": "claude-code",
                    "source_id": "agent-1",
                    "parent_id": "parent-1",
                    "depth": 1,
                    "relation": "subagent"
                }
            ]
        });
        let info = parse_session_show(&payload).expect("parsed show");
        assert_eq!(info.source_file_path.as_deref(), Some("/tmp/parent.jsonl"));
        assert_eq!(info.children.len(), 2);
        assert_eq!(info.children[0].id, "grandchild-1");
        assert_eq!(info.children[1].id, "child-1");
    }

    #[test]
    fn claude_roots_collect_transcript_and_sidecars() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let claude_dir = tmp.path().join(".claude");
        let proj = claude_dir.join("projects").join("demo");
        fs::create_dir_all(&proj).expect("mkdir");
        let sid = "22222222-2222-4222-8222-222222222222";
        let transcript = proj.join(format!("{sid}.jsonl"));
        let artifact = proj.join(sid);
        fs::write(&transcript, "{}\n").expect("write");
        fs::create_dir_all(&artifact).expect("mkdir artifact");

        let roots =
            claude_session_roots_under(sid, Some(&transcript), &[claude_dir]).expect("roots");
        assert_eq!(roots.len(), 2);
    }

    #[test]
    fn codex_roots_and_index_pruning_work() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let codex_dir = tmp.path().join(".codex");
        let sessions = codex_dir.join("sessions").join("2026").join("12").join("16");
        fs::create_dir_all(&sessions).expect("mkdir");
        let sid = "33333333-3333-4333-8333-333333333333";
        let rollout = sessions.join(format!("rollout-2026-12-16-{sid}.jsonl"));
        fs::write(&rollout, "{}\n").expect("write");
        let index_path = codex_dir.join("session_index.jsonl");
        let line1 = serde_json::to_string(&json!({"id": sid})).expect("json");
        let line2 = serde_json::to_string(&json!({"id": "keep-me"})).expect("json");
        fs::write(&index_path, format!("{line1}\n{line2}\n")).expect("write index");

        let roots = codex_session_roots_under(None, sid, &[codex_dir.join("sessions")])
            .expect("codex roots");
        assert_eq!(roots, vec![rollout]);

        prune_codex_session_index_under(&codex_dir, sid).expect("prune");
        let after = fs::read_to_string(&index_path).expect("read index");
        assert!(!after.contains(sid));
        assert!(after.contains("keep-me"));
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

        let omp_root = tmp.path().join(".omp");
        let omp_sessions = omp_root.join("agent").join("sessions").join("proj");
        fs::create_dir_all(&omp_sessions).expect("mkdir omp");
        let omp_id = "55555555-5555-4555-8555-555555555555";
        let omp_file = omp_sessions.join(format!("2026_{omp_id}.jsonl"));
        let omp_art = omp_file.with_extension("");
        let omp_hdr =
            serde_json::to_string(&json!({"type": "session", "id": omp_id})).expect("json");
        fs::write(&omp_file, format!("{omp_hdr}\n")).expect("write omp");
        fs::create_dir_all(&omp_art).expect("mkdir omp art");
        let omp_roots = omp_session_roots_under(None, omp_id, &omp_root).expect("omp roots");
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
}
