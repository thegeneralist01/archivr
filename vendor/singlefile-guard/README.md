# Guarded SingleFile runner

`runner.mjs` captures crawl pages (security gate G3 in
[the external-crawl design](../../docs/design/2026-12-20-external-crawl.md)). archivr runs it instead of
`single-file` when a capture has a browser guard (`ARCHIVR_SINGLE_FILE_GUARD`). It accepts the same command
line plus `--archivr-allowed-origin=<origin>` and `--archivr-blocked-file=<path>`.

The runner uses the pinned `single-file-cli` 1.1.49 package (found through `ARCHIVR_SINGLE_FILE_CLI_DIR`) and
its `single-file-core` engine to build the snapshot. It does not use the CLI's Puppeteer back end, because
that back end retries a navigated page in a new, unguarded page. Instead the runner:

- intercepts every browser request before it is sent. Only the approved origin may load in the captured tab's
  main frame, through at most 10 redirects. The first refused URL is written to the blocked file, the capture
  fails, and nothing is saved.
- refuses every document load in a tab archivr did not open (popups). The capture continues, and closing the
  incognito browser context disposes those tabs on teardown.
- lets embedded frames and subresources load. archivr's loopback egress proxy decides which addresses they may
  reach. It requires exactly one `--proxy-server=http://127.0.0.1:<port>` and rejects arguments that would bypass
  the proxy, override DNS, or enable QUIC.
- retries a snapshot interrupted by a document navigation only in a fresh guarded context, only on the
  approved origin, and at most three times.
- never writes a `chrome-error://` page or a snapshot of another origin.
- sets the page's cookies as host-only cookies for the captured URL, marked secure on HTTPS. Other hosts never
  receive them.

## Tests

The tests use real Node, Chromium, the pinned CLI and isolated loopback servers behind a recording proxy:

```sh
ARCHIVR_TEST_CHROME=/path/to/chromium \
ARCHIVR_SINGLE_FILE_CLI_DIR=/path/to/lib/node_modules/single-file-cli \
node --test --test-concurrency=1 vendor/singlefile-guard/runner.test.mjs
```
