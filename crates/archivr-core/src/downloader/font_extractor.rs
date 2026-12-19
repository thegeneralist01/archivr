use anyhow::Result;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use regex::Regex;
use std::path::Path;

#[derive(Debug, Clone)]
pub struct ExtractedFont {
    /// SHA3-256 hex of the raw font bytes.
    pub sha256: String,
    /// File extension including leading dot, e.g. `".woff2"`.
    pub ext: String,
    /// Size in bytes of the decoded font.
    pub byte_size: i64,
    /// Store-relative path, e.g. `"raw/a/b/abc...woff2"`.
    pub raw_relpath: String,
}

/// Scans CSS `url(...)` values for base64 font data URIs (including MIME
/// parameters), decodes each font, stores it in `{store_path}/raw/`, and rewrites the src
/// to `/api/archives/{archive_id}/blobs/{sha256}`.
///
/// Returns `(rewritten_html, Vec<ExtractedFont>)`. Each occurrence is reported
/// individually; ingestion deduplicates both files and blob metadata.
pub fn extract_and_rewrite(
    conn: &rusqlite::Connection,
    html: &str,
    store_path: &Path,
    archive_id: &str,
) -> Result<(String, Vec<ExtractedFont>)> {
    // Match the whole CSS url(), not standalone data URIs elsewhere in the HTML.
    // Separate alternatives keep single/double quotes paired correctly.
    let re = Regex::new(
        r#"(?i)url\(\s*(?:"(?P<double>data:(?:font|application)/[^"]+)"|'(?P<single>data:(?:font|application)/[^']+)'|(?P<bare>data:(?:font|application)/[^)\s]+))\s*\)"#,
    )?;

    let mut fonts = Vec::new();
    let rewritten = re.replace_all(html, |caps: &regex::Captures| {
        let data = caps
            .name("double")
            .or_else(|| caps.name("single"))
            .or_else(|| caps.name("bare"))
            .unwrap()
            .as_str();
        let Some((metadata, b64_data)) = data[5..].split_once(',') else {
            return caps[0].to_string();
        };
        let Some((parameters, encoding)) = metadata.rsplit_once(';') else {
            return caps[0].to_string();
        };
        if !encoding.eq_ignore_ascii_case("base64") {
            return caps[0].to_string();
        }
        let mime = parameters
            .split(';')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        let known_ext = mime_to_ext(&mime);
        if known_ext.is_none() && mime != "application/octet-stream" && !mime.contains("font") {
            return caps[0].to_string();
        }

        let bytes = match B64.decode(b64_data) {
            Ok(b) => b,
            Err(_) => return caps[0].to_string(), // corrupt base64 — leave as-is
        };
        let Some(ext) = known_ext.or_else(|| sniff_font_ext(&bytes)) else {
            return caps[0].to_string();
        };

        let blob = match crate::ingest::ingest_bytes(
            conn,
            store_path,
            &bytes,
            ext.strip_prefix('.'),
            Some(&mime),
        ) {
            Ok(blob) => blob,
            Err(error) => {
                eprintln!("warn: failed to ingest page font: {error:#}");
                return caps[0].to_string();
            }
        };
        let sha256 = blob.sha256;
        let raw_relpath = blob.raw_relpath;
        fonts.push(ExtractedFont {
            sha256: sha256.clone(),
            ext: ext.to_string(),
            byte_size: bytes.len() as i64,
            raw_relpath,
        });

        format!("url(/api/archives/{archive_id}/blobs/{sha256})")
    });

    Ok((rewritten.into_owned(), fonts))
}

fn mime_to_ext(mime: &str) -> Option<&'static str> {
    match mime {
        "font/woff2" | "application/font-woff2" | "application/x-font-woff2" => Some(".woff2"),
        "font/woff" | "application/font-woff" | "application/x-font-woff" => Some(".woff"),
        "font/ttf"
        | "font/truetype"
        | "font/sfnt"
        | "application/font-sfnt"
        | "application/x-font-truetype"
        | "application/x-font-ttf" => Some(".ttf"),
        "font/otf" | "font/opentype" | "application/x-font-opentype" | "application/x-font-otf" => {
            Some(".otf")
        }
        "application/vnd.ms-fontobject" => Some(".eot"),
        _ => None,
    }
}

