# Capturing content

Capture supported sources, choose media options, and work with archived content.

See also: [provider and transcription configuration](configuration.md#llm-providers).

## Supported Inputs

`archivr archive <locator>` accepts URLs and platform shorthands:

| Platform | Input examples |
|---|---|
| Local file | `file:///absolute/path/to/file.pdf` (CLI only; the HTTP API accepts `file://` only for files staged by an upload, see [Security](deployment.md#security)) |
| YouTube video / short | `https://youtube.com/watch?v=ID` · `yt:video/ID` · `yt:short/ID` |
| YouTube playlist | `https://youtube.com/playlist?list=ID` |
| YouTube channel | `https://youtube.com/@handle` |
| X/Twitter tweet (JSON) | `tweet:ID` · `x:tweet:ID` · `twitter:tweet:ID` |
| X/Twitter thread (JSON) | `x:thread:ID` · `twitter:thread:ID` |
| X/Twitter trace (JSON) | `x:trace:ID` · `x:tweet:ID:trace` · `x:thread:ID:trace` |
| X/Twitter media download | `tweet:media:ID` |
| Instagram | Direct URL · `instagram:ID` |
| TikTok | Direct URL · `tiktok:ID` |
| Facebook | Direct URL · `facebook:ID` |
| Reddit | Direct URL · `reddit:ID` |
| Snapchat | Direct URL · `snapchat:ID` |
| Arbitrary URL / web page | Any `https://` URL |

When capturing an X/Twitter post URL or shorthand in the Capture dialog, **Thread** and **Trace** checkboxes appear below the input so you can switch modes without rewriting the URL. **Trace** includes **Thread**: it follows the whole reply chain across authors, plus each included author's downward self-replies, quotes and reposts, and the quoted or reposted authors' own threads and traces (matched by numeric author ID, capped at 300 posts by default). A post where an author later quotes one of their own posts is found only when a reply also connects it.

Thread and trace previews follow archived reply relationships, group each reply branch under its parent post, and show captured quoted, retweeted, or linked posts inside the post that references them. Long or media-heavy embedded posts start as compact previews; **Show full post** reveals their complete archived content. Deep reference chains link to their archived posts under “Other archived posts”. Links to posts already in the conversation jump to their place in the thread or trace; press Esc or click/tap beside the conversation to clear the focused post. Posts with missing relationship data remain available under “Other archived posts”.

X Articles are titled `<article title> — @handle` from the article's own title instead of the tweet text (usually a
bare `t.co` link). Article entries archived before this change are retitled on the next `archivr-server` start, but only
while their title still equals the old auto-generated bare-link title; a renamed entry is left alone. Titles have no
"edited" flag, so an entry you renamed back to exactly that old title is retitled too. CLI-only installs never run this
pass — it runs at server startup only.

X threads keep `Thread by @handle` at capture. **Generate title** in the entry rail (thread entries, user role and up)
asks the selected Summary provider's cheap title model for a short topic and saves `Thread about <topic> — @handle` as
the entry title (`POST /api/archives/:id/entries/:uid/thread-title`, body `{"provider": "<kind>"}`); rename it like any
title. With ≥2 entries selected and at least one X thread, the bulk panel's **Generate titles** does the same for each
selected thread (non-threads skipped; uses the Summary provider selected in the rail), two at a time, with progress and
an `X updated, Y failed` summary; changing the selection stops it picking up further entries. Models are listed under
[LLM providers](configuration.md#llm-providers).

### YouTube playlists and channels

Capturing a playlist or channel creates a **container entry** with each video archived as a child beneath it. Before downloading, the UI probes each video for available quality options — set quality per-video or apply one to the whole batch. Individual videos can be excluded with the remove button.

**Sync mode:** when re-archiving a playlist or channel, enable sync mode in the capture dialog to skip videos that are already in the archive. Only new videos are downloaded; the existing container is reused.

**Reordering:** if your role is allowed (by default Admin and Owner), expand a container on the main page and drag a video by its handle to change its position. On touch screens and phone-sized windows, where dragging isn't available, ↑/↓ buttons appear instead. Alt+↑/↓ on a selected row works everywhere. The order is saved to the archive. Videos added later by sync mode appear at the end. The Owner chooses which roles, including custom roles, may reorder under **Settings → Instance → Permissions**.

### Video quality and audio-only

When capturing a yt-dlp-backed source through the web UI, a metadata probe runs first and populates the quality selector with heights actually available in that video:

| `qualities` | `has_audio` | UI shows |
|---|---|---|
| `["1080p", "720p", …]` | `true` | Best / heights / Audio only |
| `["1080p", …]` | `false` | Best / heights |
| `[]` | `true` | Audio only (pre-selected) |
| `[]` | `false` | "No media detected" |
| probe fails (502) | — | picker hidden; capture still submittable |

The `POST /api/archives/:id/captures` endpoint accepts an optional `quality` field:

```json
{ "locator": "https://www.youtube.com/watch?v=...", "quality": "720p" }
{ "locator": "https://www.youtube.com/watch?v=...", "quality": "audio" }
```

`"audio"` selects the most efficient native audio track without re-encoding (Opus/WebM preferred, then AAC/M4A). Omitting `quality` or passing `"best"` downloads at the highest available quality.

### YouTube subtitles

YouTube video captures save subtitles next to the video by default: single videos, shorts, and every video archived
from a YouTube playlist or channel, at any quality including audio-only. Subtitles apply to YouTube videos only —
YouTube Music, Spotify, X, TikTok, and the other yt-dlp sources are downloaded without them.

At most two tracks are saved, chosen from the metadata yt-dlp already fetches for the capture:

- English, plus the video's original language when that isn't English.
- Manual (uploader-provided) tracks are preferred. If the original language has no manual track, its auto-generated
  track is used; auto-generated English is used only when nothing else was found.
- If the metadata probe fails, yt-dlp is asked for `en` and any `-orig` (original-language) track instead.

Tracks are requested as VTT, with SRT accepted; nothing is converted, and other subtitle formats are dropped. Each file
goes through the usual SHA3-256 dedup into `store/raw/` and is recorded as a `subtitle` artifact of the entry, along
with its language, whether it was manual or auto-generated, and its format.

Subtitle failures never fail a capture. Subtitles are requested in the same yt-dlp call as the media with
`--ignore-errors`, so a missing track or a rate-limited caption request only logs a warning. If that call still fails,
the media is retried once without subtitles.

Subtitles are on unless you turn them off for a capture:

- **Web UI:** the **Download subtitles** toggle in the capture dialog.
- **API:** `"download_subtitles": false` in the `POST /api/archives/:id/captures` body. Omitting the field means `true`.
- **CLI:** `archivr archive --no-subtitles <url>`.

Videos captured without subtitles can still be summarized; see [LLM providers](configuration.md#llm-providers) and
[Local transcription](#local-transcription-optional).

#### Local transcription (optional)

Archivr can transcribe any archived video or audio entry locally on the server — both **standalone** (via the **Transcript** section in the context rail or preview drawer, or `POST /api/archives/:id/entries/:uid/transcription`) and as a **summary-time fallback** when a video or audio entry has no subtitles yet. For summaries, the order is fixed and transcription never runs if an earlier step yields usable subtitles:

1. archived subtitles or an existing transcript;
2. subtitles fetched from the original URL (subtitles only, no media, for yt-dlp sources);
3. local transcription with the engine chosen in the Summary panel;
4. the no-subtitles error (or a transcription-specific error if step 3 ran and failed).

The feature is off until `ARCHIVR_TRANSCRIBE_ENGINES` lists at least one configured engine (env vars in
[Local transcription env](configuration.md#local-transcription)). Once enabled:

- Any transcribable video or audio entry (local uploads, direct media files, X/Twitter videos, YouTube, TikTok, Instagram, Reddit) shows a **Transcript** panel with engine/language controls, synced timestamped cues, search/filter, copy, and VTT download.
- In the **Summary** panel on transcribable entries, the second selector — **No local transcription** (default) or an enabled engine — is remembered for the browser session (`"transcribe_engine": "<kind>"` in the summary POST body). Enabled engines are listed by `GET /api/summary/transcription-engines`.

| Engine (`kind`) | Languages | Runs on | Install |
|---|---|---|---|
| Whisper (`whisper`) | ~99 (`*.en` models English only) | CPU, Metal, CUDA/Vulkan | whisper.cpp `whisper-cli` + a ggml model (default backend), or a faster-whisper wrapper (`script` backend) |
| NVIDIA Parakeet (`parakeet`) | v2 English; v3 25 European | NVIDIA GPU (NeMo), Apple silicon (parakeet-mlx), CPU (ONNX) | your own wrapper script; weights CC-BY-4.0 |
| Fermion Phonon-2 (`phonon2`) | **English only** (hard-coded) | Apple silicon (MLX), x86-64/Arm CPU, CUDA | `pip install fermion-research` + platform runtime; weights CC-BY-4.0, CLI licence unknown |

Setup examples:

```sh
# whisper.cpp
nix shell nixpkgs#whisper-cpp
curl -LO https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo.bin
export ARCHIVR_TRANSCRIBE_ENGINES=whisper ARCHIVR_WHISPER_MODEL=$PWD/ggml-large-v3-turbo.bin

# Parakeet via parakeet-mlx (Apple silicon), wrapper from spec Appendix A.3
export ARCHIVR_TRANSCRIBE_ENGINES=parakeet ARCHIVR_PARAKEET_CLI=/opt/transcribe/parakeet.py

# Phonon-2 (vendor package; Apple silicon shown)
python3 -m venv /opt/transcribe && /opt/transcribe/bin/pip install fermion-research mlx mlx-audio mlx-lm soundfile scipy zstandard
export ARCHIVR_TRANSCRIBE_ENGINES=phonon2 ARCHIVR_PHONON2_CLI=/opt/transcribe/bin/fermion
```

**Script contract** (Whisper `script` backend and Parakeet). Archivr runs
`<script> --input <job>/audio.wav --output <job>/transcript.vtt --model <model> [--language <xx>]`. The script exits 0
only after writing WebVTT to `--output`, may write a detected language code to `<output>.lang`, treats `--language` as
a hint, writes nothing outside the output directory except model caches, and must tolerate SIGKILL on timeout. The
audio is already 16 kHz mono PCM WAV. Reference wrappers are in the spec's Appendix A.

Notes:

- One transcription job runs at a time per server; others wait inside their own timeout budget.
- Audio comes from the archived media or a yt-dlp audio download, converted by ffmpeg to a temp WAV (~115 MB per hour
  of audio) that is deleted afterwards.
- `ARCHIVR_TRANSCRIBE_TIMEOUT` (default 3600 s) bounds the whole job: audio, ffmpeg and the engine.
- The transcript is stored as a `subtitle` artifact with metadata `kind: "transcribed"`, `origin: "transcription"`,
  `engine` and `model` (a model path is reduced to its file name). It ranks below manual subtitles and above
  auto-generated ones, and later summaries reuse it without transcribing again.
- Python engines download weights on first use, so the server user needs a writable `HOME`/cache directory.

Design and deviations: [Local transcription design](../design/2026-10-05-local-transcription-fallback.md).

### Crawling a site

A web page URL can be captured together with the pages it links to, archive.is-style for a whole docs site. Tick
**Crawl linked pages** under the URL in the capture dialog. The result is one **site** entry whose children are the
archived pages (and linked files), the start page first, in the order they were reached.

| Option | Default | Meaning |
|---|---|---|
| Depth | 3 (max 10) | How many links away from the start page to follow. |
| Max pages | 100 (max 1000) | How many pages and files to archive, the start page included. |
| Scope | This section | **This section** follows links under the start page's directory (`https://host/en/latest/` for `https://host/en/latest/index.html`); **Whole site** follows every link on the host. `www.` and `http`/`https` variants count as the same host. |
| Respect robots.txt | on | Skips paths the site's `robots.txt` disallows for `archivr` (or `*`) and honours its `Crawl-delay` (up to 60 s). If `robots.txt` cannot be fetched (server error or network failure), only the start page is archived. |
| Include linked files | on | Archives in-scope PDFs, images, archives and other non-HTML links as file children. |
| Max file size | 0 = no limit | Files larger than this are skipped. |

Admins set the defaults in **Settings → Instance → Crawling**; each capture can override them. Pages are fetched one
at a time, with at least one second between visits to each origin. Logout links, `wp-admin`/`wp-login.php`, `cdn-cgi` and wiki edit/history links are
never followed, nor are stylesheets, scripts and fonts. Crawls never go through the Freedium mirror, whatever the
Freedium toggle says.

While a crawl runs, its row in the entry list shows the progress and a **Stop** button. Stopping finishes the current
page and keeps everything archived so far. When it finishes, a notification summarises what was archived, failed or
skipped.

Opening the site entry previews the start page. Links between archived pages of the same crawl open the archived
copies inside the preview; every other link opens the live site in a new tab.

#### Links outside the crawl

By default a crawl only follows links inside its scope. **External links** in the crawl options also lets it capture
pages on other sites, and pages on the same site outside **This section**:

| Setting | What happens to outside links |
|---|---|
| Off (default) | They are not followed. |
| Ask me | They wait for your decision. Nothing is fetched from them until you approve. |
| Approve all | They are followed automatically, within every limit below. |

With **Ask me**, the crawl keeps archiving the pages it is allowed to and then waits, for as long as needed. Its row
in the entry list says **Awaiting review** and shows how many links are waiting; **View** opens the crawl monitor.
Waiting uses no browser or server worker, survives a server restart, and pages already archived can be previewed
in the meantime.

The monitor shows the crawl as columns, one per link depth: in-scope pages, same-site pages outside the section, and
other sites grouped by host. Select a page to see where it was linked from and the text around the link.

- **Approve** archives the page and follows its links on the same site, for as many levels as the depth limit
  leaves. A page found at depth 3 of 5 can go 2 levels further. Links to yet another site wait for review again.
  Files only have **Approve**.
- **Page only** archives the page without following its links.
- **Deny** skips the page. **Deny host** skips every current and future link to that host. Neither is undone by
  a later bulk approval.
- On a host, **Approve ★** approves the suggested links and **All** approves every waiting link.
- **Approve branch** and **Deny branch** apply to everything found below one page. A page that can also be
  reached through another approved page keeps that approval.
- **Approve all pending** and **Pre-approve future external** in the ⋯ menu approve in bulk.
- **Undo** reverts an approval whose pages haven't started downloading.
- **Queue** lists every waiting link with filters and keyboard shortcuts:
  `j`/`k` to move, `a` to approve, `p` for page only, `d` to deny, `Space` to preview.

**Finish crawl** ends the crawl, keeps everything archived and skips the links still waiting. **Stop crawl** ends it
the same way but records it as stopped; a page that is already downloading finishes first.

At most **30 pages per external site** are archived (**Pages per external site**, `0` for no per-site limit). The
crawl's page limit still applies to the whole crawl. Approving more links of a site than it has room for queues the
most promising ones, and the rest keep waiting with a note.

If the server has an AI provider configured for link suggestions, **Suggest which links to keep** marks waiting links
as recommended (★), maybe, or likely skip. This sends link addresses and the text around them to that provider. The
suggestions never approve anything. Navigation, footer, share and login links are always marked as likely skips
locally, without a provider.

Archived pages on other sites open inside the preview like any other page of the crawl.

**What the server fetches.** Before you approve a link, the server does not visit it, check it, or follow a redirect
to it. Pages you approved still load their own images, styles, scripts and frames. Your browser session and
cookies captured with the start page are only sent to that site. Cookie rules are only sent to other sites when their
URL pattern matches. Private and local network destinations, including private starting URLs, require an
administrator's explicit `ARCHIVR_CRAWL_ALLOW_PRIVATE` allowlist
(see [Configuration](configuration.md)).

- **API:** `"crawl": true` in the `POST /api/archives/:id/captures` body, with optional `crawl_max_depth`,
  `crawl_max_pages`, `crawl_scope` (`prefix` | `host`), `crawl_respect_robots`, `crawl_include_files` and
  `crawl_max_file_mib`, plus `crawl_external_mode` (`off` | `prompt` | `preapprove_all`),
  `crawl_max_pages_per_external_host` and `crawl_classify_external`. Progress is in the job's `notes_json.crawl`
  and its `crawl` field; review goes through `/api/archives/:id/capture_jobs/:job_uid/crawl/…`;
  `POST /api/archives/:id/capture_jobs/:job_uid/cancel` stops it.
- **CLI:** `archivr archive --crawl [--crawl-depth N] [--crawl-max-pages N] [--crawl-scope prefix|host]
  [--ignore-robots] [--crawl-no-files] [--crawl-max-file-mib N] [--external-links off|preapprove-all]
  [--crawl-max-pages-per-external-host N] <url>`. The CLI can't wait for review; use the web UI or MCP for
  **Ask me**.
- **MCP:** `capture_url` takes the same crawl options; `get_crawl_tree`, `list_crawl_nodes`,
  `decide_crawl_links` and `classify_crawl_links` review a waiting crawl.

### What an archived page keeps

Web page snapshots keep the page's own scripts, fonts, embedded frames (for example WordPress post cards), content
that is only shown at other screen widths or after a click (menus, search boxes, dialogs), and its videos and audio
(up to 512 MiB per file and 2 GiB per page; larger media keeps its live URL). When you view a page, its scripts run in
an isolated sandbox: menus, toggles, copy buttons and players work, but the page cannot reach your archivr session,
and anything it would load from the network at view time (search results, comments, analytics) is blocked. Untick
**Scripts** in the preview toolbar to see the static snapshot exactly as it was captured. Reader-mode and Freedium
captures stay static.

### Capture purpose

Every capture — URL, uploaded file, crawl, playlist/channel, or pasted text — accepts an optional **Purpose** (up to
4000 characters after trimming) to record why something was saved or which part matters.

- **Web UI & extension:** **Advanced options → Purpose** in the capture dialog, or **Add purpose** / **Edit purpose**
  in the entry detail panel (`Purpose`). Blank input clears it.
- **API:** `"note": "..."` on `POST /api/archives/:id/captures` or `POST /api/archives/:id/captures/text`; `PUT
  /api/archives/:id/entries/:uid/note` with `{"note": "..." | null}` sets or clears it later (returned as `note` on
  `GET /api/archives/:id/entries/:uid`).
- **CLI:** `archivr archive --purpose "..." <locator>` (`--note` also accepted).

The purpose is attached to the top-level entry (for playlists, channels, and crawls, the container entry). Re-archiving
or syncing without one leaves any existing purpose untouched; supplying a new non-empty one replaces it. It is matched
by free-text search, included in HTML and Markdown exports, and passed as user context (never instructions) when
generating an LLM summary.

### Text notes

Not every capture has a URL. **Add text** in the capture dialog takes a title and a body and turns them into a
self-contained entry — useful for a scrap of prose, a quote, or a note attached to the surrounding archive. The
body is stored verbatim; no network fetch happens.

Two body types are accepted: `text/markdown` (saved as `.md`) and `text/plain` (saved as `.txt`). Anything else is
rejected. The body lands in `store/raw/…` under its SHA3-256 content hash, exactly like every other capture, so an
identical note captured twice is stored once.

Text notes have no synthetic source URL: the original-URL field stays empty rather than inventing a `text:` locator.

### Capture deep links

`/?archive=<id>&capture=<encoded-locator>` opens the capture dialog prefilled with the locator for the mounted archive
`<id>`. The link waits for login, requires a valid mounted archive, opens once and never submits automatically; the
`capture` parameter is removed after opening.
