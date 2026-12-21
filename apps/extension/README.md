<img src="public/logo-mark.svg" width="56" height="56" alt="Archivr logo" />

# Archivr browser extension

Capture pages, X posts and threads, YouTube videos, and selected text to your own [Archivr](../../README.md) archive. Review each capture in Archivr’s familiar dialog, edit text before saving, and keep capture progress after closing the dialog.

**Chrome Manifest V3 · Chrome 123+ · Development version 0.1.8**

Firefox support and browser-store distribution are not implemented. Install an unpacked build for now.

## What it does

- **Pages:** right-click **Archive this page**, or use the toolbar popup.
- **X:** right-click a post for **Archive Tweet**, **Archive this thread**, or **Trace this tweet**; right-click a video player for **Archive video**.
- **YouTube:** **Archive with Archivr** captures the clicked video or current target. Channels and playlists open a prefilled Archivr capture dialog for review.
- **Selected text:** right-click **Archive selected text**, then edit its title and body. Title generation is optional and manual.
- **Capture options:** the shared dialog includes media quality and the applicable Archivr advanced options, including crawl limits and external-link review.
- **Crawls that need you:** when a crawl waits for you to approve outside links, its notice and the popup offer **Open in Archivr**, which opens that crawl's monitor.
- **Collections:** after capture, choose **Add to Collection** in its toast to file the saved entry (or successful entries in a batch) without leaving the page.

No permanent Archive buttons crowd the page. Browser-native menus retain their normal appearance; X’s supported custom video menu gets a small branded action.

## Install

Requirements: Chrome 123+, a compatible self-hosted Archivr server, and an Archivr account with the User role. Build with Bun from the repository root:

```sh
cd apps/extension
bun install --frozen-lockfile
bun run build
```

The build imports the shared capture UI from `../web/src` at the same commit.

1. Open `chrome://extensions` and enable **Developer mode**.
2. Choose **Load unpacked**, then select `apps/extension/dist`, or the extracted directory of a release ZIP containing `manifest.json`.
3. In the welcome page, enter your server origin, such as `http://localhost:8080` or `https://archive.example.org`, and click **Connect**.
4. Log in in the server tab. Keep the welcome page open until pairing completes, then choose an archive if prompted.

The installed extension is self-contained; the source checkout and Bun are only needed to build it. After rebuilding, reload the extension card and refresh open X/YouTube tabs. Confirm the card shows **0.1.8**; an older version or missing Thread/Trace controls means Chrome is using an older build or content script. Reloading a card uses its original directory, not another checkout's `dist`. To package a build, run `bun run zip` and extract `artifacts/archivr-extension.zip` before loading it unpacked.

## Connection and privacy

Pairing creates one API token named **Archivr Chrome extension** using your server’s existing login. The token stays in extension storage restricted to trusted contexts. Content scripts cannot read the token, and capture requests go to the configured server and archive. Page cookies and localStorage can be included through the in-page dialog’s explicit controls after granting cookie access in settings. There is no extension analytics service.

Disconnect from settings to revoke the token. [Privacy](PRIVACY.md) explains stored data, host permissions, capture requests, and local removal. [Security](../../SECURITY.md) covers vulnerability reporting.

## Develop

Run from `apps/extension/`:

```sh
bun install --frozen-lockfile
bun run dev          # watch extension and ../web/src; rebuild dist
bun run build        # production build
bun run typecheck
bun run test         # unit tests, including a production build
bunx playwright install chromium
bun run test:browser # controlled X menu fixtures
bun run test:ui      # UI fixtures and packaged-extension smoke
bun run zip         # artifacts/archivr-extension.zip
```

Run build-dependent commands sequentially because they share `dist`. Reload the extension and affected tabs after rebuilding. `ARCHIVR_SOURCE_DIR` can override the shared-source directory for build/watch; the default uses this repository’s web UI. Shared UI changes must keep both applications working.

## Documentation

| Guide | Purpose |
| --- | --- |
| [Usage](docs/usage.md) | Capture actions and troubleshooting |
| [Architecture](docs/architecture.md) | Code ownership and trust boundaries |
| [Testing](docs/testing.md) | Automated coverage and manual checks |
| [Release](docs/release.md) | Packaging and publication |
| [UI consistency](docs/ui-consistency.md) | Surface design requirements |
| [Privacy](PRIVACY.md) | Stored/sent data and permissions |
| [Changelog](CHANGELOG.md) | User-visible changes |
| [Third-party notices](THIRD_PARTY_NOTICES.md) | Bundled assets and licenses |
| [Contributing](../../CONTRIBUTING.md) | Repository setup and review rules |
| [Security](../../SECURITY.md) | Vulnerability reporting |
| [Agent instructions](AGENTS.md) | Extension-specific invariants |
| [Implementation record](../../docs/design/2026-10-06-chrome-extension-implementation.md) | Historical design |

## License

[MIT](../../LICENSE). Shared code, React, and the bundled fonts retain their notices; see [third-party notices](THIRD_PARTY_NOTICES.md).
