# Web UI (`apps/web`)

React app served by `archivr-server`. Repo-wide rules are in the root [AGENTS.md](../../AGENTS.md); server and API behavior in [crates/AGENTS.md](../../crates/AGENTS.md).

## Commands

```bash
bun install
bun run dev      # Vite dev server
bun run test     # bun:test component and helper tests
bun run build    # -> ../../crates/archivr-server/static (gitignored; only needed for a bare cargo run)
```

The Chrome extension bundles the Capture dialog, its helpers and `styles.css` from `src/`. After changing them, also run the extension checks (`apps/extension`: `bun run typecheck && bun run test:all && bun run test:ui`).

## Conventions

- JSX (no TypeScript), PascalCase components in `src/components/`, kebab-case CSS classes, plain CSS with custom properties in `styles.css` (no Tailwind/CSS-in-JS). No router — `App.jsx` parses `window.location.pathname` + `history.pushState`. State = `useState` + one `AuthContext`; `sessionStorage` for refresh-resilient dialog state (see `CaptureDialog.jsx` job polling, 500ms). All API calls through `src/api.js` with relative `/api/*` URLs — add new endpoints there, not inline `fetch`. Summary polling and generate callbacks must remain scoped to the currently selected entry; image-inclusion behavior is unchanged. In-progress captures render through `SkeletonEntryRow.jsx`, which is a compact spinner + locator + "Archiving…" line (with a playlist/channel hint), **not** a grey skeleton block — don't reintroduce placeholder shimmer. Layout comes from semantic classes (e.g. `.capture-text-row` in `styles.css`), never from fallthrough on a generic row class; give a new row shape its own class.

## Important Files

