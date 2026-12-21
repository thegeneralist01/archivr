# Architecture

The extension is a Bun/Vite-built Chrome Manifest V3 application using React 19 and strict TypeScript. Runtime assets are bundled; the shared Archivr capture UI is imported at build time from `apps/web/src` in the same repository and commit.

## Boundaries and flow

```text
popup / settings (trusted extension pages)
             | runtime messages
             v
service worker -- origin/archive-pinned bearer API --> configured Archivr
             ^
             | allowlisted capture messages / job status
             v
content script (isolated world)
  | DOM target snapshot         | capture adapter
  v                             v
native or recognized X menu     shared CaptureDialog in closed ShadowRoot
```

`src/background.ts` owns credentials, host permissions, pairing recovery, permitted network calls, stored jobs and native menu dispatch. `src/core.ts` validates origins/locators, authorizes sender contexts, resolves URL/container routing and preserves job identity. `src/messages.ts` records the protocol; `src/bridge.ts` is the shared dialog’s narrow API adapter.

`src/content.ts` captures a short-lived top-level right-click snapshot through `src/site-targets.ts`. Post IDs remain strings. The worker requests and validates that snapshot at dispatch, so suspension does not erase targeting and navigation cannot reuse old ownership. `src/x-video-menu.ts` handles only the recognized English X video menu after a trusted video click, maintaining one branded row while the menu is open. `src/menu-visibility.ts` serializes active-tab/window updates to hide the generic page row on YouTube.

## Pairing and capture lifecycle

1. The user supplies an origin and grants access to its host.
2. The worker opens/reuses that server’s tab and checks its logged-in account in the isolated world.
3. One named API token is minted. A worker interruption during minting moves pairing to review rather than minting a duplicate.
4. The user chooses an archive. Site actions seed a capture dialog, while playlist/channel targets open the server’s capture UI.
5. Explicit submission creates a job saved with its origin/archive identity. Worker alarms resume polling after the UI closes or worker sleeps.
6. Notifications, popup history and the toolbar badge report progress/errors; opening a job uses its saved archive. A crawl job opens its monitor (`job` parameter) only when its saved archive is still known; job identity is still checked against the server origin and, for content senders, the originating tab.
7. A running crawl whose `crawl_state` is `awaiting_review` or `paused_restart` (from the job detail `crawl` view or `notes_json.crawl`) is waiting for the user. The dialog's progress callback swaps the job's notice slot to a waiting notice when it starts waiting and back when it resumes; the worker sends at most one waiting `JOB_STATUS` per job to its tab, which the page ignores when the same notice is already shown. Alarms poll every 30 s while any job is active and every 2 min while all pending jobs are waiting.
8. A completed-capture toast can list collections and add captured entries using job-scoped worker messages. The worker validates each recorded job's server/archive and originating tab, resolves fresh server results, and preserves existing membership visibility. Successful entries in a batch can be filed together.

No arbitrary URL fetch bridge exists. API paths are allowlisted, requests omit cookies and reject redirects, and content scripts cannot access the bearer token. Capture POSTs are not automatically retried. Page cookies/localStorage are forwarded only via the in-page dialog's "Use my cookies"/"Include localStorage" controls: read for the sender tab's own top-frame page, validated by the worker, sent only in that capture's POST body to the configured origin, and never stored or logged by the extension. The worker reads unpartitioned cookies and, when supported, cookies for that tab's top-frame partition from the tab's cookie store. Cookies may accompany a same-host capture; localStorage accompanies only a capture of the page's exact origin (scheme, host, and port).

## UI and build

`src/app.tsx` renders onboarding, settings, popup and fallback capture. Shared dialogs sit outside extension-page descendant selectors. `src/dialog.tsx` hosts injected dialogs/notifications in closed ShadowRoots; `src/notifications.tsx` correlates per-job feedback, swaps in crawl-waiting notices, removes settled progress and preserves batch headlines/warnings.

Shared CSS tokens and bundled Cormorant Garamond/Spectral faces retain Archivr’s design. `src/css.ts` strips remote font imports and maps shared root selectors to shadow hosts. Injected faces are byte-backed FontFaces loaded in the isolated world, so restrictive host font policies do not prevent rendering.

`scripts/build.ts` builds extension pages/worker, then the content IIFE. It validates the manifest and fixes the production environment before JSX transformation. Vite copies `public` assets; license notices are copied into `dist`. `scripts/zip.ts` recreates the archive, avoiding removed files left in an old ZIP. Generated output is never edited or committed.

## Compatibility

Chrome 123+ is the current target. The API adapter requires capture options, text-title generation, text capture and capture-job polling in the companion server, plus the shared CaptureDialog adapter/seeding contract. The root `extension` job in [CI](../../../.github/workflows/ci.yml) builds against `apps/web/src` from the same commit and uploads `archivr-extension.zip` and `artifacts/ui/` as artifacts. See [Contributing](../../../CONTRIBUTING.md). Firefox, file upload through the extension, and browser-store publishing are not implemented.
