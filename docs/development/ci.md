# Continuous integration

All automation lives in [`.github/workflows/`](../../.github/workflows/). Third-party actions are pinned to commit
SHAs. Dependabot ([`.github/dependabot.yml`](../../.github/dependabot.yml)) proposes updates monthly; packages that
must move together (react with react-dom and their types, vite with its React plugin, axum with axum-extra and the
tower crates) share a group, so a major bump arrives as one pull request per directory.

## `ci.yml`

Runs on every pull request, every push to `master` and on manual dispatch. Pull requests run only the jobs whose
inputs changed; pushes to `master` and manual runs run every job. The single **CI result** job summarises the run:
it fails if any selected job failed or was cancelled. `master` does not require it, because commits pushed by
workflows (dependency hashes, yt-dlp bumps) never start CI on their own; check it before merging.

| Job | Runs when these change | Checks |
| --- | --- | --- |
| Rust | `Cargo.*`, `crates/`, `vendor/readability/` | `cargo fmt --check`, `cargo clippy --all-targets -D warnings`, `cargo test --workspace` |
| Web UI | `apps/web/` | `bun run test`, `bun run build` |
| Chrome extension | `apps/extension/`, `apps/web/src/`, `LICENSE` | typecheck, unit and X browser tests, UI and packaged-extension smoke, ZIP (uploaded as an artifact with UI previews) |
| MCP server | `apps/mcp/`, Rust inputs | typecheck, unit tests, e2e against `archivr-server` and `archivr` built from the same commit |
| Nix build | `flake.*`, `deploy/nixos/`, `vendor/twitter/`, Rust inputs, `apps/web/` | `nix flake check --no-build`, `nix build .#archivr-all` (x86_64-linux) |
| SingleFile guard | `vendor/singlefile-guard/`, `flake.*` | Guarded SingleFile runner fixtures against Chromium (x86_64-linux) |
| Docker image | `Dockerfile`, `.dockerignore` (and every push to `master`) | `docker build` without push |
| Docs links | any `*.md` | offline relative-link and anchor check (lychee) |
| Workflow lint | `.github/` | actionlint |

A change to `ci.yml` itself selects every job.

The Nix build restores the Nix store from the GitHub Actions cache (`nix-community/cache-nix-action`). The flake builds
third-party crates in a separate crane derivation, so a pull request that leaves `Cargo.lock` and the `Cargo.toml`
files alone reuses them and compiles only archivr's crates. Only pushes to `master` save a new store cache, keyed on the
flake, Cargo and web lockfiles, and delete the previous one; pull requests restore the latest `master` cache.

The Docker image build reads its layer cache from the GitHub Actions cache; only pushes to `master` export layers.
Pull requests rebuild the image only when `Dockerfile`, `.dockerignore` or `ci.yml` changes; to check the image for
another pull request, comment `/docker` on it (owner, member or collaborator) or run the manual **Docker image**
workflow on its branch (`gh workflow run docker-image.yml --ref <branch>`). Both reuse master's layer cache and export
nothing; the PR comment workflow replies with the run link.

To reproduce a job locally, run its commands from the module directory; [CONTRIBUTING](../../CONTRIBUTING.md#checks)
lists them.

## Other workflows

| Workflow | Trigger | Effect |
| --- | --- | --- |
| `release-extension.yml` | tag `extension-vX.Y.Z` | Verifies the tag matches `manifest.json` and `package.json`, runs the full extension suite and drafts a GitHub release with the ZIP. See the [extension release checklist](../../apps/extension/docs/release.md). |
| `update-frontend-deps-hash.yml` | pull request or push to `master` touching `apps/web/bun.lock` or `apps/web/package.json`; manual | Recomputes the per-system `frontendDepsHash` values in `flake.nix` on native runners, commits changed values to the triggering branch (a same-repository PR branch or `master`) and dispatches `ci.yml` for that commit. |
| `update-ytdlp.yml` | weekly (Monday 06:00 UTC); manual | Bumps the pinned yt-dlp release in `flake.nix` and opens a PR. |
| `docker-image.yml` | manual; `/docker` comment on a pull request | Builds the Docker image on demand without pushing, reusing master's layer cache. |
| `labeler.yml` | pull request from a branch of this repository, opened or updated | Applies `area/*` labels from [`.github/labeler.yml`](../../.github/labeler.yml). |