- `src/App.jsx` / `src/api.js` — frontend root state and API surface.
- `src/captureRequests.js` — capture draft/link/share state plus X post locator detection (`tweetStatusId`, `applyTweetMode`).
- `src/components/CaptureDialog.jsx` — `CaptureRow` (locator input, playlist quality selectors) and `CaptureTextRow` (the "Add text" flow), plus job polling.
- `src/components/tweetThread.js` — reply tree/forest builders (`buildTweetThread`, `buildTweetForest`) and X URL/entity offset helpers.
- `src/components/ContextRail.jsx` — the Summary section (provider selector, local-transcription engine selector, generate/regenerate, polling), the thread **Generate title** button, and the bulk panel's **Generate titles** (`handleBulkGenerateTitles`: ≥2 selected with ≥1 `tweet_thread` or `tweet_trace`; skips non-threads; rail's Summary provider; per-entry `thread-title` calls 2 at a time; progress + `X updated, Y failed`; a selection change stops picking up new entries).
- `src/components/SettingsView.jsx` — Settings, incl. the admin `YtDlpSection` (Instance › yt-dlp status + update).
- Storage UI: Settings → Storage policy/backends/encryption/backup and entry placement/offline states; see [Storage and recovery](../../docs/guide/storage.md) and [binding storage payloads](../../docs/design/2026-12-19-remote-storage.md#13-api-payloads-binding-contract-for-server-web-ui-and-mcp).
- `src/components/StoreTransferSettings.jsx` — Settings → Transfer: whole-store bundle download, multipart upload and direct instance pull with date/collection/tag/visibility/ID options; polls store import jobs and refreshes entries/runs/tags/collections on completion. See [Moving an archive between instances](../../docs/guide/transfer.md).
- `src/components/TextPreview.jsx` — preview renderer for text/markdown entries.
- `src/layout.js` — layout tiers (`COMPACT_QUERY`, ≤760px; medium 761–1100px is CSS-only) and `useMediaQuery`/`useOnline`. On compact, `App.jsx` turns the rail into a detail sheet, adds `MobileNav` (bottom tab bar, More sheet) and the selection bar, and pushes a history entry per overlay (sheet, preview) so the back gesture closes it. Compact CSS lives at the end of `styles.css`, scoped to app-shell selectors because the extension bundles `styles.css`. See [the design record](../../docs/design/2026-12-20-mobile-pwa.md).
- `public/manifest.webmanifest` / `public/sw.js` — installable app: icons in `public/icons/`, share target `/share` and shortcut `/capture` (both read once in `App.jsx` `INCOMING`), service worker registered in production builds only; it never intercepts `/api/*`. A new top-level public file the server must serve before setup goes into `setup_guard`'s exemptions in `crates/archivr-server/src/routes.rs`.
- `src/components/ContextMenu.jsx` / `src/entryMenu.js` / `src/longPress.js` — the entry rows' menu, a popover for the mouse and a bottom sheet for touch (long-press, synthesized for iOS). A second right-click while the popover is open falls through to the browser menu. Items needing the rail (open, rename, tag, export, delete) select the row, wait for its detail and click the rail control carrying the matching `data-shortcut`, like the keyboard handler; keep those attributes when restyling the rail.
- `src/highlight.js` / `src/components/Highlight.jsx` — search-match highlighting. `searchTerms` mirrors the server's term split; `HighlightTermsContext` (provided by `App`, and by `PreviewPage` from `?q=`) carries the terms. Text rendered as a string goes through `<Highlight>` (`<mark class="search-hl">`, never HTML); previews and transcripts use `useRangeHighlight` (CSS Custom Highlight API, no DOM changes) plus `MatchNav`. A subtree that paints its own matches sets `data-highlight-skip`. Archived pages are highlighted inside the iframe by the page bridge (`archivr:highlight` messages from `IframePreview`). See [the design record](../../docs/design/2026-12-20-content-search.md).
- `src/entryPrefetch.js` / `src/pointerIntent.js` — warm the selection's per-entry requests (detail; tags and collections when signed in; children for container rows) for the 2 rows above and below the selection and for the row the pointer rests on or is heading towards (velocity extrapolation). Results stay hot for 30 s (`take` does not consume them), so A → B → A is free; mutations invalidate the shared cache and mirror into the prefetcher. `navigator.connection.saveData` disables prefetching. A new per-entry fetch in the rail should go through the same `take`-or-fetch path.
- `src/queryCache.js` — small in-memory read cache shared by `api.js`: fresh TTL values, in-flight coalescing, forced refresh, and invalidation by key/entry/archive. `api.js` also keeps a bounded ETag cache for hot JSON GETs (`getJsonCached`); 304 responses return the cached body identity. Server JSON GETs get strong ETags from `crates/archivr-server/src/http_cache.rs`.
- `src/components/EntriesView.jsx` — virtualized entry list: only rows intersecting the viewport + 500 px overscan are mounted; row heights are measured with `ResizeObserver`. It reports the flattened visible order (roots + expanded children) to `App` for keyboard j/k/Shift-range navigation and exposes `scrollToUid`/expand/collapse via ref. EntryRow expansion is controlled by the list; keep row props primitive or comparator-stable.

## Build and dependencies

- **Bun** is the frontend package manager (`apps/web/bun.lock`); use `bun`, not npm/yarn.
- Frontend build output (`crates/archivr-server/static/`) is generated by the `frontendStatic` Nix derivation; never hand-edit it, and do not commit it — it is excluded from git tracking. `nix build` is the standard workflow everywhere (local and NixOS) and builds the frontend automatically. `bun run build` only needed for bare `cargo run` one-off testing. When `bun.lock` or `package.json` changes, update `frontendDepsHash` in `flake.nix` for each system: the `Update frontend deps hash` workflow (`.github/workflows/update-frontend-deps-hash.yml`) computes all three on native runners and opens a PR; by hand, run `nix build .#frontend-deps --rebuild 2>&1 | grep "got:"` on that system and paste the reported hash.

## Testing

- Component render tests are colocated `*.test.jsx` files on `bun:test` (`bun run test`); there is no Storybook.
