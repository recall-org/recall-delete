# recall-delete

Official session delete and trash extension for [Recall](https://github.com/recall-org/Recall).

This repository hosts source-native session deletion and trash management. Recall Core stays read-only toward external coding agent storage, while `recall-delete` owns source-file deletion, trash staging, and restore workflows.

## Invocation from Recall Core

Once installed with `recall ext install delete`, Recall Core forwards these commands directly to `recall-delete` and sets `RECALL_BIN` to the active `recall` executable:

- `recall session delete [args...]` invokes `recall-delete delete [args...]`
- `recall session trash [args...]` invokes `recall-delete trash [args...]`

Users can also invoke `recall delete ...` through standard Recall extension dispatch.

## Commands

- `recall-delete delete [--id <id>...] [--ids-file <path>] [--source <src> --source-id <sid>] [--max-messages <n>] [--title-contains <text>...] [--older-than-days <days>] [--project <scope>] [--forgotten [--source <src> [--source-id <sid>]]] [--no-children] [--permanent | --index-only] [--dry-run] [--continue-on-error] [--format text|json]`
- `recall-delete trash list [--format text|json]`
- `recall-delete trash restore <entry> [--batch] [--format text|json]`
- `recall-delete trash purge <entry> --yes [--format text|json]`
- `recall-delete trash empty --yes [--format text|json]`

## Recall Core CLI Protocol

All index reads and writes go through `RECALL_BIN`. `recall-delete` never opens `recall.db` directly and requires Recall `1.2.0` or later (`protocol = 2`, `min_recall = "1.2.0"`).

1. **Inspect sessions before deleting**
   - `RECALL_BIN session show --id <id> --format json`
   - `RECALL_BIN session list --project all --format json`
   - Requires explicit boolean `session.native_bound` and `session.is_import`. Only deletes local native agent files when `native_bound` is `true` and `is_import` is `false`.
2. **Export a backup before removing a session**
   - `RECALL_BIN session export --id <id> --format jsonl --output <trash-record.jsonl>`
   - Export schema v7 records preserve messages, usage, events, topology, and `local_only` team retraction state.
3. **Remove from the local index and prevent re-indexing**
   - `RECALL_BIN session forget --id <id> --format json`
   - Purges the local index row and writes `ignored_native_sessions` and/or `ignored_sync_ids` tombstones so `recall sync`, `recall sync --session`, `recall import`, and `recall remote sync` do not re-add the session.
   - `RECALL_BIN session forget --list --format json` lists current forgotten tombstones.
4. **Restore from trash**
   - Confines restore destinations to trusted source roots, verifies all expected backups exist, and copies trashed native source files back before removing the trash entry.
   - Calls `RECALL_BIN session unforget --restore-from <trash-record.jsonl> --format json` for normal entries (and preserves tombstones by default for `already_forgotten` entries).

## Status

Implements the protocol-v2 `delete` and `trash` CLI (`list`, `restore`, `purge`, `empty`), recursive parent-subagent cascade handling, trusted-root file adapters (`claude-code`, `codex`, `pi`, `omp`, `droid`, `opencode`, `gemini-cli`, `antigravity`, `antigravity-cli`, `cline`, `roo`, `deepseek-harness`, `kimi-code`), and `min_recall = "1.2.0"`.

## License

MIT
