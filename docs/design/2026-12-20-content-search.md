# Content search and match highlighting

Date: 2026-12-20

## Problem

Entry search matched only metadata (title, URL, uid, kinds, visibility, note) and the latest completed summary JSON
(as raw text, so searching `summary` or `tags` matched every summarized entry). The archived content was not
searchable: the text of a post or thread, a web page's text, pasted text, subtitles and transcripts. Results showed no
reason for a match, and nothing was highlighted after opening an entry.

## Decisions

### Index extracted text in SQLite, match with `LIKE`

- Two tables in the archive database:
  - `entry_search_text(entry_id, field, text)`, one row per field: `content` (the primary text) and `transcript`
    (every usable subtitle track, best-ranked first, identical tracks once).
  - `entry_search_index(entry_id, version, artifact_sig, indexed_at)` records which extractor version and which
    artifact set produced the rows.
  - Both cascade on entry deletion.
- **Extraction reuses the summarizer reductions** (`summarizer::artifact_text_content`: tweet and X Article JSON,
  HTML stripped of script/style/template bodies, plain text and Markdown) and `subtitles::subtitle_to_transcript`.
  Each field is capped at 400,000 characters.
- **Staleness is a signature, not hooks.** An entry is pending when it has no index row, an older `INDEX_VERSION`, or
  a different `COUNT(*) || ':' || MAX(id)` over its artifacts. Every path that changes content (capture, re-capture,
  subtitles fetched for a summary, local transcription) changes the artifact set, so no write path needs to remember
  to reindex, and bumping `INDEX_VERSION` re-extracts everything.
- **The server keeps the index current.** One background task per mounted archive indexes pending entries in batches
  of 25 (newest first) and checks again every 10 seconds when idle. The first passes backfill existing archives. An
  entry that fails (unreadable blob, storage offline) is logged and skipped until the next restart. CLI-only installs
  have no search, so they need no indexer.
- **Matching stays substring `LIKE`.** It has the same semantics as the existing metadata search (ASCII
  case-insensitive substring), needs no tokenizer, and matches partial words the way find-in-page does. A personal
  archive's extracted text is tens of megabytes at most, and the matching subquery is uncorrelated, so SQLite scans
  each term once per query rather than once per joined artifact row. FTS5 with a trigram tokenizer is the upgrade
  path if this becomes slow.
- **Summaries stay live.** The latest completed summary is matched in SQL over its TL;DR, summary and tags (JSON keys
  excluded), so a just-completed summary is searchable at once and the existing "latest completed only" rules hold.

### Query semantics

- Free text splits into terms on whitespace, `"double quoted"` runs are one phrase, and at most 8 terms are used.
  Every term must match somewhere: metadata, the summary, the entry's indexed text or a direct child's indexed text.
  The child rule means a phrase spoken in one video of a playlist, or written on one page of a crawl, finds the
  container.
- `%`, `_` and `\` in terms are escaped, so they match literally.
- Prefix filters (`source:`, `type:`, `url:`, `title:`, `after:`, `before:`, `tag:`) are unchanged.

### Response: match snippets beside each row

`GET /entries/search` returns the entry summary fields plus `matches` (omitted when empty) for the first 100 results:

```json
{ "field": "transcript", "snippet": "…welcome to the orbital mechanics lecture…", "count": 3,
  "child_entry_uid": "entry_…", "child_title": "Episode 3" }
```

- `field` is one of `content`, `transcript`, `summary` or `note`, with at most 3 per entry.
- `count` counts occurrences of any term in the whole field, capped at 999.
- Snippets are plain text: about 220 characters around the first occurrence, cut at word boundaries, with whitespace
  collapsed and `…` where text was cut. Short texts are shown whole.
- Child fields are set when the match is only in a child entry.
- Guests see snippets only for entries they can already open: search is collection-scoped and children inherit
  their parent's visibility.

### Highlighting in the web UI

- **One term source.** `highlight.js` `searchTerms` mirrors the server's split (and drops prefix filters).
  `HighlightTermsContext` carries the terms of the current query from `App` to every surface. The standalone preview
  reads them from `?q=`, which the preview's "open in new tab" link adds.
- **Text the app renders as strings** (result titles and URLs, match snippets, rail title, purpose, URL, summary and
  tags): `<Highlight>` splits the text into React text nodes and `<mark class="search-hl">` elements. Archived text
  never becomes HTML.
- **Previews and transcripts** render text through components that cannot take markup (tweet entities, cues, long
  text). They are painted with the CSS Custom Highlight API: `useRangeHighlight` collects DOM ranges under a
  container, re-scans when the content changes (a `MutationObserver`), and leaves the DOM untouched, so React
  reconciliation is unaffected. A `MatchNav` ("2 of 9 ‹ ›") steps through matches in the preview header and the
  transcript header. In the rail, scrolling stays inside the cue list.
- **Archived pages** are cross-origin (opaque sandbox), so the app cannot reach their DOM. The page bridge, which is
  already injected with a nonce even when page scripts are off, accepts `archivr:highlight {terms}` and
  `archivr:highlight-step {delta}` from its parent window. It paints matches with the Highlight API (or `<mark>` where
  the API is missing) and answers `archivr:highlight-result {count, index}`. The preview toolbar shows the count and
  steps.
- **Colours:** `--highlight-bg` is yellow and `--highlight-active-bg` is orange for the current match, defined for
  both themes.

### MCP

`search_entries` passes `matches` through on compact rows and its description explains term semantics and match
fields. There is no new tool.

## Not done

- **Unicode case folding:** matching follows SQLite `LIKE` (ASCII case folding); `Ü` does not match `ü`.
- **Not indexed:** PDFs, images (OCR), and terms that span element boundaries in a highlighted preview.
- **No relevance ranking:** results stay newest first.
