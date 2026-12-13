# Contributing

Archivr is one repository with four modules: the Rust workspace in `crates/`, the web UI in `apps/web`, the Chrome
extension in `apps/extension` and the MCP server in `apps/mcp`. The [architecture overview](docs/architecture/overview.md)
explains where behavior lives; each module's `README.md` covers its own setup.

Use issues for reproducible bugs and focused proposals. Report vulnerabilities privately as described in
[SECURITY.md](SECURITY.md). Never put cookies, tokens, credential files or private archive content in an issue, PR,
test fixture or commit.

## Development environment

- **Rust** (edition 2024) and **Bun 1.3.14**. `nix develop` provides the runtime tools captures need (`yt-dlp`, Deno,
  `uv`, Python with `twitter-api-client`); Chromium, `single-file` and `ffmpeg` are also needed for full captures.
- Each Bun app has its own lockfile: run `bun install` inside `apps/web`, `apps/extension` and `apps/mcp`. Use Bun for
  dependency changes so `bun.lock` stays current.
- The extension builds the shared Capture dialog from `apps/web/src`; no separate checkout is needed.
- To run the server from source, build the web UI once (`bun run build` in `apps/web`), then
  `cargo run -p archivr-server -- path/to/archivr-server.toml`.

## Checks

CI runs these per module and only for modules whose inputs changed ([CI reference](docs/development/ci.md)). Run the
ones for the modules you touched before asking for review.

| Module | Directory | Commands |
| --- | --- | --- |
| Rust | repo root | `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings`, `cargo test --workspace --locked` |
| Web UI | `apps/web` | `bun run test`, `bun run build` |
| Chrome extension | `apps/extension` | `bun run typecheck`, `bun run test:all`, `bun run test:ui`, `bun run zip` (needs `bunx playwright install chromium` once) |
| MCP server | `apps/mcp` | `bun run typecheck`, `bun run test`, `bun run test:e2e` (after `cargo build -p archivr-server -p archivr-cli`) |

The extension's browser tests and build share `dist/`; do not run them concurrently. A change to `apps/web/src` that
touches the Capture dialog, its helpers or `styles.css` also needs the extension checks.

## Changes and review

- Keep changes focused. Describe the problem, the resulting behavior, the checks actually run and known limitations;
  the PR template asks for each.
- Before starting and before finishing a user-facing or API change, complete the
  [cross-module change checklist](docs/development/cross-module-changes.md). Companion changes to other modules land
  in the same PR.
- Add regression coverage for changed routing, permissions, ownership, job lifecycle, pairing or dialog state. For
  documentation-only edits, check links and commands instead.
- Document permission, storage, API and compatibility changes where users read them: the [user guide](docs/README.md#user-guide),
  the extension's [`PRIVACY.md`](apps/extension/PRIVACY.md) and [`CHANGELOG.md`](apps/extension/CHANGELOG.md), or the
  MCP [tool catalogue](apps/mcp/README.md).
- Write a dated design record in [`docs/design/`](docs/design/README.md) before a large feature.
- Generated bundles, screenshots, browser profiles, ZIPs and `crates/archivr-server/static/` stay out of Git.
  The root `.gitignore` is an allowlist: a new top-level path must be added there to be tracked.

## Dependencies and generated hashes

- Rust dependencies go in `[workspace.dependencies]` of the root `Cargo.toml` and are referenced with `workspace = true`.
- A change to `apps/web/bun.lock` or `apps/web/package.json` invalidates the per-system `frontendDepsHash` values in
  `flake.nix`. On a pull request from a branch of this repository (and on `master`), the **Update frontend deps
  hash** workflow commits the new values to the branch and dispatches CI; the Nix job fails until then.
  By hand: run `nix build .#frontend-deps --rebuild 2>&1 | grep "got:"` on each system and paste the hash.
- The yt-dlp pin in `flake.nix` is bumped weekly by the **Update yt-dlp** workflow; keep the Dockerfile's pip pin in
  step when you change it by hand ([yt-dlp guide](docs/guide/yt-dlp.md)).

## Releases

The Chrome extension is released by pushing an `extension-vX.Y.Z` tag; see the
[extension release checklist](apps/extension/docs/release.md). The server, CLI and MCP server are consumed from
source, Nix or the Docker image and have no release workflow.

Coding agents follow [AGENTS.md](AGENTS.md) and the module guides it links.
