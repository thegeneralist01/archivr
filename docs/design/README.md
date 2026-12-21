# Design records

Dated specs and implementation plans, named `YYYY-MM-DD-topic.md`. A record captures the decision as made on that
date and is not updated afterwards, so file paths inside may predate the monorepo layout (`frontend/` is now
`apps/web/`; the extension and MCP server were separate repositories). Current behavior is documented in the
[user guide](../README.md#user-guide), the [architecture overview](../architecture/overview.md) and the module docs.

| Date | Record |
| --- | --- |
| 2026-08-23 | [X Articles, vision summaries and summary search](2026-08-23-x-article-vision-search.md) |
| 2026-10-05 | [Local transcription fallback for YouTube summaries](2026-10-05-local-transcription-fallback.md) |
| 2026-10-06 | [Chrome extension implementation](2026-10-06-chrome-extension-implementation.md) |
| 2026-10-08 | [Server API extensions for the MCP server](2026-10-08-mcp-api-extensions.md) |
| 2026-12-13 | [Crawl archiving (recursive same-site capture)](2026-12-13-crawl-archiving.md) |
| 2026-12-17 | [Archived page fidelity: scripts, hidden content, frames, media, fonts](2026-12-17-archived-page-fidelity.md) |
| 2026-12-19 | [Remote and tiered storage: directory, SFTP and S3 backends, encryption, backup and restore](2026-12-19-remote-storage.md) |
| 2026-12-20 | [Mobile layout and installable web app](2026-12-20-mobile-pwa.md) |
| 2026-12-20 | [Content search and match highlighting](2026-12-20-content-search.md) |
| 2026-12-20 | [X Tweet Trace (`tweet_trace`) and Dialog Capture Modes](2026-12-20-x-tweet-trace.md) |
| 2026-12-20 | [External links in crawls (reviewed cross-site capture)](2026-12-20-external-crawl.md) |
| 2026-12-21 | [Store-to-store export and import](2026-12-21-store-transfer.md) |
| 2026-12-21 | [Performance: server read path, frontend responsiveness and transport](2026-12-21-performance.md) |

Write a new record before a large feature. Agent scratch plans belong in the ignored `docs/superpowers/`, not here.
