# Search

The search box on the Archive view (`/` or `⌘K`) searches the current collection.

## What is searched

A word matches when it appears, ignoring case, anywhere in:

- the title, original URL, purpose note, type and source;
- the latest completed summary: its TL;DR, summary and tags;
- the archived contents:
  - the text of a post, thread, trace or X Article;
  - the text of an archived web page;
  - pasted text;
  - every subtitle track and transcript of a video or audio entry;
- the contents of a playlist's videos or a crawl's pages. The match finds the playlist or crawl and names the child it
  came from.

Words match anywhere inside other words: `orbit` finds "orbital". With several words, every word has to match, but
not necessarily in the same place. Put a phrase in double quotes to match it exactly: `"kelp restoration"`.

Filters narrow the results and can be combined with words:

| Filter | Matches |
| --- | --- |
| `source:youtube` | source kind |
| `type:tweet_thread` | entity kind |
| `type:tweet_trace` | entity kind |
| `url:example.com` | part of the original URL |
| `title:otter` | part of the title |
| `after:2026-01-01`, `before:2026-02-01` | archive date |
| `tag:/science/biology` | a tag and its children |

## Highlights

Matches are highlighted in yellow wherever they appear:

- **Result list:** below the title, each result shows where its contents matched (Page, Post, Thread, Trace, Text,
  Transcript, Summary or Note), how many times, and the surrounding text.
- **Context rail:** the title, purpose, summary and tags. The transcript marks matching lines and scrolls to the
  first one.
- **Previews:** posts, threads and traces, text notes, transcripts and archived web pages. The current match is orange.
  `‹` and `›` next to the match count step through all matches, and the page scrolls to each one.

"Open in new tab" from a preview keeps the highlights.

## New and existing entries

The server extracts the text of new captures within a few seconds. After an upgrade, it indexes existing entries in
the background, newest first; the log reports `indexed contents of N entries for search` when it is done. Until an
entry is indexed, its title, note and summary are still searchable.

An entry is indexed again when its files change, for example when subtitles are fetched or a transcript is made.
Archives on remote storage read each entry's text files once for this.

## Limits

- **Case folding:** only English letters ignore case: `Ü` and `ü` are different.
- **Text cap:** only the first 400,000 characters of each page, post or transcript are searched.
- **Not searched:** PDFs and the text inside images.
- **Ordering:** results stay in archive order (newest first), not by relevance.
