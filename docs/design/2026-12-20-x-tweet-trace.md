# X Tweet Trace (`tweet_trace`) and Dialog Capture Modes

**Date:** 2026-12-20  
**Status:** Implemented

## Problem

X/Twitter captures supported a single post (`tweet:ID` / `x.com/.../status/ID`) and a linear upward reply thread (`x:thread:ID`). Both stop short when a writer splits ideas across self-replies, side-branches, earlier posts quoted later, or quoted posts by other authors whose own replies and quotes carry essential context. Users also had to manually rewrite pasted X links into `x:thread:ID` to archive a thread from the Capture dialog.

## Design

### 1. Capture modes and locators

`CaptureDialog` detects X/Twitter status URLs and shorthands (`tweetStatusId` in `apps/web/src/captureRequests.js`, shared with the Chrome extension) and renders **Thread** and **Trace** checkboxes below the locator rows:

- **Thread** (`x:thread:ID`): captures the upward reply chain (`Source::TweetThread`, `entity_kind = "tweet_thread"`).
- **Trace** (`x:trace:ID`, plus `x:tweet:ID:trace`, `x:thread:ID:trace`, and `twitter:`/`tweet:` scheme equivalents): captures the connected tweet trace (`Source::TweetTrace`, `entity_kind = "tweet_trace"`). Checking **Trace** checks and disables **Thread**, because a trace includes the author's reply chain.

### 2. Graph expansion (`crates/archivr-core/src/tweet_trace.rs`)

Starting from target tweet $T$ by numeric `author.id` $A$ (matched by ID rather than screen name so handle changes do not split a component):

1. **Same-author upward replies:** follow `in_reply_to_status_id` upward only when the parent post's `author_id` matches the current component's author.
2. **Same-author downward replies:** fetch direct replies to each included post via `TweetDetail` (with pagination cursors up to 5 pages per post) and keep replies written by the current component's author.
3. **Quotes:**
   - Quotes of another post by the same author expand inside the current component.
   - Quotes of a post by another author $B$ queue a new component at `hop + 1`, expanding upward/downward replies and quotes for $B$'s `author_id`.

Limits default to `300` posts (`ARCHIVR_TWEET_TRACE_MAX_POSTS`), unlimited cross-author quote hops (`ARCHIVR_TWEET_TRACE_MAX_HOPS` optional), and `600` worker requests (`ARCHIVR_TWEET_TRACE_MAX_REQUESTS`). When expansion stops due to a cap or encounters deleted/private linked posts, `source_metadata_json.trace` records `{posts, authors, truncated, missing}`.

### 3. Downward self-quote limitation

Live probing showed X's `SearchTimeline` requires live anti-bot `x-client-transaction-id` signatures and `UserTweetsAndReplies`'s current queryId is no longer embedded in the web client chunks, while `TweetDetail` continues to work with existing cookie credentials (`ARCHIVR_TWITTER_CREDENTIALS_FILE` or browser cookies). Trace uses `TweetDetail` over a persistent `--trace-worker` JSON-lines subprocess in `vendor/twitter/scrape_user_tweet_contents.py`. As a consequence, a post where an author later quotes one of their own posts without replying in the same conversation is only discovered when a reply also connects it. Both the Capture dialog and `TweetPreview` header state this limitation explicitly.

### 4. Rendering, titles, search, and export

- **Web preview:** `buildTweetForest` in `apps/web/src/components/tweetThread.js` groups reply trees into a forest (seed/ordered roots sorted chronologically) and `TweetPreview` displays `Trace · N posts · M authors` plus truncation/missing/self-quote notes.
- **Titles, search, summary, export, re-archive:** `archivr-core` indexes `tweet_trace` text in `summarizer.rs` / `search_index.rs`, supports LLM summaries and `generate_thread_title`, allows `perform_rearchive`, and exports all trees via `build_forest` in `export/model.rs` (`"Trace"` label in HTML export).
