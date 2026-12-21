# Mobile layout and installable web app

Date: 2026-12-20. Scope: `apps/web` only; no API change.

## Problem

Below 900 px the web UI stacked the desktop layout: a wrapped topbar of about 170 px, an 860 px-wide entry table
that scrolled sideways, and the context rail below the list. Touch had no way to reach the entry context menu on
iOS, targets were desktop-sized, and the app could not be installed or receive shares from the phone.

## Layout tiers

One breakpoint set, shared by CSS and JS (`src/layout.js`):

| Tier | Width | Layout |
| --- | --- | --- |
| Compact | ≤ 760 px | Single column. Topbar holds the brand and switchers; a bottom tab bar holds navigation and Capture. Entry rows become two-line cards. The rail becomes a full-screen detail sheet. |
| Medium | 761–1100 px | Desktop structure with a 300 px rail, a condensed topbar and no Original URL column. |
| Wide | > 1100 px | Unchanged. |

Behavior that differs by tier is read from `useMediaQuery(COMPACT_QUERY)`; everything else is CSS.

## Compact hierarchy

1. **List.** The search bar sticks to the top of the window. A row is a card: title (two lines), then type, date and
   size. The checkbox column stays, as on any coarse pointer.
2. **Detail sheet.** Tapping a row selects it and opens the rail as a sheet with a Back button. Opening pushes a
   history entry, so the system back gesture closes the sheet and leaves the selection in place.
3. **Selection.** Checkbox taps build a multi-selection without opening the sheet; a bar above the tab bar shows the
   count with Actions (opens the sheet on the bulk panel) and Clear.
4. **Actions.** A long press (450 ms, under 10 px of movement) opens the entry menu as a bottom action sheet. Android
   also fires `contextmenu` for the same press; it is absorbed. Menu actions that need the rail open the sheet.
5. **Navigation.** Archive, Tags, Capture, Collections, More. More opens an action sheet with Runs, Admin, Settings,
   the theme and Log out.

The menu component becomes generic (`ContextMenu.jsx`) with a `popover` and a `sheet` variant.

## Installable app

- `manifest.webmanifest`: standalone display, theme and background colors from the design tokens, PNG icons
  rendered from the favicon mark (any + maskable), shortcuts for Capture.
- Web Share Target: `GET /share?title&text&url`. A shared URL (or the first URL in the shared text) opens the Capture
  dialog with that locator; shared text without a URL opens it as a text item. Shares go to the first archive.
- `/capture` opens the Capture dialog (manifest shortcut).
- Service worker (`public/sw.js`), registered in production builds only:
  - `/api/*` and cross-origin requests are never intercepted;
  - navigations are network-first with the cached shell as the offline fallback and bypass the HTTP cache
    (`cache: 'no-cache'`);
  - hashed `/assets/*` are cache-first, trimmed to the newest 80;
  - other static files are stale-while-revalidate;
  - bump `VERSION` when the shell or cache strategy changes so old caches are deleted on activation.
- The server serves `index.html`, `sw.js`, the manifest and other unhashed static files with
  `Cache-Control: no-cache`; only content-addressed `/assets/*` is immutable. Nix store files have an epoch
  mtime, so without an explicit policy browsers apply heuristic freshness and can keep an old shell that points at
  asset hashes a new deploy no longer has.
- An offline banner explains that archive data needs a connection.

## Constraints

- The extension bundles `styles.css` and renders the Capture dialog at popup width, so compact rules are scoped to
  app-shell selectors and leave the Capture dialog alone.
- Keyboard shortcuts, prefetching and the desktop context menu are unchanged on wide and medium tiers.
