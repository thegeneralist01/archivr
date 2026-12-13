# Cross-module changes

The server, web UI, Chrome extension and MCP server form one product. A change to behavior, an API contract, a capture
option or default, shared UI, permissions, documentation or branding usually affects more than one module. This
checklist is the review for those changes; it applies to agent work and direct commits as well as pull requests.

Because every module lives in this repository, a change and its companion changes land in **one pull request** and are
verified by the same CI run. There is no cross-repository pinning or release ordering to coordinate.

## Record the impact

Copy this table into the task or pull request (the PR template already contains it) at the start of the work and
revisit it before calling the change complete. A module marked **No** needs a reason.

| Module | Affected? | Change, or reason not affected |
| --- | --- | --- |
| Server, core and CLI (`crates/`) | | |
| Web UI (`apps/web`) | | |
| Chrome extension (`apps/extension`) | | |
| MCP server (`apps/mcp`) | | |
| Deployment and docs (`deploy/`, `docs/`) | | |

Equivalent capability is the goal where a module's role makes it appropriate. The extension does not need every
administrative or local-file feature; the MCP server does not need a visual control. State an intentional gap rather
than adding a misleading control or tool.

## Questions per module

- **Server, core and CLI.** Do core behavior, request and response shapes, defaults or CLI flags change? Are
  authorization, entry visibility and persistence correct? A new `ARCHIVR_*` variable goes into
  `crates/archivr-server/src/effective_config.rs` (`ENV_VARS`).
- **Web UI.** Does the UI expose the behavior? The Capture dialog and its helpers in `apps/web/src` are also bundled
  by the extension, so a change there must keep both apps' tests green.
- **Chrome extension.** Does the shared Capture dialog show the behavior, and does the service worker's explicit request
  allowlist forward the new field? A visible control alone does not prove the request reaches the server. Check
  browser permissions, privacy boundaries ([`PRIVACY.md`](../../apps/extension/PRIVACY.md)) and the
  [UI consistency spec](../../apps/extension/docs/ui-consistency.md).
- **MCP server.** Can an MCP client express the operation through the right tool? Check input validation, request
  forwarding, response schema, role and read-only behavior, tool descriptions, the README tool catalogue and an e2e
  scenario. The e2e suite cross-checks the server's admin routes against its own route table and fails on drift.
- **Deployment and docs.** A config schema change must reach `deploy/docker/config.example.toml`,
  `deploy/nixos/archivr-server.nix`, `flake.nix`, the `Dockerfile` and the [user guide](../README.md#user-guide).
- **Across modules.** Do names, defaults, error messages, help text and documentation still describe the same
  capability? Visual identity starts from [`docs/branding/`](../branding/).

## Breaking API changes

Released extension builds and configured MCP clients keep talking to newer servers. For a breaking contract, accept the
old and new shapes during a transition, update every in-repo client in the same pull request, and remove the old
shape only after released clients have moved.
