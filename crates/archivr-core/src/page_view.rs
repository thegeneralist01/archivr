//! Serve-time rewriting for opaque-origin archived page views.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
};

use lol_html::{RewriteStrSettings, element, html_content::ContentType, rewrite_str};
use reqwest::Url;

use crate::{
    crawl::{
        rewrite::{escape_amp, escape_text},
        url::page_key,
    },
    downloader::singlefile::html_attr_decode,
};

pub struct ViewRewrite<'a> {
    pub page_url: Option<&'a str>,
    pub original_url: Option<&'a str>,
    pub link_targets: &'a HashMap<String, String>,
    pub archive_id: &'a str,
    pub token: &'a str,
    pub bridge_script: &'a str,
}

/// Storage shims are installed only when the opaque origin denies native storage.
/// The bridge never reads or writes the host application's state.
pub const BRIDGE_SCRIPT: &str = r#"(function () {
    try {
        if (!window.__archivrStatic) {
            var generated = [];
            function sweep() {
                try {
                    var marked = document.querySelectorAll('[data-archivr-gen]');
                    var nodes = [], parents = [], counts = [];
                    for (var i = 0; i < marked.length; i++) {
                        var node = marked[i], ancestor = node.parentElement;
                        if (ancestor && ancestor.closest('[data-archivr-gen]')) { continue; }
                        nodes.push(node);
                        var parent = node.parentNode;
                        if (parents.indexOf(parent) === -1) {
                            parents.push(parent);
                            counts.push(parent.children.length);
                        }
                    }
                    for (var j = 0; j < nodes.length; j++) {
                        var child = nodes[j], owner = child.parentNode;
                        generated.push({
                            node: child,
                            parent: owner,
                            next: child.nextSibling,
                            count: counts[parents.indexOf(owner)]
                        });
                        owner.removeChild(child);
                    }
                } catch (ignore) {}
            }
            document.addEventListener('DOMContentLoaded', sweep);
            window.addEventListener('load', function () {
                window.setTimeout(function () {
                    try {
                        for (var i = 0; i < generated.length; i++) {
                            var saved = generated[i], parent = saved.parent;
                            if (parent.isConnected && parent.children.length < saved.count) {
                                var restored = saved.node;
                                if (restored.nodeName === 'SCRIPT' && restored.getAttribute('type') === 'text/archivr-inert') {
                                    var originalType = restored.getAttribute('data-archivr-type');
                                    var fresh = document.createElement('script');
                                    var attributes = restored.attributes;
                                    for (var k = 0; k < attributes.length; k++) {
                                        var attribute = attributes[k];
                                        if (attribute.name !== 'data-archivr-gen' && attribute.name !== 'data-archivr-type' && attribute.name !== 'type') {
                                            fresh.setAttribute(attribute.name, attribute.value);
                                        }
                                    }
                                    if (originalType !== null) { fresh.setAttribute('type', originalType); }
                                    fresh.textContent = restored.textContent;
                                    restored = fresh;
                                }
                                if (saved.next && saved.next.parentNode === parent) {
                                    parent.insertBefore(restored, saved.next);
                                } else {
                                    parent.appendChild(restored);
                                }
                            }
                        }
                    } catch (ignore) {}
                    generated.length = 0;
                }, 2500);
            });
        }
        function storage() {
            var values = Object.create(null), keys = [];
            return {
                getItem: function (k) {
                    k = String(k);
                    return Object.prototype.hasOwnProperty.call(values, k) ? values[k] : null;
                },
                setItem: function (k, v) {
                    k = String(k);
                    if (!Object.prototype.hasOwnProperty.call(values, k)) { keys.push(k); }
                    values[k] = String(v);
                },
                removeItem: function (k) {
                    k = String(k);
                    if (Object.prototype.hasOwnProperty.call(values, k)) {
                        delete values[k];
                        keys.splice(keys.indexOf(k), 1);
                    }
                },
                clear: function () { values = Object.create(null); keys = []; },
                key: function (i) {
                    i = Number(i) >>> 0;
                    return i < keys.length ? keys[i] : null;
                },
                get length() { return keys.length; }
            };
        }
        function shim(name) {
            try { window[name]; } catch (e) {
                try {
                    Object.defineProperty(window, name, { configurable: true, value: storage() });
                } catch (ignore) {}
            }
        }
        shim('localStorage');
        shim('sessionStorage');
        try { document.cookie; } catch (e) {
            try {
                var jar = Object.create(null);
                Object.defineProperty(Document.prototype, 'cookie', {
                    configurable: true,
                    get: function () {
                        var pairs = [];
                        for (var k in jar) {
                            if (Object.prototype.hasOwnProperty.call(jar, k)) {
                                pairs.push(k + '=' + jar[k]);
                            }
                        }
                        return pairs.join('; ');
                    },
                    set: function (value) {
                        var pair = String(value).split(';')[0], at = pair.indexOf('=');
                        if (at >= 0) {
                            jar[pair.slice(0, at).replace(/^\s+|\s+$/g, '')] = pair.slice(at + 1);
                        }
                    }
                });
            } catch (ignore) {}
        }
        var origin = location.origin;
        if (window.__archivrNested) {
            var base = document.createElement('a');
            base.href = document.baseURI;
            origin = base.protocol + '//' + base.host;
        }
        var archivePrefix = origin + '/api/archives/';
        function isArchived(href) {
            return typeof href === 'string' && href.indexOf(archivePrefix) === 0;
        }
        document.addEventListener('click', function (event) {
            try {
                var node = event.target;
                if (node && node.nodeType === 3) { node = node.parentElement; }
                var link = node && node.closest ? node.closest('a[href],area[href]') : null;
                if (!link) { return; }
                var target = (link.getAttribute('target') || '').toLowerCase();
                var href = link.href;
                if ((target === '_top' || target === '_parent') && isArchived(href)) {
                    event.preventDefault();
                    if (window.parent !== window) {
                        window.parent.postMessage({ type: 'archivr:navigate', href: href }, '*');
                    } else {
                        location.href = href;
                    }
                }
            } catch (ignore) {}
        }, true);
        function relayEscape() {
            if (window.parent !== window) {
                window.parent.postMessage({ type: 'archivr:key', key: 'Escape' }, '*');
            }
        }
        window.addEventListener('keydown', function (event) {
            try {
                if (event.key !== 'Escape') { return; }
                var node = event.target;
                if (node && (node.isContentEditable || /^(INPUT|TEXTAREA|SELECT)$/.test(node.nodeName))) { return; }
                window.setTimeout(function () {
                    if (!event.defaultPrevented) { relayEscape(); }
                }, 0);
            } catch (ignore) {}
        });
        window.addEventListener('message', function (event) {
            try {
                var data = event.data;
                if (!data) { return; }
                var escape = data.type === 'archivr:key' && data.key === 'Escape';
                if (!escape && (data.type !== 'archivr:navigate' || !isArchived(data.href))) { return; }
                var frames = document.querySelectorAll('iframe,frame'), ownChild = false;
                for (var i = 0; i < frames.length; i++) {
                    if (frames[i].contentWindow === event.source) {
                        ownChild = true;
                        break;
                    }
                }
                if (!ownChild) { return; }
                if (escape) {
                    relayEscape();
                    return;
                }
                if (window.__archivrNested) {
                    if (window.parent !== window) {
                        window.parent.postMessage({ type: 'archivr:navigate', href: data.href }, '*');
                    }
                } else {
                    location.href = data.href;
                }
            } catch (ignore) {}
        });
        if (!window.__archivrNested) {
            var hlRanges = [], hlMarks = [], hlIndex = -1, hlStyle = null;
            var hlApi = typeof CSS !== 'undefined' && !!CSS.highlights && typeof Highlight === 'function';
            function hlTotal() { return hlApi ? hlRanges.length : hlMarks.length; }
            function hlClear() {
                if (hlApi) {
                    CSS.highlights['delete']('archivr-search');
                    CSS.highlights['delete']('archivr-search-active');
                }
                for (var i = 0; i < hlMarks.length; i++) {
                    var mark = hlMarks[i], owner = mark.parentNode;
                    if (owner) {
                        owner.replaceChild(document.createTextNode(mark.textContent), mark);
                        owner.normalize();
                    }
                }
                hlRanges = []; hlMarks = []; hlIndex = -1;
            }
            function hlFocus(index) {
                var total = hlTotal();
                if (!total) { return; }
                hlIndex = ((index % total) + total) % total;
                if (hlApi) {
                    var range = hlRanges[hlIndex], active = new Highlight();
                    active.add(range);
                    CSS.highlights.set('archivr-search-active', active);
                    var holder = range.startContainer.parentElement;
                    if (holder && holder.scrollIntoView) { holder.scrollIntoView({ block: 'center' }); }
                    var rect = range.getBoundingClientRect();
                    if (rect.top < 0 || rect.bottom > window.innerHeight) {
                        window.scrollBy(0, rect.top - window.innerHeight / 3);
                    }
                } else {
                    for (var j = 0; j < hlMarks.length; j++) {
                        if (j === hlIndex) { hlMarks[j].setAttribute('data-archivr-hl-active', ''); }
                        else { hlMarks[j].removeAttribute('data-archivr-hl-active'); }
                    }
                    hlMarks[hlIndex].scrollIntoView({ block: 'center' });
                }
            }
            function hlApply(terms) {
                hlClear();
                var parts = [];
                for (var i = 0; i < terms.length && parts.length < 16; i++) {
                    var term = typeof terms[i] === 'string' ? terms[i].replace(/\s+/g, ' ').replace(/^ | $/g, '') : '';
                    if (term) { parts.push(term.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')); }
                }
                if (!parts.length || !document.body) { return 0; }
                parts.sort(function (a, b) { return b.length - a.length; });
                var pattern = new RegExp(parts.join('|'), 'gi');
                if (!hlStyle) {
                    hlStyle = document.createElement('style');
                    hlStyle.textContent = '::highlight(archivr-search){background-color:#ffe94d;color:#1a1a1a}'
                        + '::highlight(archivr-search-active){background-color:#ff9f1c;color:#1a1a1a}'
                        + 'mark[data-archivr-hl]{background:#ffe94d!important;color:#1a1a1a!important}'
                        + 'mark[data-archivr-hl-active]{background:#ff9f1c!important}';
                    (document.head || document.documentElement).appendChild(hlStyle);
                }
                var walker = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT, null);
                var nodes = [], node;
                while ((node = walker.nextNode())) {
                    var holder = node.parentNode;
                    if (!holder || /^(SCRIPT|STYLE|NOSCRIPT|TEMPLATE|TEXTAREA|TITLE)$/.test(holder.nodeName)) { continue; }
                    pattern.lastIndex = 0;
                    if (pattern.test(node.nodeValue) && holder.getClientRects().length) { nodes.push(node); }
                }
                var found = 0, highlight = hlApi ? new Highlight() : null;
                for (var k = 0; k < nodes.length && found < 2000; k++) {
                    var text = nodes[k], value = text.nodeValue, match, last = 0;
                    var fragment = hlApi ? null : document.createDocumentFragment();
                    pattern.lastIndex = 0;
                    while (found < 2000 && (match = pattern.exec(value))) {
                        found++;
                        if (hlApi) {
                            var range = document.createRange();
                            range.setStart(text, match.index);
                            range.setEnd(text, match.index + match[0].length);
                            highlight.add(range);
                            hlRanges.push(range);
                        } else {
                            fragment.appendChild(document.createTextNode(value.slice(last, match.index)));
                            var mark = document.createElement('mark');
                            mark.setAttribute('data-archivr-hl', '');
                            mark.textContent = match[0];
                            fragment.appendChild(mark);
                            hlMarks.push(mark);
                        }
                        last = match.index + match[0].length;
                    }
                    if (!hlApi) {
                        fragment.appendChild(document.createTextNode(value.slice(last)));
                        text.parentNode.replaceChild(fragment, text);
                    }
                }
                if (hlApi && found) { CSS.highlights.set('archivr-search', highlight); }
                return found;
            }
            window.addEventListener('message', function (event) {
                try {
                    if (window.parent === window || event.source !== window.parent) { return; }
                    var data = event.data;
                    if (!data) { return; }
                    if (data.type === 'archivr:highlight') {
                        var terms = Object.prototype.toString.call(data.terms) === '[object Array]' ? data.terms : [];
                        var run = function () {
                            if (hlApply(terms)) { hlFocus(0); }
                            window.parent.postMessage({ type: 'archivr:highlight-result', count: hlTotal(), index: hlIndex }, '*');
                        };
                        if (document.readyState === 'loading') { document.addEventListener('DOMContentLoaded', run); } else { run(); }
                    } else if (data.type === 'archivr:highlight-step') {
                        hlFocus(hlIndex + (data.delta < 0 ? -1 : 1));
                        window.parent.postMessage({ type: 'archivr:highlight-result', count: hlTotal(), index: hlIndex }, '*');
                    }
                } catch (ignore) {}
            });
        }
        window.addEventListener('load', function () {
            try {
                if (window.parent !== window) {
                    var meta = document.querySelector('meta[name="archivr-original-url"]');
                    window.parent.postMessage({
                        type: 'archivr:page',
                        title: document.title,
                        originalUrl: meta ? meta.content : null,
                        href: location.href
                    }, '*');
                }
            } catch (ignore) {}
        });
    } catch (ignore) {}
})();"#;

