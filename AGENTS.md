# Repository Guidelines

## Project Overview

archivr is a self-hosted archival tool that captures and preserves digital content — YouTube/Twitter/Instagram/TikTok/Reddit posts, arbitrary URLs, full web pages (via SingleFile + Chromium, optionally through a Freedium mirror for paywalled articles), pasted text and local files — into self-contained, SQLite-backed archive directories with blob deduplication, hierarchical tags, collections, LLM summaries and role-based auth.

This is a monorepo. Each module has its own `AGENTS.md`; **read the module's guide before editing it**, and the [architecture overview](docs/architecture/overview.md) before a structural change.

| Module | Path | Stack | Guide |
|---|---|---|---|
| Core, server, CLI | `crates/archivr-{core,server,cli}` | Rust 2024 workspace | [crates/AGENTS.md](crates/AGENTS.md) |
| Web UI | `apps/web` | React + Vite (JSX), Bun | [apps/web/AGENTS.md](apps/web/AGENTS.md) |
| Chrome extension | `apps/extension` | MV3, TypeScript + React, Bun | [apps/extension/AGENTS.md](apps/extension/AGENTS.md) |
| MCP server | `apps/mcp` | TypeScript, Bun, MCP SDK | [apps/mcp/AGENTS.md](apps/mcp/AGENTS.md) |

**Core owns truth; everything else is an adapter.** New archive behavior starts in `archivr-core`, is exposed by `archivr-server`, then reaches the web UI, extension and MCP server. The extension and MCP server are API clients; the server stays the authority for validation and access control.

## Cross-module changes

For user-facing behavior, API contracts, capture options, shared UI, permissions, docs, or branding, use the [cross-module change checklist](docs/development/cross-module-changes.md) before implementation and again before reporting completion. Record each module's applicability, action or reason, and verification. Companion changes land in the same change: an API change and the extension/MCP updates it requires are one PR, verified by one CI run. This applies to direct agent work as well as PRs.

The extension bundles the Capture dialog, helpers and `styles.css` from `apps/web/src`; a change there must keep both `apps/web` and `apps/extension` green.

## Layout

|Path|Purpose|
|---|---|
|`crates/`|Rust workspace: `archivr-core` (domain), `archivr-server` (Axum API, auth, static UI), `archivr-cli` (`archivr` binary)|
|`apps/web/`|Web UI; `bun run build` writes `crates/archivr-server/static/` (generated, never committed or hand-edited)|
|`apps/extension/`|Chrome extension|
|`apps/mcp/`|MCP server (stdio)|
|`vendor/`|`twitter/` — vendored Twitter scraper the server shells out to (don't refactor casually); `readability/` — Mozilla `Readability.js`, embedded by `downloader/singlefile.rs`|
|`deploy/`|`docker/config.example.toml` (server config schema), `nixos/archivr-server.nix` (NixOS module `services.archivr-server`)|
|`docs/`|`guide/` (users), `architecture/`, `development/`, `design/` (dated design records), `branding/`; index in `docs/README.md`|
|`.github/`|CI (`workflows/ci.yml`), release, dependency and labeling automation, templates; see [docs/development/ci.md](docs/development/ci.md)|
|`flake.nix`, `Dockerfile`, `docker-compose.yml`|Build and deployment entry points|

## Commands

```bash
# Rust (repo root)
cargo test --workspace
cargo fmt --all && cargo clippy --workspace --all-targets -- -D warnings

# Each Bun app (from apps/web, apps/extension or apps/mcp)
bun install
bun run test          # plus: typecheck (extension, mcp), test:all / test:ui (extension), test:e2e (mcp)

# Nix and Docker
nix develop           # devshell: yt-dlp, deno, nushell, uv, twitter-api-client
nix build .#archivr-server   # also .#archivr-cli, .#archivr-all; builds the web UI automatically
docker compose up -d  # port 8080; config in ./config/archivr-server.toml (see deploy/docker/config.example.toml)
```

[CONTRIBUTING.md](CONTRIBUTING.md#checks) lists the full check set per module; CI runs the same commands.

## Repository conventions

- **Version control**: the repo is JJ-backed (colocated Git). Prefer `jj`; avoid mutating `git` commands.
- **Allowlist `.gitignore`**: the root `.gitignore` is default-deny. A new top-level file or directory is invisible to Git until it is allowed there. Module directories have no `.gitignore` of their own.
- **One toolchain per stack**: Rust deps go in `[workspace.dependencies]` of the root `Cargo.toml` (referenced with `workspace = true`); clippy settings in `[workspace.lints]`. Each Bun app keeps its own `package.json` and `bun.lock`; use `bun`, never npm/yarn. A change to `apps/web/bun.lock` or `package.json` also needs new `frontendDepsHash` values in `flake.nix` (the `Update frontend deps hash` workflow opens that PR).
- **CI**: `.github/workflows/ci.yml` runs path-filtered jobs per module and a single `CI result` gate; a new module or a new input to an existing one must be added to its path filters.
- **Docs**: a module documents itself in its own `README.md` and `docs/`; repo-wide docs live in `docs/`. Do not duplicate content across files; link instead. Write a dated design record in `docs/design/` (`YYYY-MM-DD-topic.md`) before a large feature. `docs/superpowers/` is ignored agent scratch space.
- **Secrets**: `testing/creds.txt` (untracked, local) holds real tokens — never read, commit, or print it. `.env*`, `creds.txt` and `credentials.json` are ignored everywhere.

## Testing

Tests are colocated with code in every module: Rust `#[cfg(test)]` modules (no `tests/` dir), `*.test.jsx` in `apps/web/src`, `tests/` in the extension, `test/unit` and `test/e2e` in the MCP server. The MCP e2e suite runs a real `archivr-server` built from this repo and cross-checks its admin routes against the server source. Module guides describe test locks, fixtures and limits.
