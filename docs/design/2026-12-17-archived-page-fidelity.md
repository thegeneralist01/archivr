# Archived page fidelity: scripts, hidden content, frames, media, fonts

Date: 2026-12-17

## Problem

A crawl of `https://learnhowtolearn.org/` (15 pages) differed from the live site in five ways:

1. `@font-face` data URIs with parameters (`data:application/x-font-woff;charset=utf-8;base64,…`) were neither moved
   into blobs nor allowed by the artifact CSP (`font-src` had no `data:`), so icon fonts failed on every page.
2. Every `<script>` was stripped before capture and the artifact CSP had `script-src 'none'`: search, menus, "Listen",
   copy buttons and category toggles did nothing.
3. SingleFile's default `--remove-hidden-elements=true` deleted everything not displayed in the 1920 px capture
   window: mobile navigation, "View Categories", dialog markup, oEmbed fallbacks. Narrow viewports differed from live.
4. WordPress oEmbed cards are iframes with `sandbox="allow-scripts"` (opaque origin). SingleFile cannot read opaque
   frames, so they were saved empty; lazy frames below the fold never loaded at all.
5. SingleFile drops `video`/`audio` sources and keeps a poster frame, so videos did not play.

## Decisions

- **Scripts are kept and run in an opaque-origin sandbox.** Page-mode responses (`web`/`page` primary HTML) carry
  `Content-Security-Policy: sandbox allow-scripts …` without `allow-same-origin`, also when opened directly. The
  session cookie is `SameSite=Strict`, so the sandboxed document is never authenticated; `connect-src` allows no remote
  hosts, so archives do not phone home. Reader-mode and Freedium captures still strip scripts (their DOM is rewritten).
- **View tokens instead of cookies.** Archivr URLs inside a page (font/media blobs, links to sibling crawl pages) get a
  `vt` query parameter minted per response (6 h, scoped to the crawl root or the page, re-checked against the issuer;
  guest tokens are re-checked against anonymous visibility). Token responses add `Access-Control-Allow-Origin: *`
  because fonts are CORS requests from `Origin: null`.
- **Generated-node sweep.** A snapshot re-running its scripts duplicates DOM the scripts generate (the betterdocs sticky
  table of contents ended up with three copies). Capture marks elements added after `DOMContentLoaded` with
  `data-archivr-gen` (moved originals excluded). At view time the injected bridge removes them before the page's own
  `DOMContentLoaded` handlers run, and after `load` + 2.5 s restores any whose parent has fewer children than in the
  snapshot (content scripts could not regenerate offline). Scripts-off views keep the full snapshot.
- **Opaque frames are unsandboxed during capture only.** A document-start browser script replaces iframes sandboxed
  without `allow-same-origin` by unsandboxed clones before they load, keeping the original value in
  `data-archivr-sandbox`; the saved file gets the original `sandbox` back. At view time those frames are nested inside
  the sandboxed page, so they cannot gain privileges. The bridge is injected into `srcdoc` frames too and relays their
  `target="_top"` links to the page.
- **Media are archived as blobs** (`page_media` artifacts, 512 MiB per file, 2 GiB per page, 30 min per file); media
  that cannot be archived keeps its live URL. SingleFile's generated poster is dropped when the original had none.
- **Static fallback.** `?scripts=0` (the preview's **Scripts** toggle) serves the snapshot with page scripts blocked;
  only the nonce-tagged bridge runs.

## Limits

- Requests page scripts make at view time (search, comments, analytics, API data) are blocked; content that a page
  only shows after such a request is limited to what the snapshot holds.
- Scripts that read the page URL see the archivr artifact URL, so client-side routers may not match their routes.
- Pages larger than 64 MiB are served as static snapshots without page mode.

## Verification

Each archived page of the crawl was compared with the live page in headless Chrome at 1440, 768 and 390 px
(stitched viewport screenshots, shift-tolerant pixel diff, visible text diff) and with the same interaction probes
(search, navigation toggle, AI actions, Listen, sidebar and category toggles, comment reply, videos, embeds).