/// Rewrite links and inject the bridge in one HTML pass. Blob references also
/// occur in CSS and script strings, so those receive tokens in a final text pass.
pub fn rewrite_for_view(html: &str, opts: &ViewRewrite<'_>) -> anyhow::Result<String> {
    rewrite_inner(html, opts, None)
}

/// Scripts-off views nonce only the trusted bridge, not archived page scripts.
pub fn rewrite_for_view_with_nonce(
    html: &str,
    opts: &ViewRewrite<'_>,
    nonce: &str,
) -> anyhow::Result<String> {
    rewrite_inner(html, opts, Some(nonce))
}

fn rewrite_inner(
    html: &str,
    opts: &ViewRewrite<'_>,
    bridge_nonce: Option<&str>,
) -> anyhow::Result<String> {
    let output = rewrite_document(html, opts, bridge_nonce, false, None)?;
    // Tokenize once, after all srcdoc documents have been rewritten and escaped.
    // Running this in the recursion would append a token again at each level.
    let blobs = regex::Regex::new(&format!(
        r"/api/archives/{}/blobs/[a-fA-F0-9]{{64}}\b",
        regex::escape(opts.archive_id)
    ))?;
    let tokenized = blobs.replace_all(&output, |matched: &regex::Captures<'_>| {
        format!("{}?vt={}", &matched[0], opts.token)
    });
    Ok(match tokenized {
        std::borrow::Cow::Borrowed(_) => output,
        std::borrow::Cow::Owned(tokenized) => tokenized,
    })
}

