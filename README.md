<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/branding/assets/banner-dark.png">
    <img alt="Archivr — Preserve what matters. Forever." src="docs/branding/assets/banner-light.png" width="860">
  </picture>
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-8d3f30?style=flat-square" alt="MIT License"></a>
  <a href="https://github.com/thegeneralist01/archivr/actions/workflows/ci.yml"><img src="https://github.com/thegeneralist01/archivr/actions/workflows/ci.yml/badge.svg?branch=master" alt="CI"></a>
  <img src="https://img.shields.io/badge/rust-2024_edition-b78342?style=flat-square&logo=rust&logoColor=white" alt="Rust 2024">
  <img src="https://img.shields.io/badge/self--hosted-yes-245f72?style=flat-square" alt="Self-hosted">
</p>

Archivr is a self-hosted tool for capturing and preserving digital content — YouTube videos and playlists, tweets and
threads, Instagram, TikTok, web pages, pasted text and local files — into self-contained, locally owned archives.
Content is stored in SQLite with SHA3-256 blob deduplication, hierarchical tags, a browser UI and role-based auth.

## Features

- **Social media** — YouTube (videos, shorts, playlists, channels with sync mode; subtitles saved with each video by default), X/Twitter (tweet and thread JSON + media), Instagram, TikTok, Facebook, Reddit, Snapchat via yt-dlp
- **Web pages** — self-contained HTML snapshots via SingleFile + Chromium; optional Freedium mirror for paywalled articles; reader mode
- **Text notes and local files** — byte-preserving plain-text or Markdown notes; any file from disk via the CLI
- **Deduplication** — immutable, content-addressed blobs; identical files within an archive are stored once
- **Remote and tiered storage** — local disks, SFTP and S3-compatible backends; small-file retention, client-side encryption, database backups and fresh-machine [recovery](docs/guide/storage.md)
- **Tags and search** — hierarchical tag tree and full-text search, including the latest completed summary
- **Multiple archives** — one server mounts any number of archives from a TOML config
- **Role-based auth** — Guest / User / Admin / Owner and custom roles; session cookies and scoped, expiring API tokens; Argon2 passwords
- **Quality selection** — video quality or audio-only per capture, populated by a live metadata probe
- **LLM summaries & transcripts** — manual, regenerable per-entry summaries via the Anthropic API, an OpenAI-compatible API, the `claude` CLI or the `codex` CLI; standalone local transcription (`whisper`, `parakeet`, `phonon2`) for archived video and audio entries with synced WebVTT playback and cue-seeking in the UI
- **Cookie rules** — global, wildcard or regex rules inject cookies into capture requests
- **Browser extension** — capture pages, X posts and threads, YouTube videos and selected text from Chrome
- **MCP server** — let AI clients search, capture and organize an archive through the API

## Repository

| Module | Path | Description |
| --- | --- | --- |
| Core, server, CLI | [`crates/`](crates/README.md) | Rust workspace: archive domain logic, the `archivr-server` HTTP API and the `archivr` CLI |
| Web UI | [`apps/web/`](apps/web/README.md) | React app served by `archivr-server` |
| Chrome extension | [`apps/extension/`](apps/extension/README.md) | Manifest V3 extension that captures through a paired server |
| MCP server | [`apps/mcp/`](apps/mcp/README.md) | stdio MCP server that manages an Archivr instance over its API |
| Deployment | [`deploy/`](deploy/README.md) | Docker config example and NixOS module |
| Docs | [`docs/`](docs/README.md) | User guide, architecture, development and design records |

## Quick start

```sh
nix run github:thegeneralist01/archivr#archivr -- init ./my-archive --name "My Archive"
nix run github:thegeneralist01/archivr#archivr -- archive "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
```

Serving the web UI with Nix or Docker, creating the owner account and configuration are covered in
[Getting started](docs/guide/getting-started.md).

## Documentation

- [User guide](docs/README.md#user-guide) — install, capture, configure, deploy
- [Architecture overview](docs/architecture/overview.md) — where behavior lives and how data flows
- [Contributing](CONTRIBUTING.md) — development setup, checks and review
- [Security policy](SECURITY.md)

## License

[MIT](LICENSE).
