use std::ffi::OsString;

use anyhow::{Result, bail};
use clap::{Args, Parser, Subcommand};
use serde_json::{Value, json};

const EXTENSION_NAME: &str = "delete";
const PROTOCOL_VERSION: u32 = 2;
const MIN_RECALL: &str = "1.1.0-rc.2";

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
    Delete(PassthroughArgs),
    #[command(about = "List, restore, or empty deleted sessions in the trash")]
    Trash(TrashArgs),
}

#[derive(Args)]
struct PassthroughArgs {
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    args: Vec<OsString>,
}

#[derive(Args)]
struct TrashArgs {
    #[command(subcommand)]
    command: Option<TrashCommand>,
}

#[derive(Subcommand)]
enum TrashCommand {
    #[command(about = "List trashed sessions")]
    List,
    #[command(about = "Restore trashed sessions")]
    Restore(PassthroughArgs),
    #[command(about = "Permanently remove trashed sessions")]
    Empty(PassthroughArgs),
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
    match cli.command {
        None => bail!("no command given; run `recall session delete --help`"),
        Some(Command::Delete(args)) => {
            let _ = args.args;
            bail!(
                "recall-delete is initialized as a skeleton repository; session deletion implementation is not yet released"
            )
        }
        Some(Command::Trash(args)) => {
            let _ = args.command;
            bail!(
                "recall-delete is initialized as a skeleton repository; trash management implementation is not yet released"
            )
        }
    }
}

fn main() -> Result<()> {
    run(Cli::parse())
}

#[cfg(test)]
mod tests {
    use super::*;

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

        let delete_cli = Cli::try_parse_from(["recall-delete", "delete", "--id", "sess-1"])
            .expect("delete subcommand");
        assert!(matches!(delete_cli.command, Some(Command::Delete(_))));

        let trash_cli =
            Cli::try_parse_from(["recall-delete", "trash", "list"]).expect("trash list subcommand");
        assert!(matches!(
            trash_cli.command,
            Some(Command::Trash(TrashArgs { command: Some(TrashCommand::List) }))
        ));
    }
}