fn rewrite_document(
    html: &str,
    opts: &ViewRewrite<'_>,
    bridge_nonce: Option<&str>,
    nested: bool,
    frame_secret: Option<&str>,
) -> anyhow::Result<String> {
    let base = RefCell::new(opts.page_url.and_then(|url| Url::parse(url).ok()));
    let nested_flag = if nested {
        "window.__archivrNested=true;"
    } else {
        ""
    };
    let secret_script =
        frame_secret.map(|secret| format!("try{{location.hash='?secret={secret}'}}catch(e){{}}"));
    let secret_script = secret_script.as_deref().unwrap_or("");
    let bridge = match bridge_nonce {
        Some(nonce) => format!(
            "<script nonce=\"{}\">window.__archivrStatic=true;{nested_flag}{secret_script}{}</script>",
            escape_text(nonce),
            opts.bridge_script
        ),
        None => format!(
            "<script>{nested_flag}{secret_script}{}</script>",
            opts.bridge_script
        ),
    };
    let meta = opts
        .original_url
        .map(|url| {
            format!(
                r#"<meta name="archivr-original-url" content="{}">"#,
                escape_text(url)
            )
        })
        .unwrap_or_default();
    let has_head = Cell::new(false);
    let has_html = Cell::new(false);
    // A unique temporary insertion marker lets headless documents share the same
    // pass without misidentifying <head> text inside scripts or comments.
    let mut marker = "\0archivr-head\0".to_string();
    while html.contains(&marker) {
        marker.push('\0');
    }
    let output = rewrite_str(
        html,
        RewriteStrSettings::new()
            .append_element_content_handler(element!("html", |el| {
                if !has_html.replace(true) {
                    el.prepend(&marker, ContentType::Html);
                }
                Ok(())
            }))
            .append_element_content_handler(element!("head", |el| {
                if !has_head.replace(true) {
                    el.prepend(&bridge, ContentType::Html);
                    el.append(&meta, ContentType::Html);
                }
                Ok(())
            }))
            .append_element_content_handler(element!("script[data-archivr-gen]", |el| {
                if let Some(kind) = el.get_attribute("type") {
                    el.set_attribute("data-archivr-type", &escape_amp(&html_attr_decode(&kind)))?;
                }
                el.set_attribute("type", "text/archivr-inert")?;
                Ok(())
            }))
            .append_element_content_handler(element!("iframe[srcdoc], frame[srcdoc]", |el| {
                let Some(raw) = el.get_attribute("srcdoc") else {
                    return Ok(());
                };
                let decoded = html_attr_decode(&raw);
                let secret = el.get_attribute("data-secret").filter(|secret| {
                    !secret.is_empty()
                        && secret.len() <= 64
                        && secret.bytes().all(|byte| byte.is_ascii_alphanumeric())
                });
                let nested_opts = ViewRewrite {
                    page_url: opts.page_url,
                    original_url: None,
                    link_targets: opts.link_targets,
                    archive_id: opts.archive_id,
                    token: opts.token,
                    bridge_script: opts.bridge_script,
                };
                let rewritten = rewrite_document(
                    &decoded,
                    &nested_opts,
                    bridge_nonce,
                    true,
                    secret.as_deref(),
                )?;
                el.set_attribute("srcdoc", &escape_amp(&rewritten))?;
                Ok(())
            }))
            .append_element_content_handler(element!("base[href]", |el| {
                if base.borrow().is_none() {
                    return Ok(());
                }
                if let Some(href) = el.get_attribute("href") {
                    let decoded = html_attr_decode(href.trim());
                    let resolved = base.borrow().as_ref().unwrap().join(&decoded);
                    if let Ok(resolved) = resolved {
                        *base.borrow_mut() = Some(resolved);
                    }
                }
                el.remove();
                Ok(())
            }))
            .append_element_content_handler(element!("a[href], area[href]", |el| {
                let base = base.borrow();
                let Some(base) = base.as_ref() else {
                    return Ok(());
                };
                let Some(raw) = el.get_attribute("href") else {
                    return Ok(());
                };
                let decoded = html_attr_decode(&raw);
                let href = decoded.trim();
                if href.is_empty() || href.starts_with('#') {
                    return Ok(());
                }
                let Ok(resolved) = base.join(href) else {
                    return Ok(());
                };
                if !matches!(resolved.scheme(), "http" | "https") {
                    return Ok(());
                }
                match opts.link_targets.get(&page_key(&resolved)) {
                    Some(target) => {
                        let (path, target_fragment) = target
                            .split_once('#')
                            .map_or((target.as_str(), None), |(path, fragment)| {
                                (path, Some(fragment))
                            });
                        let separator = if path.contains('?') { '&' } else { '?' };
                        let mut value = format!("{path}{separator}vt={}", opts.token);
                        if let Some(fragment) = resolved.fragment().or(target_fragment) {
                            value.push('#');
                            value.push_str(fragment);
                        }
                        el.set_attribute("href", &escape_amp(&value))?;
                    }
                    None => {
                        el.set_attribute("href", &escape_amp(resolved.as_str()))?;
                        el.set_attribute("target", "_blank")?;
                        el.set_attribute("rel", "noopener noreferrer")?;
                    }
                }
                Ok(())
            })),
    )?;
    let injection = if has_head.get() {
        String::new()
    } else {
        format!("{bridge}{meta}")
    };
    let output = if has_html.get() {
        output.replacen(&marker, &injection, 1)
    } else if has_head.get() {
        output
    } else {
        format!("{injection}{output}")
    };
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn targets() -> HashMap<String, String> {
        [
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
        ]
        .into_iter()
        .map(|(url, path)| (page_key(&Url::parse(url).unwrap()), path.to_string()))
        .collect()
    }

    fn rewrite(html: &str) -> String {
        rewrite_for_view(
            html,
            &ViewRewrite {
                page_url: Some("https://example.com/en/latest/index.html"),
                original_url: Some("https://example.com/en/latest/index.html?a=1&b=2"),
                link_targets: &targets(),
                archive_id: "x",
                token: "token",
                bridge_script: "bridge()",
            },
        )
        .unwrap()
    }

    #[test]
    fn page_view_maps_relative_unquoted_and_area_links() {
        let out =
            rewrite(r#"<a href="a.html">A</a><a href=/en/latest/a.html>B</a><area href="a.html">"#);
        assert_eq!(
            out.matches(r#"href="/api/archives/x/entries/a/artifacts/0?vt=token""#)
                .count(),
            3,
            "{out}"
        );
        assert!(!out.contains("target="), "{out}");
    }

    #[test]
    fn page_view_decodes_query_and_keeps_fragments() {
        let out = rewrite(
            r#"<a href="q?x=1&amp;y=2#sec">Q</a><a href="https://other.com/?a=1&amp;b=2">O</a>"#,
        );
        assert!(
            out.contains(r#"href="/api/archives/x/entries/q/artifacts/1?vt=token#sec""#),
            "{out}"
        );
        assert!(
            out.contains(
                r#"href="https://other.com/?a=1&amp;b=2" target="_blank" rel="noopener noreferrer""#
            ),
            "{out}"
        );
        let out = rewrite(
            r##"<a href="./#intro">Self</a><a href="mailto:a@b.c">M</a><a href="#top">T</a>"##,
        );
        assert!(
            out.contains(r#"href="/api/archives/x/entries/root/artifacts/0?vt=token#intro""#),
            "{out}"
        );
        assert!(out.contains(r#"href="mailto:a@b.c">"#), "{out}");
        assert!(out.contains(r##"href="#top">"##), "{out}");
    }

    #[test]
    fn page_view_removes_base_and_injects_first_head_child() {
        let out = rewrite(
            r#"<html><head><base href="https://example.com/en/latest/sub/"><script>original()</script></head><body><a href="../a.html">A</a></body></html>"#,
        );
        assert!(!out.contains("<base"), "{out}");
        assert!(
            out.contains("<head><script>bridge()</script><script>original()</script>"),
            "{out}"
        );
        assert!(
            out.contains(r#"href="/api/archives/x/entries/a/artifacts/0?vt=token""#),
            "{out}"
        );
        assert!(out.contains(r#"<meta name="archivr-original-url" content="https://example.com/en/latest/index.html?a=1&amp;b=2"></head>"#), "{out}");
        assert_eq!(out.matches("bridge()").count(), 1);
    }

    #[test]
    fn page_view_headless_and_missing_url() {
        for html in [
            r#"<html><body><base href="https://other.com/"><a href="a.html">A</a></body></html>"#,
            r#"<p>fragment</p>"#,
        ] {
            let out = rewrite_for_view(
                html,
                &ViewRewrite {
                    page_url: None,
                    original_url: Some("<&\">"),
                    link_targets: &targets(),
                    archive_id: "x",
                    token: "t",
                    bridge_script: "bridge()",
                },
            )
            .unwrap();
            assert!(out.contains("<script>bridge()</script><meta name=\"archivr-original-url\" content=\"&lt;&amp;&quot;&gt;\">"), "{out}");
            if html.contains("<a") {
                assert!(
                    out.contains(r#"<base href="https://other.com/"><a href="a.html">"#),
                    "{out}"
                );
                assert!(out.starts_with("<html><script>bridge()"), "{out}");
            } else {
                assert!(out.starts_with("<script>bridge()"), "{out}");
            }
        }
    }

    #[test]
    fn page_view_nonce_only_marks_the_bridge() {
        let out = rewrite_for_view_with_nonce(
            "<head><script>original()</script></head>",
            &ViewRewrite {
                page_url: Some("not a url"),
                original_url: None,
                link_targets: &HashMap::new(),
                archive_id: "x",
                token: "t",
                bridge_script: "bridge()",
            },
            "nonce",
        )
        .unwrap();
        assert_eq!(
            out,
            "<head><script nonce=\"nonce\">window.__archivrStatic=true;bridge()</script><script>original()</script></head>"
        );
    }

    fn srcdocs(html: &str) -> Vec<String> {
        let documents = RefCell::new(Vec::new());
        rewrite_str(
            html,
            RewriteStrSettings::new().append_element_content_handler(element!(
                "iframe[srcdoc], frame[srcdoc]",
                |el| {
                    documents
                        .borrow_mut()
                        .push(html_attr_decode(&el.get_attribute("srcdoc").unwrap()));
                    Ok(())
                }
            )),
        )
        .unwrap();
        documents.into_inner()
    }

    fn embedded(tag: &str, html: &str) -> String {
        format!(r#"<{tag} srcdoc="{}"></{tag}>"#, escape_text(html))
    }

    #[test]
    fn page_view_rewrites_nested_srcdoc_links_and_injects_bridge_without_meta() {
        let child = r#"<html><head><title>Embed</title></head><body><a href="a.html#part" target="_top">Read</a><area href="https://elsewhere.example/post/" target="_parent"></body></html>"#;
        let grandchild = embedded("frame", child);
        let out = rewrite(&embedded("iframe", &grandchild));
        let children = srcdocs(&out);
        assert_eq!(children.len(), 1);
        assert!(
            children[0].starts_with("<script>window.__archivrNested=true;bridge()</script>"),
            "{}",
            children[0]
        );
        let grandchildren = srcdocs(&children[0]);
        assert_eq!(grandchildren.len(), 1);
        let nested = &grandchildren[0];
        assert!(
            nested.contains(
                "<head><script>window.__archivrNested=true;bridge()</script><title>Embed</title>"
            ),
            "{nested}"
        );
        assert!(
            nested.contains(
                r#"href="/api/archives/x/entries/a/artifacts/0?vt=token#part" target="_top""#
            ),
            "{nested}"
        );
        assert!(nested.contains(r#"href="https://elsewhere.example/post/" target="_blank" rel="noopener noreferrer""#), "{nested}");
        assert!(!nested.contains("archivr-original-url"), "{nested}");
    }

    #[test]
    fn page_view_srcdoc_ampersands_and_quotes_round_trip() {
        let child = r#"<html><head></head><body><a href="q?x=1&amp;y=2" target="_parent" title="A &quot;quote&quot; &amp; a &lt;tag&gt;">A &amp; B</a></body></html>"#;
        let out = rewrite(&embedded("iframe", child));
        let documents = srcdocs(&out);
        let nested = &documents[0];
        assert!(
            nested.contains(
                r#"href="/api/archives/x/entries/q/artifacts/1?vt=token" target="_parent""#
            ),
            "{nested}"
        );
        assert!(
            nested.contains(r#"title="A &quot;quote&quot; &amp; a &lt;tag&gt;""#),
            "{nested}"
        );
        assert!(nested.contains(">A &amp; B</a>"), "{nested}");
        assert!(
            out.contains(
                "title=&quot;A &amp;quot;quote&amp;quot; &amp;amp; a &amp;lt;tag&amp;gt;&quot;"
            ),
            "{out}"
        );
    }

    #[test]
    fn page_view_srcdoc_blob_urls_receive_one_token_after_recursion() {
        let path = format!("/api/archives/x/blobs/{}", "a".repeat(64));
        let child = format!(
            r#"<head><style>@font-face{{src:url({path})}}</style></head><video src="{path}"></video>"#
        );
        let out = rewrite(&embedded("iframe", &embedded("iframe", &child)));
        let children = srcdocs(&out);
        let grandchildren = srcdocs(&children[0]);
        assert_eq!(
            grandchildren[0]
                .matches(&format!("{path}?vt=token"))
                .count(),
            2,
            "{}",
            grandchildren[0]
        );
        assert_eq!(out.matches("?vt=").count(), 2, "{out}");
        assert!(!out.contains("?vt=token?vt="), "{out}");
    }

    #[test]
    fn page_view_scripts_off_srcdoc_bridges_share_nonce_and_links_keep_mode() {
        let mut map = targets();
        for path in map.values_mut() {
            path.push_str("?scripts=0");
        }
        let child =
            r#"<head><script>original()</script></head><a href="a.html" target="_top">Read</a>"#;
        let out = rewrite_for_view_with_nonce(
            &embedded("iframe", child),
            &ViewRewrite {
                page_url: Some("https://example.com/en/latest/index.html"),
                original_url: Some("https://example.com/en/latest/index.html"),
                link_targets: &map,
                archive_id: "x",
                token: "token",
                bridge_script: "bridge()",
            },
            "nonce",
        )
        .unwrap();
        let documents = srcdocs(&out);
        let nested = &documents[0];
        assert!(nested.contains("<head><script nonce=\"nonce\">window.__archivrStatic=true;window.__archivrNested=true;bridge()</script><script>original()</script></head>"), "{nested}");
        assert!(
            nested
                .contains(r#"href="/api/archives/x/entries/a/artifacts/0?scripts=0&amp;vt=token""#),
            "{nested}"
        );
        assert!(!nested.contains("archivr-original-url"), "{nested}");
        assert!(
            out.starts_with(
                "<script nonce=\"nonce\">window.__archivrStatic=true;bridge()</script>"
            ),
            "{out}"
        );
    }

    #[test]
    fn page_view_srcdoc_secret_is_set_only_for_its_own_nested_bridge() {
        let leaf = embedded("iframe", "<head></head>");
        let child = format!("<head><script>frameScript()</script></head><body>{leaf}</body>");
        let secret = "UVsncsnO4U";
        let statement = format!("try{{location.hash='?secret={secret}'}}catch(e){{}}");
        let opts = ViewRewrite {
            page_url: Some("https://example.com/en/latest/index.html"),
            original_url: None,
            link_targets: &HashMap::new(),
            archive_id: "x",
            token: "token",
            bridge_script: "bridge()",
        };
        for tag in ["iframe", "frame"] {
            let html = format!(
                r#"<html><head></head><body><{tag} data-secret="{secret}" srcdoc="{}"></{tag}></body></html>"#,
                escape_text(&child),
            );
            for nonce in [None, Some("nonce")] {
                let out = match nonce {
                    Some(nonce) => rewrite_for_view_with_nonce(&html, &opts, nonce),
                    None => rewrite_for_view(&html, &opts),
                }
                .unwrap();
                let (top, nested) = match nonce {
                    Some(_) => (
                        "<html><head><script nonce=\"nonce\">window.__archivrStatic=true;bridge()</script>",
                        format!(
                            "<head><script nonce=\"nonce\">window.__archivrStatic=true;window.__archivrNested=true;{statement}bridge()</script><script>frameScript()</script>"
                        ),
                    ),
                    None => (
                        "<html><head><script>bridge()</script>",
                        format!(
                            "<head><script>window.__archivrNested=true;{statement}bridge()</script><script>frameScript()</script>"
                        ),
                    ),
                };
                assert!(out.starts_with(top), "{out}");
                let children = srcdocs(&out);
                assert!(children[0].starts_with(&nested), "{}", children[0]);
                let grandchildren = srcdocs(&children[0]);
                assert!(
                    !grandchildren[0].contains("location.hash"),
                    "{}",
                    grandchildren[0]
                );
            }
        }
    }

    #[test]
    fn page_view_srcdoc_rejects_unsafe_empty_and_overlong_secrets() {
        let long = "A".repeat(65);
        for secret in ["not\"safe", "", "secret-42", "é", long.as_str()] {
            let html = format!(
                r#"<head></head><iframe data-secret="{}" srcdoc="{}"></iframe>"#,
                escape_text(secret),
                escape_text("<head></head>"),
            );
            let out = rewrite(&html);
            assert!(out.starts_with("<head><script>bridge()</script>"), "{out}");
            let children = srcdocs(&out);
            assert!(
                children[0].contains("<script>window.__archivrNested=true;bridge()</script>"),
                "{}",
                children[0]
            );
            assert!(!children[0].contains("location.hash"), "{}", children[0]);
        }
    }

    fn script_attributes(html: &str) -> HashMap<String, HashMap<String, String>> {
        let scripts = RefCell::new(HashMap::new());
        rewrite_str(
            html,
            RewriteStrSettings::new().append_element_content_handler(element!(
                "script[id]",
                |el| {
                    let attributes = ["type", "data-archivr-type", "data-archivr-gen", "src"]
                        .into_iter()
                        .filter_map(|name| {
                            el.get_attribute(name)
                                .map(|value| (name.to_string(), html_attr_decode(&value)))
                        })
                        .collect();
                    scripts
                        .borrow_mut()
                        .insert(el.get_attribute("id").unwrap(), attributes);
                    Ok(())
                }
            )),
        )
        .unwrap();
        scripts.into_inner()
    }

    #[test]
    fn page_view_generated_scripts_are_inert_in_documents_and_srcdocs() {
        let child = r#"<head><script id="classic" data-archivr-gen src="https://example.com/emoji.js"></script><script id="module" data-archivr-gen type="module">generated()</script><script id="empty" data-archivr-gen type="">classic()</script><script id="plain">untouched()</script><script id="json" type="application/json">{"unchanged":true}</script></head>"#;
        let html = format!("{child}{}", embedded("iframe", child));
        let out = rewrite(&html);
        let children = srcdocs(&out);
        for document in [&out, &children[0]] {
            let scripts = script_attributes(document);
            for id in ["classic", "module", "empty"] {
                assert_eq!(
                    scripts[id].get("type").map(String::as_str),
                    Some("text/archivr-inert"),
                    "{document}"
                );
                assert!(scripts[id].contains_key("data-archivr-gen"), "{document}");
            }
            assert!(
                !scripts["classic"].contains_key("data-archivr-type"),
                "{document}"
            );
            assert_eq!(
                scripts["classic"].get("src").map(String::as_str),
                Some("https://example.com/emoji.js"),
                "{document}"
            );
            assert_eq!(
                scripts["module"]
                    .get("data-archivr-type")
                    .map(String::as_str),
                Some("module"),
                "{document}"
            );
            assert_eq!(
                scripts["empty"]
                    .get("data-archivr-type")
                    .map(String::as_str),
                Some(""),
                "{document}"
            );
            assert!(!scripts["plain"].contains_key("type"), "{document}");
            assert!(
                !scripts["plain"].contains_key("data-archivr-type"),
                "{document}"
            );
            assert_eq!(
                scripts["json"].get("type").map(String::as_str),
                Some("application/json"),
                "{document}"
            );
            assert!(
                !scripts["json"].contains_key("data-archivr-type"),
                "{document}"
            );
            assert!(
                document.contains(r#"<script id="plain">untouched()</script>"#),
                "{document}"
            );
            assert!(
                document.contains(
                    r#"<script id="json" type="application/json">{"unchanged":true}</script>"#
                ),
                "{document}"
            );
        }
    }

    #[test]
    fn page_view_bridge_shims_prototype_cookie_accessors() {
        let out = rewrite_for_view(
            "<head></head>",
            &ViewRewrite {
                page_url: None,
                original_url: None,
                link_targets: &HashMap::new(),
                archive_id: "x",
                token: "token",
                bridge_script: BRIDGE_SCRIPT,
            },
        )
        .unwrap();
        assert!(
            out.contains("Object.defineProperty(Document.prototype, 'cookie', {"),
            "{out}"
        );
    }

    #[test]
    fn page_view_generated_snapshot_sweep_is_enabled_only_for_scripted_views() {
        let child = r#"<head></head><body><div data-archivr-gen>Offline card</div></body>"#;
        let html = format!(
            r#"<html><head></head><body><div data-archivr-gen>Offline TOC</div>{}</body></html>"#,
            embedded("iframe", child),
        );
        let opts = ViewRewrite {
            page_url: Some("https://example.com/en/latest/index.html"),
            original_url: None,
            link_targets: &HashMap::new(),
            archive_id: "x",
            token: "token",
            bridge_script: BRIDGE_SCRIPT,
        };
        let scripted = rewrite_for_view(&html, &opts).unwrap();
        assert!(
            scripted.contains(&format!("<head><script>{BRIDGE_SCRIPT}</script>")),
            "{scripted}"
        );
        assert!(
            scripted.contains("document.addEventListener('DOMContentLoaded', sweep);"),
            "{scripted}"
        );
        assert!(
            !scripted.contains("window.__archivrStatic=true;"),
            "{scripted}"
        );
        let children = srcdocs(&scripted);
        assert!(
            children[0].contains(&format!(
                "<head><script>window.__archivrNested=true;{BRIDGE_SCRIPT}</script>"
            )),
            "{}",
            children[0]
        );

        let snapshot = rewrite_for_view_with_nonce(&html, &opts, "nonce").unwrap();
        assert!(
            snapshot.contains(&format!(
                "<head><script nonce=\"nonce\">window.__archivrStatic=true;{BRIDGE_SCRIPT}</script>"
            )),
            "{snapshot}"
        );
        let children = srcdocs(&snapshot);
        assert!(children[0].contains(&format!("<head><script nonce=\"nonce\">window.__archivrStatic=true;window.__archivrNested=true;{BRIDGE_SCRIPT}</script>")), "{}", children[0]);
        // Both views retain the stored snapshot; only the scripted bridge sweeps
        // generated nodes at DOMContentLoaded before page ready handlers run.
        assert!(
            snapshot.contains("<div data-archivr-gen>Offline TOC</div>"),
            "{snapshot}"
        );
        assert!(
            children[0].contains("<div data-archivr-gen>Offline card</div>"),
            "{}",
            children[0]
        );
    }

    #[test]
    fn page_view_tokens_blob_urls_in_css_and_attributes() {
        let path = format!("/api/archives/x/blobs/{}", "a".repeat(64));
        let other = format!("/api/archives/y/blobs/{}", "a".repeat(64));
        let out = rewrite(&format!(
            r#"<head><style>@font-face{{src:url({path})}}</style></head><img style="background:url({path})" src="{path}" srcset="{path} 2x"><video poster="{path}"></video><a href="{path}">file</a><img src="{other}">"#
        ));
        assert_eq!(out.matches(&format!("{path}?vt=token")).count(), 6, "{out}");
        assert!(out.contains(&format!(r#"src="{other}""#)), "{out}");
    }
}
