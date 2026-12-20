//! Full-content search.
//!
//! Archived content (tweet and thread text, web page text, pasted text, subtitle
//! transcripts) is extracted once into `entry_search_text`, one row per
//! (entry, field). `entry_search_index` records which extractor version and which
//! artifact set produced those rows, so an entry is re-indexed when it gains or
//! loses artifacts (a fetched subtitle track, a re-capture) or when
//! [`INDEX_VERSION`] changes. [`index_pending`] does that work; the server runs it
//! in the background.
//!
//! Matching is case-insensitive substring matching with SQLite `LIKE` (ASCII case
//! folding, the same semantics as the metadata search). [`search_terms`] splits the
//! free text into terms; every term must match somewhere in the entry.

use std::collections::HashSet;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;

use crate::{archive::EntrySummary, blob_reader::BlobReader, database, subtitles, summarizer};

/// Bump to re-extract every entry after an extraction change.
pub const INDEX_VERSION: i64 = 1;
/// Text kept per field. Matches past this point are not found.
pub const MAX_FIELD_CHARS: usize = 400_000;
/// Free-text terms used per query; extra terms are ignored.
pub const MAX_TERMS: usize = 8;
/// Results that get match snippets; later results are returned without them.
pub const MAX_SNIPPET_HITS: usize = 100;
/// Match snippets per result.
pub const MAX_MATCHES_PER_HIT: usize = 3;

/// The entry's primary text: tweet and thread text, page text or pasted text.
pub const FIELD_CONTENT: &str = "content";
/// Every subtitle track reduced to plain text.
pub const FIELD_TRANSCRIPT: &str = "transcript";
/// The latest completed LLM summary (TL;DR, summary and tags).
pub const FIELD_SUMMARY: &str = "summary";
/// The capture note.
pub const FIELD_NOTE: &str = "note";

const SNIPPET_BEFORE: usize = 60;
const SNIPPET_CHARS: usize = 220;
const MAX_COUNT: usize = 999;

/// SQL for the artifact-set signature of entry alias `e`.
const ARTIFACT_SIG_SQL: &str = "(SELECT COUNT(*) || ':' || COALESCE(MAX(sig.id), 0) \
    FROM entry_artifacts sig WHERE sig.entry_id = e.id)";

/// One place a search matched inside an entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchMatch {
    /// [`FIELD_CONTENT`], [`FIELD_TRANSCRIPT`], [`FIELD_SUMMARY`] or [`FIELD_NOTE`].
    pub field: &'static str,
    /// Plain text around the first match, whitespace collapsed, with `…` where cut.
    pub snippet: String,
    /// Occurrences of any term in the whole field (capped at 999).
    pub count: usize,
    /// Set when the match is in a child entry (a playlist video, a crawled page).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub child_entry_uid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub child_title: Option<String>,
}

/// A search result: the entry row plus where its contents matched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchHit {
    #[serde(flatten)]
    pub entry: EntrySummary,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub matches: Vec<SearchMatch>,
}

/// Splits free text into search terms: whitespace-separated words, with
/// `"double quoted"` runs kept as one phrase. Terms are deduplicated
/// case-insensitively and capped at [`MAX_TERMS`].
pub fn search_terms(q: &str) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    let mut push = |raw: &str| {
        let term = raw.split_whitespace().collect::<Vec<_>>().join(" ");
        if !term.is_empty()
            && terms.len() < MAX_TERMS
            && !terms.iter().any(|t| t.eq_ignore_ascii_case(&term))
        {
            terms.push(term);
        }
    };
    let mut rest = q;
    while let Some(open) = rest.find('"') {
        rest[..open].split_whitespace().for_each(&mut push);
        let after = &rest[open + 1..];
        match after.find('"') {
            Some(close) => {
                push(&after[..close]);
                rest = &after[close + 1..];
            }
            None => {
                rest = after;
                break;
            }
        }
    }
    rest.split_whitespace().for_each(&mut push);
    terms
}

