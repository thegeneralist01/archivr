# Extension UI consistency

The main Archivr frontend remains the design source. The extension uses its
CSS variables, logo mark, capture dialog, and notification classes from
`apps/web/src`. Shared UI changes must preserve both web and extension surfaces.

## Surfaces

| Surface | Treatment |
| --- | --- |
| Welcome and pairing | Paper background, Archivr wordmark, Cormorant headings, labeled fields, dark primary action, muted guidance and clear errors |
| Settings and connection recovery | Same form/control treatment, archive selection, busy states, wrapping addresses and review/reset/disconnect feedback |
| Toolbar popup and recent captures | Compact version of the same composition; status/error text and actions remain readable at 360 px |
| In-page and fallback capture | Shared CaptureDialog, editable title/body, native shared advanced options and switches; fallback dialog sits outside page-specific descendant rules |
| Notifications | Dark lacquered translucent plate (hairline border, sans headline, muted tabular locator), gas-discharge status tone (dot, top razor filament with TTL drain and overhead neon glow), collapsible detail drawer (chevron + key-click press), smooth slot collapse, SVG dismiss cross, Open in Archivr and Add to Collection; the inline collection picker uses the same dark surface and sans typography, pauses dismissal while open, and gives save/error feedback without replacing capture warnings |
| X custom video-menu row | Existing host-matched font/color and rounded Archivr mark; native X layout and reinsertion behavior retained |
| Browser context menus and toolbar badge | Browser-owned presentation; descriptive action labels and existing brand icons |

Cormorant Garamond and Spectral weights 500/600 are bundled with OFL licenses.
Extension pages register them through local CSS. Injected surfaces register
byte-backed FontFaces fetched in Chrome's isolated world, which works under a
host `font-src 'none'` policy. Fonts retain system fallbacks. Capture/notification
styles live in closed ShadowRoots and do not repaint host-page controls.

On YouTube and youtu.be, **Archive with Archivr** is the single applicable page
context-menu action. **Archive this page** is hidden there and restored elsewhere.
Selected text remains a separate action. Existing video/playlist/channel target
resolution follows the [usage contract](usage.md). Chrome offers no exclusion URL pattern, so updates
follow active-tab navigation, activation, and window focus. Updates are serialized
and query the current focused tab when applied, preventing stale events from
winning. Menu visibility updates require no additional permissions.

## Verification scope

`bun run test:ui` records production-bundle fixture surfaces in
`artifacts/ui`, checks horizontal overflow, compares computed capture-submit
styles across both dialog surfaces, and covers batch/repeated/warning feedback,
collection selection/save/retry/empty states, and successful entries in partial batches.
Its bridge is mocked; no live user archive or paid title-generation call is used.
The packaged Chromium smoke separately loads the real extension and exercises
its service worker, tab events and context-menu API, isolated notifications, and
actual local font glyph metrics under a restrictive host font policy.

The X custom-menu browser suite checks its injected row and lifecycle. Native
OS menu painting and live-site DOM changes require a regular browser smoke;
those menus intentionally retain Chrome's own presentation.
