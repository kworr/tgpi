//! Telegram HTML helpers for service messages (status, menus, commands, errors).
//!
//! Model content is posted as rich Markdown; this module only prepares the
//! small HTML messages tgpi itself builds.

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::{Regex, RegexBuilder};

use crate::error::TgpiError;

/// Escape HTML special characters for Telegram messages.
pub fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Closing Telegram tags that can terminate an enclosing pre/code block.
pub static RE_CLOSING: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"</[ \t]*(pre|code)[ \t]*>")
        .case_insensitive(true)
        .build()
        .expect("Invalid closing tag regex")
});

/// Validate untrusted text before embedding it in Telegram HTML.
///
/// Closing `pre` and `code` tags are rejected instead of being silently
/// normalized. Other HTML special characters are escaped so the input remains
/// literal when it is placed inside a Telegram HTML block.
pub fn validate<'a>(text: &'a str) -> Result<Cow<'a, str>, TgpiError> {
    if RE_CLOSING.is_match(text) {
        return Err(TgpiError::InvalidMessage(
            "Text contains a Telegram closing tag (e.g., </pre>, </code>).".to_string(),
        ));
    }

    if text.contains('&') || text.contains('<') || text.contains('>') {
        Ok(Cow::Owned(escape_html(text)))
    } else {
        Ok(Cow::Borrowed(text))
    }
}

/// Wrap validated text in a Telegram preformatted block.
///
/// Validation happens before adding the `<pre>` wrapper, so a closing tag in
/// the input is reported as an error rather than hidden by escaping it.
pub fn preformatted(text: &str) -> Result<String, TgpiError> {
    Ok(format!("<pre>{}</pre>", validate(text)?))
}

/// Decode one HTML entity starting at `text` (which starts with `&`).
fn decode_entity(text: &str) -> Option<(char, usize)> {
    let end = text.find(';')?;
    let entity = &text[1..end];
    let ch = match entity {
        "lt" => '<',
        "gt" => '>',
        "amp" => '&',
        "quot" => '"',
        "apos" | "#39" => '\'',
        other => {
            let code = if let Some(hex) = other
                .strip_prefix("#x")
                .or_else(|| other.strip_prefix("#X"))
            {
                u32::from_str_radix(hex, 16).ok()?
            } else {
                let decimal = other.strip_prefix('#')?;
                decimal.parse().ok()?
            };
            char::from_u32(code)?
        }
    };
    Some((ch, end + 1))
}

/// Decode HTML entities once, left to right (`&amp;lt;` becomes `&lt;`).
pub fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find('&') {
        out.push_str(&rest[..index]);
        rest = &rest[index..];
        if let Some((ch, consumed)) = decode_entity(rest) {
            out.push(ch);
            rest = &rest[consumed..];
        } else {
            out.push('&');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    out
}

/// Turn tgpi's own Telegram HTML into readable plain text for a fallback edit.
pub fn plain_from_html(html: &str) -> String {
    static TAG_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"</?[a-zA-Z][^>]*>").unwrap());
    decode_entities(&TAG_RE.replace_all(html, ""))
}

/// Split raw text into chunks whose escaped form fits `limit` bytes, preferring
/// a line break when there is one.
pub(crate) fn split_escaped(text: &str, limit: usize) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < text.len() {
        let mut escaped_len = 0;
        let mut end = start;
        let mut last_newline = None;
        for (index, ch) in text[start..].char_indices() {
            let escaped = escape_html(&ch.to_string()).len();
            if escaped_len + escaped > limit && index > 0 {
                break;
            }
            if ch == '\n' {
                last_newline = Some(start + index + ch.len_utf8());
            }
            escaped_len += escaped;
            end = start + index + ch.len_utf8();
        }
        if end < text.len()
            && let Some(newline) = last_newline
        {
            end = newline;
        }
        chunks.push(text[start..end].to_string());
        start = end;
    }
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_html_escapes_special_characters() {
        assert_eq!(escape_html("a & <b>"), "a &amp; &lt;b&gt;");
    }

    #[test]
    fn validate_rejects_closing_code_tags() {
        assert!(validate("x</pre>").is_err());
        assert!(validate("x</CODE >").is_err());
        assert_eq!(validate("a < b").expect("escaped"), "a &lt; b");
    }

    #[test]
    fn preformatted_wraps_validated_text() {
        assert_eq!(
            preformatted("a < b").expect("preformatted"),
            "<pre>a &lt; b</pre>"
        );
    }

    #[test]
    fn plain_from_html_decodes_entities_once() {
        assert_eq!(
            plain_from_html("<b>&lt;&gt;&amp;&#x1F600;&amp;lt;</b>"),
            "<>&😀&lt;"
        );
    }

    #[test]
    fn split_escaped_splits_on_newlines() {
        let text = format!("{}\n{}", "a".repeat(10), "b".repeat(10));
        let chunks = split_escaped(&text, 12);
        assert_eq!(chunks[0], format!("{}\n", "a".repeat(10)));
        assert_eq!(chunks[1], "b".repeat(10));
    }
}
