# Recall Delete

This repository builds `recall-delete`, an official Recall extension for safe session deletion and trash management.
The extension consumes the Recall CLI JSON/JSONL protocol through `RECALL_BIN`.
Recall Core owns the index, synchronization, imports, storage, and migrations.
Do not access `recall.db` or depend on Recall Rust internals.

## Development

Use standalone Cargo commands from this repository:

```sh
cargo audit --file Cargo.lock
cargo fmt --all -- --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
cargo run --locked -- --recall-extension-manifest
cargo run --locked -- --help
```

Use `cargo-audit` 0.22.2.
Keep `Cargo.lock` in Git.
Do not add code comments or documentation comments.
Keep machine output on stdout and diagnostics on stderr.
Use isolated temporary directories for runtime probes.

## Releases

Versions follow SemVer 2.0.0.
Use `-alpha.N`, `-beta.N`, or `-rc.N` for prereleases.
The release workflow accepts a `v<version>` tag that matches `Cargo.toml` and the extension manifest.
The workflow builds five platform archives (`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `x86_64-apple-darwin`, `aarch64-apple-darwin`, and `x86_64-pc-windows-msvc`) and publishes their SHA-256 digests.
After publishing a stable release, run the `catalog-sync.yml` workflow in `recall-org/extensions` with `extension=delete` and the release `tag` to update the catalog.
Do not bump a version, create a tag, or publish a release without explicit authorization.
Keep the extension protocol and minimum Recall version compatible with supported callers.
