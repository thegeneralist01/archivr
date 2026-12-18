//! Capture notes: optional user-written context stored with an entry — why it
//! was archived, or which part of it matters. Shown with the entry, matched by
//! free-text search and passed to summary providers as user context.

use anyhow::{Result, bail};

/// Upper bound on a note, in Unicode scalar values after trimming.
pub const MAX_NOTE_CHARS: usize = 4000;

/// Normalizes user input for storage: trims surrounding whitespace, maps a
/// blank note to `None` (no note) and rejects notes over [`MAX_NOTE_CHARS`].
pub fn normalize(raw: Option<&str>) -> Result<Option<String>> {
    let Some(note) = raw.map(str::trim).filter(|n| !n.is_empty()) else {
        return Ok(None);
    };
    if note.chars().count() > MAX_NOTE_CHARS {
        bail!("note must not exceed {MAX_NOTE_CHARS} characters");
    }
    Ok(Some(note.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blank_or_absent_is_no_note() {
        assert_eq!(normalize(None).unwrap(), None);
        assert_eq!(normalize(Some("")).unwrap(), None);
        assert_eq!(normalize(Some(" \n\t ")).unwrap(), None);
    }

    #[test]
    fn trims_but_keeps_inner_line_breaks() {
        assert_eq!(
            normalize(Some("  the second chart\n matters  ")).unwrap(),
            Some("the second chart\n matters".to_string())
        );
    }

    #[test]
    fn limit_counts_characters_not_bytes() {
        let at_limit = "é".repeat(MAX_NOTE_CHARS);
        assert_eq!(normalize(Some(&at_limit)).unwrap(), Some(at_limit.clone()));
        let over = format!("{at_limit}é");
        assert!(normalize(Some(&over)).is_err());
    }
}