/// The `LIKE` pattern for `term`, with `\` as the escape character.
pub fn like_pattern(term: &str) -> String {
    let mut out = String::with_capacity(term.len() + 2);
    out.push('%');
    for c in term.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('%');
    out
}

/// SQL for the searchable text of the latest completed summary of entry alias
/// `alias`: TL;DR, summary and tags of the stored JSON, or the raw text when it is
/// not a JSON object. Pending and failed rows never count.
pub fn latest_summary_text_sql(alias: &str) -> String {
    format!(
        "COALESCE((SELECT CASE WHEN json_valid(s.summary_text) THEN \
            CASE WHEN json_type(s.summary_text) = 'object' THEN \
                COALESCE(json_extract(s.summary_text, '$.tldr'), '') || char(10) || \
                COALESCE(json_extract(s.summary_text, '$.summary'), '') || char(10) || \
                COALESCE((SELECT group_concat(tag.value, ', ') FROM json_each(s.summary_text, '$.tags') tag), '') \
            ELSE s.summary_text END \
          ELSE s.summary_text END \
          FROM entry_summaries s \
          WHERE s.entry_id = {alias}.id AND s.status = 'completed' AND s.summary_text IS NOT NULL \
          ORDER BY s.completed_at DESC, s.updated_at DESC, s.id DESC LIMIT 1), '')"
    )
}

/// Ids of entries whose index is missing or stale, newest first, skipping `skip`.
pub fn pending_entry_ids(conn: &Connection, limit: usize, skip: &HashSet<i64>) -> Result<Vec<i64>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT e.id FROM archived_entries e \
         LEFT JOIN entry_search_index s ON s.entry_id = e.id \
         WHERE s.entry_id IS NULL OR s.version != ?1 OR s.artifact_sig != {ARTIFACT_SIG_SQL} \
         ORDER BY e.id DESC LIMIT ?2"
    ))?;
    let fetch = (limit + skip.len()) as i64;
    let ids = stmt
        .query_map(rusqlite::params![INDEX_VERSION, fetch], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<i64>>>()?;
    Ok(ids
        .into_iter()
        .filter(|id| !skip.contains(id))
        .take(limit)
        .collect())
}

fn truncate_chars(text: String, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((cut, _)) => text[..cut].to_string(),
        None => text,
    }
}

/// Every usable subtitle track of the entry reduced to text, best-ranked first,
/// identical transcripts once.
fn transcripts_text(
    conn: &Connection,
    reader: &dyn BlobReader,
    entry_id: i64,
) -> Result<Option<String>> {
    let mut tracks: Vec<(u8, i64, String)> =
        database::list_entry_artifacts_by_role(conn, entry_id, subtitles::SUBTITLE_ARTIFACT_ROLE)?
            .into_iter()
            .filter(|a| {
                subtitles::artifact_format(
                    &a.relpath,
                    a.mime_type.as_deref().unwrap_or_default(),
                    a.metadata_json.as_deref(),
                )
                .is_some()
            })
            .map(|a| {
                let meta = subtitles::parse_subtitle_metadata(a.metadata_json.as_deref());
                (subtitles::subtitle_track_rank(&meta), a.id, a.relpath)
            })
            .collect();
    tracks.sort_by_key(|(rank, id, _)| (*rank, *id));

    let mut seen = HashSet::new();
    let mut parts = Vec::new();
    for (_, _, relpath) in tracks {
        let blob = reader.materialize(&relpath)?;
        let raw = std::fs::read_to_string(blob.path())
            .with_context(|| format!("failed to read {relpath}"))?;
        let transcript = subtitles::subtitle_to_transcript(&raw).trim().to_string();
        if !transcript.is_empty() && seen.insert(transcript.clone()) {
            parts.push(transcript);
        }
    }
    Ok((!parts.is_empty()).then(|| parts.join("\n\n")))
}

