# End-to-end tests

These tests start an `archivr-server` in a temp directory and drive the MCP server over real
stdio (`StdioClientTransport`, command `bun run src/index.ts`). Only text and local-file captures
are used: there are no network captures.

Build the binaries from the repository root, then run the suite from `apps/mcp/`:

```sh
cargo build -p archivr-server -p archivr-cli
cd apps/mcp
bun install
bun run test:e2e
```

`bun run test:e2e` defaults `ARCHIVR_SERVER_BIN` to `../../target/debug/archivr-server`
and `ARCHIVR_CLI_BIN` to `../../target/debug/archivr`. It fails fast if either binary is not
executable. Rebuild after server changes so the suite exercises the current source.

Override either path to test another build:

```sh
ARCHIVR_SERVER_BIN=/absolute/path/to/archivr-server \
ARCHIVR_CLI_BIN=/absolute/path/to/archivr \
bun run test:e2e
```

`bun run test` runs only the unit tests.

What the harness (`harness.ts`) does per suite: `archivr init` an archive, write a TOML registry,
pick a free port, spawn the server with a clean environment (only `PATH`, `HOME`, `ARCHIVR_BIND`,
`ARCHIVR_STATE_DIR`; server output goes to a log file in the temp dir), poll `/health`, run
`/api/auth/setup`, create admin/admin2/user/user2/guest accounts (the guest has only the `guest`
role) and mint a Bearer token for each. Logins use a spoofed `X-Forwarded-For` per call so the
per-IP login rate limit never trips. Teardown is SIGTERM plus removal of the temp dir.

`Evidence` records every REST body and everything the MCP servers print; `assertNoLeaks`
(`leaks.ts`) greps it for `session_uid` cookie values, token and password hashes read from the
auth sqlite, and registered secrets.

Suites: `tools-and-entries` (tool lists per role, capture, file guards, tags, collections, summaries),
`admin-and-credentials` (user lifecycle, tokens, sessions, expiry), `settings-and-jobs` (settings,
effective-config redaction, archive info, jobs and runs scoping), `isolation` (role isolation and
an admin-route cross-check against `crates/archivr-server/src` in this repository). The cross-check
fails when a server admin route is missing from the test route table.
