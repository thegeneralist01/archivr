# Documentation

Repository-wide documentation. Each module also documents itself in its own `README.md` and `docs/`.

## User guide

| Page | Covers |
| --- | --- |
| [Getting started](guide/getting-started.md) | Run with Nix or Docker, create the owner account |
| [Capturing content](guide/capturing.md) | Supported inputs, playlists and channels, quality, subtitles, local transcription, text notes, deep links |
| [Configuration](guide/configuration.md) | Server TOML config and every `ARCHIVR_*` environment variable, including LLM providers |
| [Storage and recovery](guide/storage.md) | Local/remote/tiered storage, directory/SFTP/S3 backends, encryption, backups and fresh-machine restore |
| [Moving an archive between instances](guide/transfer.md) | Whole-store export/import bundles, direct instance-to-instance transfer, date/collection/tag/visibility/ID options |
| [yt-dlp and Deno](guide/yt-dlp.md) | Keeping yt-dlp and its JS runtime current, troubleshooting |
| [Deployment](guide/deployment.md) | Security, NixOS module, Docker |
| [Search](guide/search.md) | What search matches (contents, transcripts, summaries), filters, highlights |
| [Keyboard shortcuts](guide/keyboard.md) | Vim-style navigation of the web UI |
| [Phones, tablets and the app](guide/mobile.md) | Compact layout, touch gestures, installing the app, sharing to archivr, offline |
| [Chrome extension](../apps/extension/docs/usage.md) | Pairing a server and capturing from the browser |
| [MCP server](../apps/mcp/README.md) | Connecting MCP clients, toolsets and the tool catalogue |

## Architecture

- [Overview](architecture/overview.md) — modules, data flows, summaries, yt-dlp lifecycle, where to edit
- [Chrome extension architecture](../apps/extension/docs/architecture.md)
- [MCP API contract](../apps/mcp/docs/api-contract.md)

## Development

- [Contributing](../CONTRIBUTING.md) — setup, per-module checks, review rules
- [Cross-module changes](development/cross-module-changes.md) — impact review for behavior, API, UI and permission changes
- [Continuous integration](development/ci.md) — CI jobs, path filters and automation workflows
- [Design records](design/README.md) — dated specs and plans

## Branding

[`branding/`](branding/) holds the logo, banner and favicon assets and the [style guide](branding/style-guide.html).