/// Extracts and stores the searchable text of one entry.
pub fn index_entry(conn: &Connection, reader: &dyn BlobReader, entry_id: i64) -> Result<()> {
    let Some((entity_kind, sig)) = conn
        .query_row(
            &format!(
                "SELECT e.entity_kind, {ARTIFACT_SIG_SQL} FROM archived_entries e WHERE e.id = ?1"
            ),
            [entry_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?
    else {
        return Ok(());
    };

    let content = match summarizer::artifact_text_content(conn, reader, entry_id, &entity_kind) {
        Ok(text) => Some(text),
        Err(e) if summarizer::is_unsupported_summary_content_error(&e) => None,
        Err(e) => return Err(e),
    };
    let transcript = transcripts_text(conn, reader, entry_id)?;

    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "DELETE FROM entry_search_text WHERE entry_id = ?1",
        [entry_id],
    )?;
    for (field, text) in [(FIELD_CONTENT, content), (FIELD_TRANSCRIPT, transcript)] {
        if let Some(text) = text.filter(|t| !t.trim().is_empty()) {
            tx.execute(
                "INSERT INTO entry_search_text (entry_id, field, text) VALUES (?1, ?2, ?3)",
                rusqlite::params![entry_id, field, truncate_chars(text, MAX_FIELD_CHARS)],
            )?;
        }
    }
    tx.execute(
        "INSERT INTO entry_search_index (entry_id, version, artifact_sig, indexed_at) \
         VALUES (?1, ?2, ?3, ?4) \
         ON CONFLICT(entry_id) DO UPDATE SET version = excluded.version, \
            artifact_sig = excluded.artifact_sig, indexed_at = excluded.indexed_at",
        rusqlite::params![
            entry_id,
            INDEX_VERSION,
            sig,
            chrono::Utc::now().to_rfc3339()
        ],
    )?;
    tx.commit()?;
    Ok(())
}

/// Indexes up to `limit` pending entries. An entry that fails (unreadable blob,
/// storage offline) is logged and added to `failed`, so it is retried only after
/// `failed` is cleared (a server restart). Returns how many entries were indexed.
pub fn index_pending(
    conn: &Connection,
    reader: &dyn BlobReader,
    limit: usize,
    failed: &mut HashSet<i64>,
) -> Result<usize> {
    let mut indexed = 0;
    for entry_id in pending_entry_ids(conn, limit, failed)? {
        match index_entry(conn, reader, entry_id) {
            Ok(()) => indexed += 1,
            Err(e) => {
                eprintln!("warn: content index failed for entry {entry_id}: {e:#}");
                failed.insert(entry_id);
            }
        }
    }
    Ok(indexed)
}

/// Byte ranges of every case-insensitive (ASCII folding) occurrence of `term`.
///
/// Byte-wise comparison with ASCII folding is exactly SQLite's `LIKE`; a match
/// always starts and ends on a char boundary because non-ASCII bytes compare exactly.
fn occurrences(hay: &str, term: &str) -> impl Iterator<Item = (usize, usize)> {
    let (hay, needle) = (hay.as_bytes(), term.as_bytes());
    let n = needle.len();
    let mut at = 0;
    std::iter::from_fn(move || {
        if n == 0 {
            return None;
        }
        while at + n <= hay.len() {
            let start = at;
            if hay[start..start + n].eq_ignore_ascii_case(needle) {
                at = start + n;
                return Some((start, start + n));
            }
            at += 1;
        }
        None
    })
}

fn floor_char(text: &str, mut i: usize) -> usize {
    while !text.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// A snippet around the earliest occurrence of any term, plus the total count.
pub fn snippet(text: &str, terms: &[String]) -> Option<(String, usize)> {
    let mut first: Option<usize> = None;
    let mut count = 0;
    for term in terms {
        for (start, _) in occurrences(text, term) {
            first = Some(first.map_or(start, |f| f.min(start)));
            count += 1;
            if count >= MAX_COUNT {
                break;
            }
        }
    }
    let first = first?;

    // Window in chars: SNIPPET_BEFORE before the match, SNIPPET_CHARS in total,
    // widened to whole words.
    let before_start = text[..first]
        .char_indices()
        .rev()
        .nth(SNIPPET_BEFORE - 1)
        .map_or(0, |(i, _)| i);
    let mut start = before_start;
    // Near the end of the text, start earlier so the window is still full
    // (short texts are shown whole).
    if text[start..].chars().count() < SNIPPET_CHARS {
        start = text
            .char_indices()
            .rev()
            .nth(SNIPPET_CHARS - 1)
            .map_or(0, |(i, _)| i)
            .min(start);
    }
    if start > 0 {
        // Begin at the next word so the snippet does not open mid-word.
        if let Some(space) = text[start..first].find(char::is_whitespace) {
            start += space;
        }
    }
    let mut end = text[start..]
        .char_indices()
        .nth(SNIPPET_CHARS)
        .map_or(text.len(), |(i, _)| start + i);
    if end < text.len()
        && let Some(space) = text[end..]
            .char_indices()
            .take(20)
            .find(|(_, c)| c.is_whitespace())
    {
        end += space.0;
    }
    let end = floor_char(text, end);
    let body = text[start..end]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let mut out = String::with_capacity(body.len() + 8);
    if start > 0 {
        out.push('…');
    }
    out.push_str(&body);
    if end < text.len() {
        out.push('…');
    }
    Some((out, count.min(MAX_COUNT)))
}

fn entry_texts(conn: &Connection, entry_id: i64) -> Result<Vec<(&'static str, String)>> {
    let (note, summary): (Option<String>, String) = conn.query_row(
        &format!(
            "SELECT e.note, {} FROM archived_entries e WHERE e.id = ?1",
            latest_summary_text_sql("e")
        ),
        [entry_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let mut stmt = conn.prepare(
        "SELECT field, text FROM entry_search_text WHERE entry_id = ?1 \
         ORDER BY CASE field WHEN 'content' THEN 0 ELSE 1 END",
    )?;
    let mut texts = stmt
        .query_map([entry_id], |row| {
            let field: String = row.get(0)?;
            let field = if field == FIELD_CONTENT {
                FIELD_CONTENT
            } else {
                FIELD_TRANSCRIPT
            };
            Ok((field, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    texts.push((FIELD_SUMMARY, summary));
    if let Some(note) = note {
        texts.push((FIELD_NOTE, note));
    }
    Ok(texts)
}

/// A child entry's indexed text that matched.
struct ChildText {
    entry_uid: String,
    title: Option<String>,
    field: &'static str,
    text: String,
}

/// The first child (in display order) whose indexed text matches any term.
fn matching_child(conn: &Connection, entry_id: i64, terms: &[String]) -> Result<Option<ChildText>> {
    let mut sql = String::from(
        "SELECT c.entry_uid, c.title, st.field, st.text FROM archived_entries c \
         JOIN entry_search_text st ON st.entry_id = c.id \
         WHERE c.parent_entry_id = ?1 AND (",
    );
    for i in 0..terms.len() {
        if i > 0 {
            sql.push_str(" OR ");
        }
        sql.push_str(&format!("st.text LIKE ?{} ESCAPE '\\'", i + 2));
    }
    sql.push_str(
        ") ORDER BY c.position IS NULL, c.position, c.id, \
         CASE st.field WHEN 'content' THEN 0 ELSE 1 END LIMIT 1",
    );
    let mut params: Vec<rusqlite::types::Value> = vec![entry_id.into()];
    params.extend(terms.iter().map(|t| like_pattern(t).into()));
    Ok(conn
        .query_row(&sql, rusqlite::params_from_iter(params), |row| {
            let field: String = row.get(2)?;
            let field = if field == FIELD_CONTENT {
                FIELD_CONTENT
            } else {
                FIELD_TRANSCRIPT
            };
            Ok(ChildText {
                entry_uid: row.get(0)?,
                title: row.get(1)?,
                field,
                text: row.get(3)?,
            })
        })
        .optional()?)
}

/// Where `terms` occur in the entry's contents: content, transcript, summary and
/// note, then (when none of those match) its first matching child.
pub fn entry_matches(
    conn: &Connection,
    entry_uid: &str,
    terms: &[String],
) -> Result<Vec<SearchMatch>> {
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    let Some(entry_id) = database::entry_id_for_uid(conn, entry_uid)? else {
        return Ok(Vec::new());
    };
    let mut matches: Vec<SearchMatch> = entry_texts(conn, entry_id)?
        .into_iter()
        .filter_map(|(field, text)| {
            snippet(&text, terms).map(|(snippet, count)| SearchMatch {
                field,
                snippet,
                count,
                child_entry_uid: None,
                child_title: None,
            })
        })
        .take(MAX_MATCHES_PER_HIT)
        .collect();
    if matches.is_empty()
        && let Some(child) = matching_child(conn, entry_id, terms)?
        && let Some((snippet, count)) = snippet(&child.text, terms)
    {
        matches.push(SearchMatch {
            field: child.field,
            snippet,
            count,
            child_entry_uid: Some(child.entry_uid),
            child_title: child.title,
        });
    }
    Ok(matches)
}

/// Adds match snippets to search results (the first [`MAX_SNIPPET_HITS`] only).
pub fn with_matches(
    conn: &Connection,
    entries: Vec<EntrySummary>,
    q: Option<&str>,
) -> Result<Vec<SearchHit>> {
    let terms = q.map(search_terms).unwrap_or_default();
    entries
        .into_iter()
        .enumerate()
        .map(|(i, entry)| {
            let matches = if i < MAX_SNIPPET_HITS {
                entry_matches(conn, &entry.entry_uid, &terms)?
            } else {
                Vec::new()
            };
            Ok(SearchHit { entry, matches })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        archive::{SearchEntriesQuery, search_entries},
        blob_reader::LocalBlobReader,
    };

    struct Fixture {
        _temp: tempfile::TempDir,
        paths: crate::archive::ArchivePaths,
        conn: Connection,
        user_id: i64,
        run_id: i64,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let paths = crate::archive::initialize_archive(
                temp.path(),
                &temp.path().join("store"),
                "Search test",
                false,
            )
            .unwrap();
            let conn = database::open_or_initialize(&paths.archive_path).unwrap();
            let user_id = database::ensure_default_user(&conn).unwrap();
            let run_id = database::create_archive_run(&conn, user_id, 1).unwrap().id;
            Fixture {
                _temp: temp,
                paths,
                conn,
                user_id,
                run_id,
            }
        }

        fn entry(
            &self,
            key: &str,
            entity: &str,
            title: &str,
            parent: Option<i64>,
        ) -> (i64, String) {
            let si = database::upsert_source_identity(
                &self.conn,
                "web",
                entity,
                Some(key),
                Some(&format!("https://example.test/{key}")),
                &format!("https://example.test/{key}"),
            )
            .unwrap();
            let entry = database::create_archived_entry(
                &self.conn,
                &database::NewEntry {
                    source_identity_id: si,
                    archive_run_id: self.run_id,
                    parent_entry_id: parent,
                    root_entry_id: parent,
                    created_by_user_id: self.user_id,
                    owned_by_user_id: self.user_id,
                    source_kind: "web".to_string(),
                    entity_kind: entity.to_string(),
                    title: Some(title.to_string()),
                    visibility: "private".to_string(),
                    representation_kind: "webpage".to_string(),
                    source_metadata_json: "{}".to_string(),
                    display_metadata_json: None,
                },
            )
            .unwrap();
            (entry.id, entry.entry_uid)
        }

        fn artifact(&self, entry_id: i64, role: &str, name: &str, body: &str, meta: Option<&str>) {
            let relpath = format!("raw/{name}");
            std::fs::write(self.paths.store_path.join(&relpath), body).unwrap();
            database::add_entry_artifact(
                &self.conn,
                &database::NewArtifact {
                    entry_id,
                    artifact_role: role.to_string(),
                    storage_area: "raw".to_string(),
                    relpath,
                    blob_id: None,
                    logical_path: None,
                    metadata_json: meta.map(str::to_string),
                },
            )
            .unwrap();
        }

        fn index_all(&self) -> usize {
            let reader = LocalBlobReader::new(&self.paths.store_path);
            index_pending(&self.conn, &reader, 100, &mut HashSet::new()).unwrap()
        }

        fn search(&self, q: &str) -> Vec<SearchHit> {
            let entries = search_entries(
                &self.conn,
                &SearchEntriesQuery {
                    q: Some(q.to_string()),
                    ..Default::default()
                },
            )
            .unwrap();
            with_matches(&self.conn, entries, Some(q)).unwrap()
        }
    }

    const VTT: &str =
        "WEBVTT\n\n00:00:01.000 --> 00:00:03.000\nwelcome to the orbital mechanics lecture\n";

    #[test]
    fn search_terms_split_words_and_keep_quoted_phrases() {
        assert_eq!(
            search_terms(r#"  rust "borrow  checker" Rust 50%"#),
            vec!["rust", "borrow checker", "50%"]
        );
        assert_eq!(search_terms(r#"open "quote"#), vec!["open", "quote"]);
        assert!(search_terms(r#""" "#).is_empty());
    }

    #[test]
    fn like_pattern_escapes_wildcards() {
        assert_eq!(like_pattern(r"50%_a\b"), r"%50\%\_a\\b%");
    }

    #[test]
    fn snippet_centres_on_first_match_and_counts_all_terms() {
        let text = format!(
            "{} needle here and NEEDLE there {}",
            "lead ".repeat(40),
            "tail ".repeat(80)
        );
        let (snip, count) = snippet(&text, &["needle".to_string()]).unwrap();
        assert_eq!(count, 2);
        assert!(snip.starts_with('…') && snip.ends_with('…'), "{snip}");
        assert!(snip.contains("needle here and NEEDLE there"), "{snip}");
        assert!(!snip.contains("  "));
        assert!(snippet("nothing to see", &["needle".to_string()]).is_none());
        // A short text is shown whole even when the match is near its end.
        let short = format!("{} the needle at the end.", "word ".repeat(30));
        let (snip, _) = snippet(&short, &["needle".to_string()]).unwrap();
        assert_eq!(snip, short.split_whitespace().collect::<Vec<_>>().join(" "));
        // Non-ASCII text around the match keeps char boundaries.
        let (snip, _) = snippet("ünïcödé ✓ match ✓ ünïcödé", &["MATCH".to_string()]).unwrap();
        assert_eq!(snip, "ünïcödé ✓ match ✓ ünïcödé");
    }

    #[test]
    fn indexed_page_tweet_and_transcript_text_is_searchable_with_snippets() {
        let fx = Fixture::new();
        let (page, page_uid) = fx.entry("page", "page", "Plain title", None);
        fx.artifact(
            page,
            "primary_media",
            "page.html",
            "<html><head><style>.zebra{}</style></head><body><p>The quick brown fox jumps.</p></body></html>",
            None,
        );
        let (thread, thread_uid) = fx.entry("thread", "tweet_thread", "Thread title", None);
        fx.artifact(
            thread,
            "raw_tweet_json",
            "t1.json",
            r#"{"full_text":"first post about kelp"}"#,
            None,
        );
        fx.artifact(
            thread,
            "raw_tweet_json",
            "t2.json",
            r#"{"full_text":"second post about forests"}"#,
            None,
        );
        let (video, video_uid) = fx.entry("video", "video", "Lecture", None);
        fx.artifact(
            video,
            "subtitle",
            "v.en.vtt",
            VTT,
            Some(r#"{"format":"vtt","language":"en","kind":"manual"}"#),
        );

        assert_eq!(fx.index_all(), 3);
        assert_eq!(fx.index_all(), 0, "nothing stays pending");

        let hits = fx.search("brown fox");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].entry.entry_uid, page_uid);
        assert_eq!(hits[0].matches[0].field, FIELD_CONTENT);
        assert_eq!(hits[0].matches[0].snippet, "The quick brown fox jumps.");
        assert!(
            fx.search("zebra").is_empty(),
            "style bodies are not indexed"
        );

        // Every term must match, possibly in different tweets of a thread.
        let hits = fx.search("kelp forests");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].entry.entry_uid, thread_uid);
        assert!(fx.search("kelp zebra").is_empty());

        let hits = fx.search("\"ORBITAL mechanics\"");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].entry.entry_uid, video_uid);
        assert_eq!(hits[0].matches[0].field, FIELD_TRANSCRIPT);
        assert_eq!(
            hits[0].matches[0].snippet,
            "welcome to the orbital mechanics lecture"
        );
    }

    #[test]
    fn new_artifacts_make_an_entry_pending_again() {
        let fx = Fixture::new();
        let (video, _) = fx.entry("video", "video", "Lecture", None);
        fx.index_all();
        assert!(fx.search("orbital").is_empty());
        fx.artifact(
            video,
            "subtitle",
            "v.en.vtt",
            VTT,
            Some(r#"{"format":"vtt","language":"en","kind":"auto"}"#),
        );
        assert_eq!(fx.index_all(), 1);
        assert_eq!(fx.search("orbital").len(), 1);
    }

    #[test]
    fn child_contents_surface_the_root_with_the_child_named() {
        let fx = Fixture::new();
        let (root, root_uid) = fx.entry("list", "playlist", "My playlist", None);
        let (child, child_uid) = fx.entry("child", "video", "Episode 3", Some(root));
        fx.artifact(
            child,
            "subtitle",
            "c.en.vtt",
            VTT,
            Some(r#"{"format":"vtt","language":"en"}"#),
        );
        fx.index_all();

        let hits = fx.search("orbital");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].entry.entry_uid, root_uid);
        let m = &hits[0].matches[0];
        assert_eq!(m.child_entry_uid.as_deref(), Some(child_uid.as_str()));
        assert_eq!(m.child_title.as_deref(), Some("Episode 3"));
    }

    #[test]
    fn summary_matches_its_text_not_its_json_keys() {
        let fx = Fixture::new();
        let (entry, _) = fx.entry("page", "page", "Plain title", None);
        let uid = database::upsert_pending_entry_summary(&fx.conn, entry, "test", None, "v1", "k")
            .unwrap();
        database::update_entry_summary_status(
            &fx.conn,
            &uid,
            "completed",
            Some(r#"{"tldr":"Short take on tides.","summary":"Long text.","tags":["oceans"]}"#),
            None,
        )
        .unwrap();

        let hits = fx.search("tides");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].matches[0].field, FIELD_SUMMARY);
        assert!(
            hits[0].matches[0]
                .snippet
                .starts_with("Short take on tides.")
        );
        assert_eq!(fx.search("oceans").len(), 1);
        assert!(fx.search("tldr").is_empty());
    }

    #[test]
    fn deleting_an_entry_removes_its_index_rows() {
        let fx = Fixture::new();
        let (page, uid) = fx.entry("page", "page", "Plain title", None);
        fx.artifact(page, "primary_media", "p.txt", "searchable words", None);
        fx.index_all();
        database::delete_entry(&fx.conn, &uid).unwrap();
        let rows: i64 = fx
            .conn
            .query_row(
                "SELECT (SELECT COUNT(*) FROM entry_search_text) + (SELECT COUNT(*) FROM entry_search_index)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rows, 0);
    }

    #[test]
    fn unreadable_entries_are_skipped_until_retried() {
        let fx = Fixture::new();
        let (page, _) = fx.entry("page", "page", "Plain title", None);
        fx.artifact(page, "primary_media", "gone.txt", "words", None);
        std::fs::remove_file(fx.paths.store_path.join("raw/gone.txt")).unwrap();
        let reader = LocalBlobReader::new(&fx.paths.store_path);
        let mut failed = HashSet::new();
        assert_eq!(
            index_pending(&fx.conn, &reader, 10, &mut failed).unwrap(),
            0
        );
        assert!(failed.contains(&page));
        assert!(pending_entry_ids(&fx.conn, 10, &failed).unwrap().is_empty());
        assert_eq!(
            pending_entry_ids(&fx.conn, 10, &HashSet::new()).unwrap(),
            vec![page]
        );
    }
}
