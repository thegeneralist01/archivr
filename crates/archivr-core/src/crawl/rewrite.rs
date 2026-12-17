//! Shared HTML escaping for serve-time page rewriting.

/// lol_html escapes `"` in attribute values but not `&`.
pub(crate) fn escape_amp(value: &str) -> String {
    value.replace('&', "&amp;")
}

pub(crate) fn escape_text(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
