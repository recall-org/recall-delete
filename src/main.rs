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

use crate::delete::{DeleteMode, ResolveRequest, SessionFilter, execute_batch, resolve_targets};
use crate::recall_cli::RecallCli;

const EXTENSION_NAME: &str = "delete";
const PROTOCOL_VERSION: u32 = 2;
const MIN_RECALL: &str = "1.2.0";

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
        conflicts_with_all = ["ids", "ids_file", "max_messages", "title_contains", "older_than_days", "project"],
        help = "Delete native files for sessions already forgotten in Recall"
    )]
    forgotten: bool,
    #[arg(
        long,
        conflicts_with_all = ["ids", "ids_file", "source_id", "forgotten"],
        help = "Match local sessions with message_count <= N"
    )]
    max_messages: Option<u64>,
    #[arg(
        long,
        conflicts_with_all = ["ids", "ids_file", "source_id", "forgotten"],
        help = "Match local sessions whose title contains TEXT (case-insensitive; repeatable)"
    )]
    title_contains: Vec<String>,
    #[arg(
        long,
        conflicts_with_all = ["ids", "ids_file", "source_id", "forgotten"],
        help = "Match local sessions whose last activity is older than DAYS"
    )]
    older_than_days: Option<u64>,
    #[arg(
        long,
        conflicts_with_all = ["ids", "ids_file", "source_id", "forgotten"],
        help = "Project scope for filter queries (path, owner/repo, URL, or all; omitted scopes to current directory)"
    )]
    project: Option<String>,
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
    #[arg(long, help = "Continue deleting remaining sessions when one target fails")]
    continue_on_error: bool,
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
        "capabilities": {
            "session_trash": 1,
        },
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
            let filter = SessionFilter {
                project: args.project,
                max_messages: args.max_messages,
                title_contains: args.title_contains,
                older_than_days: args.older_than_days,
            };
            let resolved = resolve_targets(
                &recall,
                &ResolveRequest {
                    ids: &args.ids,
                    source: args.source.as_deref(),
                    source_id: args.source_id.as_deref(),
                    forgotten: args.forgotten,
                    filter: &filter,
                    include_children,
                    continue_on_error: args.continue_on_error,
                },
            )?;
            let mut report = execute_batch(
                &recall,
                &resolved.targets,
                &resolved.failures,
                mode,
                include_children,
                args.dry_run,
                args.continue_on_error,
            )?;
            let mut failures = resolved.failures;
            failures.append(&mut report.failures);
            let results = report.results;
            match args.format {
                OutputFormat::Json => {
                    let payload = if failures.is_empty() {
                        json!({
                            "dry_run": args.dry_run,
                            "count": results.len(),
                            "results": results,
                        })
                    } else {
                        json!({
                            "dry_run": args.dry_run,
                            "count": results.len(),
                            "results": results,
                            "failed_count": failures.len(),
                            "failures": failures,
                        })
                    };
                    println!("{}", serde_json::to_string_pretty(&payload)?);
                }
                OutputFormat::Text => {
                    if results.is_empty() && failures.is_empty() {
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
                        if !failures.is_empty() {
                            eprintln!(
                                "batch summary: {} succeeded, {} failed",
                                results.len(),
                                failures.len()
                            );
                        }
                    }
                }
            }
            if !failures.is_empty() {
                bail!("{} session(s) failed during batch delete", failures.len());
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
mod tests;
