# Security policy

## Supported versions

Archivr has no long-term-support branches. Security fixes land on `master`; run the latest commit, Docker image or
extension build. The Chrome extension is distributed as an unpacked build from GitHub releases; there is no
browser-store listing.

## Reporting a vulnerability

Report privately through GitHub's
[**Report a vulnerability**](https://github.com/thegeneralist01/archivr/security/advisories/new) form, or contact
[the maintainer](https://github.com/thegeneralist01) through a private channel. Do not disclose an unpatched issue or
real credentials in a public issue.

Include the affected module and version or commit, a minimal sanitized reproduction, expected and actual behavior,
impact, and the file or API boundary involved. Use disposable accounts, tokens and archives. Never attach session
cookies, bearer tokens, credential files, browser profiles or private page content.

Examples of in-scope issues: authentication or role bypass, access to hidden entries or blobs, API-token scope or
expiry bypass, path traversal through capture locators or uploads, credential exposure in logs or responses, the
extension forwarding requests outside its allowlist, and the MCP server acting beyond its configured toolsets or
read-only mode.

## Security models

| Module | Where it is described |
| --- | --- |
| Server (auth, roles, tokens, entry visibility, first-run setup) | [Deployment › Security](docs/guide/deployment.md#security), [architecture overview](docs/architecture/overview.md) |
| Chrome extension (credential ownership, message boundaries, permissions) | [Extension architecture](apps/extension/docs/architecture.md), [Privacy](apps/extension/PRIVACY.md) |
| MCP server (token handling, toolsets, read-only mode, file roots) | [MCP security model](apps/mcp/README.md#security-model) |

The server is the authority for validation and access control; the extension and MCP server are API clients and never
widen what the caller's token may do.
