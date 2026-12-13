# Rust workspace

| Crate | Output | Role |
| --- | --- | --- |
| `archivr-core` | library | Archive truth: capture orchestration, downloaders, SQLite schema and queries, blob store, summaries, transcription |
| `archivr-server` | `archivr-server` binary | Axum HTTP API, auth, mounted-archive registry; serves the web UI from `archivr-server/static` |
| `archivr-cli` | `archivr` binary | `init`, `archive`, `yt-dlp status` / `yt-dlp update` |

`archivr-core` is synchronous; the server is the only async boundary. The CLI and server are adapters over core.
The [architecture overview](../docs/architecture/overview.md) describes data flows and where to edit.

## Develop

From the repository root:

```sh
cargo build
cargo test --workspace
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo run -p archivr-cli -- init ./my-archive --name "My Archive"
cargo run -p archivr-server -- path/to/archivr-server.toml
```

The server serves `crates/archivr-server/static/`, which `bun run build` in [`apps/web`](../apps/web/README.md)
produces; set `ARCHIVR_STATIC_DIR` to serve another directory. Captures shell out to external tools resolved through
`ARCHIVR_*` variables ([configuration](../docs/guide/configuration.md)); `nix develop` provides most of them.

Agent-facing conventions, important files and test locks are in [AGENTS.md](AGENTS.md).
