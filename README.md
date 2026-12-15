# recall-delete

Official session delete and trash extension for [Recall](https://github.com/samzong/Recall).

This repository is initialized as the extension host for source-native session deletion and trash management. Recall Core stays read-only toward external coding agent storage, while `recall-delete` owns source-file deletion, trash staging, and restore workflows.

## Invocation from Recall Core

Once installed with `recall ext install delete`, Recall Core forwards these commands directly to `recall-delete` and sets `RECALL_BIN` to the active `recall` executable:

- `recall session delete [args...]` invokes `recall-delete delete [args...]`
- `recall session trash [args...]` invokes `recall-delete trash [args...]`

Users can also invoke `recall delete ...` through standard Recall extension dispatch.

## Recall Core CLI Protocol

All index reads and writes must go through `RECALL_BIN`. Do not open `recall.db` directly.

1. **Inspect sessions before deleting**
   - `RECALL_BIN session show --id <id> --format json`
   - `RECALL_BIN session list --project all --format json`
   - Check `session.native_bound` and `session.is_import`. Only delete local native agent files when `native_bound` is `true` and `is_import` is `false`.
2. **Export a backup before removing a session**
   - `RECALL_BIN session export --id <id> --format jsonl --output <trash-record.jsonl>`
   - Export schema v7 records preserve messages, usage, events, topology, and `local_only` team retraction state.
3. **Remove from the local index and prevent re-indexing**
   - `RECALL_BIN session forget --id <id> --format json`
   - Purges the local index row and writes `ignored_native_sessions` and/or `ignored_sync_ids` tombstones so `recall sync`, `recall sync --session`, `recall import`, and `recall remote sync` do not re-add the session.
   - `RECALL_BIN session forget --list --format json` lists current forgotten tombstones.
4. **Restore from trash**
   - Move any trashed native source files back to their original paths first.
   - Call `RECALL_BIN session unforget --restore-from <trash-record.jsonl> --format json`.
   - Recall Core attempts a controlled native single-session scan first (`restored_mode: "native"`, bypassing `sync_window`), and falls back to an index-only restore (`restored_mode: "index_only"`) when native files are absent, preserving the original session id, remote sync identities, and `local_only` retraction state.

## Status

This repository currently contains the `0.1.0` extension skeleton, manifest contract, CI gate, and 5-target release workflow. Source-adapter deletion and trash storage implementation will be contributed next.

## License

MIT
