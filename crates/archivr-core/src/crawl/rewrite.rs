//! Serve-time link rewriting for archived crawl pages.

use std::{cell::RefCell, collections::HashMap};

use lol_html::{RewriteStrSettings, element, html_content::ContentType, rewrite_str};
use reqwest::Url;

use super::url::page_key;
use crate::downloader::singlefile::html_attr_decode;

/// lol_html escapes `"` in attribute values but not `&`.
fn escape_amp(value: &str) -> String {
    value.replace('&', "&amp;")
}

fn escape_text(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Points links to pages of the same crawl at their archived copies (`targets`
/// maps [`page_key`] → archived URL) and opens every other web link on the
/// live site in a new tab. Removes `<base>` so root-relative archive URLs stay
/// on the archivr origin, and records `original_url` in a meta tag.
pub fn rewrite_page_links(
    html: &str,
    page_url: &str,
    targets: &HashMap<String, String>,
    original_url: &str,
) -> anyhow::Result<String> {
    let Ok(page) = Url::parse(page_url) else {
        return Ok(html.to_string());
    };
    let base = RefCell::new(page);
    let meta = format!(
        r#"<meta name="archivr-original-url" content="{}">"#,
        escape_text(original_url)
    );
    let output = rewrite_str(
        html,
        RewriteStrSettings::new()
            .append_element_content_handler(element!("base[href]", |el| {
                if let Some(href) = el.get_attribute("href") {
                    let decoded = html_attr_decode(href.trim());
                    let resolved = base.borrow().join(&decoded);
                    if let Ok(resolved) = resolved {
                        *base.borrow_mut() = resolved;
                    }
                }
                el.remove();
                Ok(())
            }))
            .append_element_content_handler(element!("a[href], area[href]", |el| {
                let Some(raw) = el.get_attribute("href") else {
                    return Ok(());
                };
                let decoded = html_attr_decode(&raw);
                let href = decoded.trim();
                if href.is_empty() || href.starts_with('#') {
                    return Ok(());
                }
                let Ok(resolved) = base.borrow().join(href) else {
                    return Ok(());
                };
                if !matches!(resolved.scheme(), "http" | "https") {
                    return Ok(());
                }
                match targets.get(&page_key(&resolved)) {
                    Some(target) => {
                        let value = match resolved.fragment() {
                            Some(fragment) => format!("{target}#{fragment}"),
                            None => target.clone(),
                        };
                        el.set_attribute("href", &escape_amp(&value))?;
                    }
                    None => {
                        el.set_attribute("href", &escape_amp(resolved.as_str()))?;
                        el.set_attribute("target", "_blank")?;
                        el.set_attribute("rel", "noopener noreferrer")?;
                    }
                }
                Ok(())
            }))
            .append_element_content_handler(element!("head", |el| {
                el.append(&meta, ContentType::Html);
                Ok(())
            })),
    )?;
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn targets() -> HashMap<String, String> {
        let mut map = HashMap::new();
        for (url, target) in [
            (
                "https://example.com/en/latest/a.html",
                "/api/archives/x/entries/a/artifacts/0",
            ),
            (
                "https://example.com/en/latest/",
                "/api/archives/x/entries/root/artifacts/0",
            ),
            (
                "https://example.com/en/latest/q?x=1&y=2",
                "/api/archives/x/entries/q/artifacts/1",
            ),
        ] {
            map.insert(page_key(&Url::parse(url).unwrap()), target.to_string());
        }
        map
    }

    fn rewrite(html: &str) -> String {
        rewrite_page_links(
            html,
            "https://example.com/en/latest/index.html",
            &targets(),
            "https://example.com/en/latest/index.html?a=1&b=2",
        )
        .unwrap()
    }

    #[test]
    fn crawl_rewrite_maps_relative_and_unquoted_links() {
        let out = rewrite(r#"<a href="a.html">A</a><a href=/en/latest/a.html>B</a>"#);
        assert_eq!(
            out.matches(r#"href="/api/archives/x/entries/a/artifacts/0""#)
                .count(),
            2,
            "{out}"
        );
        assert!(!out.contains("target="), "{out}");
    }

    #[test]
    fn crawl_rewrite_decodes_and_reescapes_ampersands() {
        let out = rewrite(
            r#"<a href="q?x=1&amp;y=2#sec">Q</a><a href="https://other.com/?a=1&amp;b=2">O</a>"#,
        );
        assert!(
            out.contains(r#"href="/api/archives/x/entries/q/artifacts/1#sec""#),
            "{out}"
        );
        assert!(
            out.contains(r#"href="https://other.com/?a=1&amp;b=2""#),
            "{out}"
        );
    }

    #[test]
    fn crawl_rewrite_keeps_fragment_and_marks_external() {
        let out = rewrite(
            r##"<a href="./#intro">Self</a><a href="https://github.com/openai">GH</a><a href="mailto:a@b.c">M</a><a href="#top">T</a>"##,
        );
        assert!(
            out.contains(r#"href="/api/archives/x/entries/root/artifacts/0#intro""#),
            "{out}"
        );
        assert!(
            out.contains(
                r#"href="https://github.com/openai" target="_blank" rel="noopener noreferrer""#
            ),
            "{out}"
        );
        assert!(out.contains(r#"href="mailto:a@b.c">"#), "{out}");
        assert!(out.contains(r##"href="#top">"##), "{out}");
    }

    #[test]
    fn crawl_rewrite_removes_base_and_adds_meta() {
        let out = rewrite(
            r#"<html><head><base href="https://example.com/en/latest/sub/"><title>t</title></head><body><a href="../a.html">A</a></body></html>"#,
        );
        assert!(!out.contains("<base"), "{out}");
        assert!(
            out.contains(r#"href="/api/archives/x/entries/a/artifacts/0""#),
            "{out}"
        );
        assert!(
            out.contains(r#"<meta name="archivr-original-url" content="https://example.com/en/latest/index.html?a=1&amp;b=2"></head>"#),
            "{out}"
        );
    }

    #[test]
    fn crawl_rewrite_unparseable_page_url_is_identity() {
        let html = r#"<a href="a.html">A</a>"#;
        assert_eq!(
            rewrite_page_links(html, "not a url", &targets(), "x").unwrap(),
            html
        );
    }
}