fn sniff_font_ext(bytes: &[u8]) -> Option<&'static str> {
    match bytes.get(..4)? {
        b"wOF2" => Some(".woff2"),
        b"wOFF" => Some(".woff"),
        b"\0\x01\0\0" | b"true" => Some(".ttf"),
        b"OTTO" => Some(".otf"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn html_with_woff2_font() -> String {
        let font_b64 = B64.encode(b"WOFF2FAKEDATA");
        format!(
            "<style>@font-face{{font-family:Test;\
             src:url(data:font/woff2;base64,{font_b64})}}</style>\
             <p>Hello</p>"
        )
    }

    #[test]
    fn replaces_data_url_with_api_url() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("raw")).unwrap();

        let html = html_with_woff2_font();
        let (rewritten, fonts) = extract_and_rewrite(
            &crate::database::test_connection(),
            &html,
            tmp.path(),
            "myarchive",
        )
        .unwrap();

        assert_eq!(fonts.len(), 1, "should extract one font");
        let font = &fonts[0];
        assert_eq!(font.ext, ".woff2");
        assert_eq!(font.byte_size, b"WOFF2FAKEDATA".len() as i64);
        assert!(!font.sha256.is_empty());
        assert!(
            !rewritten.contains("data:font"),
            "data URL must be gone from HTML"
        );
        assert!(
            rewritten.contains(&format!("/api/archives/myarchive/blobs/{}", font.sha256)),
            "rewritten HTML must contain the local API URL"
        );
    }

    #[test]
    fn font_file_is_written_to_raw_store() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("raw")).unwrap();

        let html = html_with_woff2_font();
        let (_, fonts) = extract_and_rewrite(
            &crate::database::test_connection(),
            &html,
            tmp.path(),
            "myarchive",
        )
        .unwrap();

        let font = &fonts[0];
        let raw_path = tmp.path().join(&font.raw_relpath);
        assert!(raw_path.exists(), "font file must exist at raw_relpath");
        let written = std::fs::read(&raw_path).unwrap();
        assert_eq!(written, b"WOFF2FAKEDATA");
    }

    #[test]
    fn deduplicates_identical_fonts() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("raw")).unwrap();

        let font_b64 = B64.encode(b"SAMEDATA");
        let html = format!(
            "<style>\
             @font-face{{font-family:A;src:url(data:font/woff2;base64,{font_b64})}}\
             @font-face{{font-family:B;src:url(data:font/woff2;base64,{font_b64})}}\
             </style>"
        );
        let (_, fonts) =
            extract_and_rewrite(&crate::database::test_connection(), &html, tmp.path(), "x")
                .unwrap();
        assert_eq!(fonts.len(), 2);
        assert_eq!(fonts[0].sha256, fonts[1].sha256);
        let raw_path = tmp.path().join(&fonts[0].raw_relpath);
        assert!(raw_path.exists());
    }

    #[test]
    fn html_without_font_data_urls_is_unchanged() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("raw")).unwrap();

        let html = "<style>body { color: red; }</style><p>no fonts</p>";
        let (rewritten, fonts) =
            extract_and_rewrite(&crate::database::test_connection(), html, tmp.path(), "x")
                .unwrap();
        assert_eq!(fonts.len(), 0);
        assert_eq!(rewritten, html);
    }

    #[test]
    fn extracts_parameterized_and_quoted_font_urls() {
        let tmp = tempfile::tempdir().unwrap();
        let data = B64.encode(b"wOFFfont");
        for value in [
            format!("url(data:application/x-font-woff;charset=utf-8;base64,{data})"),
            format!("url( \"data:application/x-font-woff;charset=utf-8;base64,{data}\" )"),
            format!("url( 'data:application/x-font-woff;base64,{data}' )"),
        ] {
            let html = format!("<style>@font-face{{src:{value}}}</style><p>{data}</p>");
            let (rewritten, fonts) =
                extract_and_rewrite(&crate::database::test_connection(), &html, tmp.path(), "x")
                    .unwrap();
            assert_eq!(fonts[0].ext, ".woff");
            assert!(rewritten.contains(&format!(
                "src:url(/api/archives/x/blobs/{})",
                fonts[0].sha256
            )));
            assert!(rewritten.ends_with(&format!("<p>{data}</p>")));
        }
    }

    #[test]
    fn extracts_legacy_font_mime_aliases() {
        let tmp = tempfile::tempdir().unwrap();
        let data = B64.encode(b"font bytes");
        for (mime, ext) in [
            ("application/x-font-woff2", ".woff2"),
            ("font/sfnt", ".ttf"),
            ("application/font-sfnt", ".ttf"),
            ("application/x-font-ttf", ".ttf"),
            ("application/x-font-otf", ".otf"),
        ] {
            let html = format!("<style>@font-face{{src:url(data:{mime};base64,{data})}}</style>");
            let (_, fonts) =
                extract_and_rewrite(&crate::database::test_connection(), &html, tmp.path(), "x")
                    .unwrap();
            assert_eq!(fonts[0].ext, ext);
        }
    }

    #[test]
    fn extracts_eot_font() {
        let tmp = tempfile::tempdir().unwrap();
        let data = B64.encode(b"EOTFONT");
        let html = format!(
            "<style>@font-face{{src:url(data:application/vnd.ms-fontobject;base64,{data})}}</style>"
        );
        let (_, fonts) =
            extract_and_rewrite(&crate::database::test_connection(), &html, tmp.path(), "x")
                .unwrap();
        assert_eq!(fonts[0].ext, ".eot");
        assert_eq!(
            fs::read(tmp.path().join(&fonts[0].raw_relpath)).unwrap(),
            b"EOTFONT"
        );
    }

    #[test]
    fn sniffs_octet_stream_and_unknown_font_mimes() {
        let tmp = tempfile::tempdir().unwrap();
        for (bytes, ext) in [
            (b"wOF2data".as_slice(), ".woff2"),
            (b"wOFFdata".as_slice(), ".woff"),
            (b"\0\x01\0\0data".as_slice(), ".ttf"),
            (b"truedata".as_slice(), ".ttf"),
            (b"OTTOdata".as_slice(), ".otf"),
        ] {
            for mime in [
                "application/octet-stream",
                "font/unknown",
                "application/x-font-unknown",
            ] {
                let data = B64.encode(bytes);
                let html =
                    format!("<style>@font-face{{src:url(data:{mime};base64,{data})}}</style>");
                let (_, fonts) = extract_and_rewrite(
                    &crate::database::test_connection(),
                    &html,
                    tmp.path(),
                    "x",
                )
                .unwrap();
                assert_eq!(fonts[0].ext, ext);
            }
        }
    }

    #[test]
    fn leaves_non_font_octet_stream_and_standalone_data_uris_untouched() {
        let tmp = tempfile::tempdir().unwrap();
        let data = B64.encode(b"not a font");
        let html = format!(
            "<style>.x{{background:url( 'data:application/octet-stream;base64,{data}' )}}</style>"
        );
        let (rewritten, fonts) =
            extract_and_rewrite(&crate::database::test_connection(), &html, tmp.path(), "x")
                .unwrap();
        assert!(fonts.is_empty());
        assert_eq!(rewritten, html);
        let standalone = format!(
            "<a href=\"data:font/woff2;base64,{}\">font</a>",
            B64.encode(b"wOF2font")
        );
        let (rewritten, fonts) = extract_and_rewrite(
            &crate::database::test_connection(),
            &standalone,
            tmp.path(),
            "x",
        )
        .unwrap();
        assert!(fonts.is_empty());
        assert_eq!(rewritten, standalone);
    }

    #[test]
    fn ttf_font_gets_correct_extension() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("raw")).unwrap();

        let font_b64 = B64.encode(b"TTFDATA");
        let html = format!("<style>@font-face{{src:url(data:font/ttf;base64,{font_b64})}}</style>");
        let (_, fonts) =
            extract_and_rewrite(&crate::database::test_connection(), &html, tmp.path(), "x")
                .unwrap();
        assert_eq!(fonts[0].ext, ".ttf");
    }
}
