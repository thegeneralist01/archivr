# Web UI

The React app that `archivr-server` serves: archive browsing, search, capture, entry previews, summaries, settings
and administration. Plain JSX and CSS, built with Vite.

## Develop

```sh
bun install
bun run dev      # Vite dev server
bun run test     # bun:test, colocated *.test.js(x)
bun run build    # writes ../../crates/archivr-server/static
```

`bun run build` is only needed to serve the UI from a source-built server; `nix build` and the Docker image build it
themselves. All API calls go through `src/api.js` with relative `/api/*` URLs.

The [Chrome extension](../extension/README.md) bundles `src/components/CaptureDialog.jsx`, its helpers and
`src/styles.css`; changes to them must keep the extension's checks passing too.

Agent-facing conventions are in [AGENTS.md](AGENTS.md).
