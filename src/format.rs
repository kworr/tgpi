use regex::Regex;
use std::sync::LazyLock;

/// Escape HTML special characters for Telegram messages.
pub fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Telegram HTML tags that are passed through when the agent writes them
/// literally, so `<b>bold</b>` renders instead of showing the tags as text.
/// Only balanced pairs of these tags are restored; anything else stays escaped,
/// because Telegram rejects a message that contains an unknown or unbalanced tag.
const PASSTHROUGH_TAGS: [&str; 12] = [
    "b",
    "strong",
    "i",
    "em",
    "u",
    "ins",
    "s",
    "strike",
    "del",
    "code",
    "pre",
    "blockquote",
];

/// Whether a URL from a literal `<a href="...">` may be sent to Telegram.
fn is_supported_href(href: &str) -> bool {
    let lower = href.trim().to_ascii_lowercase();
    ["https://", "http://", "tg://", "mailto:"]
        .iter()
        .any(|scheme| lower.starts_with(scheme))
}

/// Restore balanced pairs of Telegram HTML tags that survived `escape_html`.
fn restore_telegram_html_tags(text: &str) -> String {
    let mut text = text.to_string();

    for tag in PASSTHROUGH_TAGS {
        let re = match Regex::new(&format!(r"(?s)&lt;{tag}&gt;(.+?)&lt;/{tag}&gt;")) {
            Ok(re) => re,
            Err(_) => continue,
        };
        text = re
            .replace_all(&text, |caps: &regex::Captures| {
                format!("<{tag}>{}</{tag}>", &caps[1])
            })
            .into_owned();
    }

    // tg-spoiler carries a hyphen, so it needs its own pass.
    if let Ok(re) = Regex::new(r"(?s)&lt;tg-spoiler&gt;(.+?)&lt;/tg-spoiler&gt;") {
        text = re
            .replace_all(&text, |caps: &regex::Captures| {
                format!("<tg-spoiler>{}</tg-spoiler>", &caps[1])
            })
            .into_owned();
    }

    static ANCHOR_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?s)&lt;a href="([^"]*)"&gt;(.+?)&lt;/a&gt;"#).unwrap());
    text = ANCHOR_RE
        .replace_all(&text, |caps: &regex::Captures| {
            let href = &caps[1];
            if is_supported_href(href) {
                format!("<a href=\"{href}\">{}</a>", &caps[2])
            } else {
                format!("&lt;a href=\"{href}\"&gt;{}&lt;/a&gt;", &caps[2])
            }
        })
        .into_owned();

    text
}

/// Convert Markdown to Telegram HTML.
///
/// Supports: code blocks, inline code, bold, italic, links, blockquotes, plus
/// balanced pairs of Telegram HTML tags the agent wrote literally.
pub fn markdown_to_telegram_html(markdown: &str) -> String {
    // Step 1: Escape HTML entities in the raw markdown
    let mut text = escape_html(markdown);

    // Step 2: Extract and protect code blocks (```...```)
    let mut code_blocks: Vec<String> = Vec::new();
    static CODE_BLOCK_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?s)```(\w*)\n?(.*?)```").unwrap());

    text = CODE_BLOCK_RE
        .replace_all(&text, |caps: &regex::Captures| {
            let lang = &caps[1];
            let code = &caps[2];
            let idx = code_blocks.len();
            let placeholder = format!("\u{E000}CB{idx}\u{E000}");
            if lang.is_empty() {
                code_blocks.push(format!("<pre>{}</pre>", code.trim()));
            } else {
                code_blocks.push(format!(
                    "<pre><code class=\"language-{lang}\">{}</code></pre>",
                    code.trim()
                ));
            }
            placeholder
        })
        .into_owned();

    // Step 3: Extract and protect inline code (`...`)
    let mut inline_codes: Vec<String> = Vec::new();
    static INLINE_CODE_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"`([^`\n]+)`").unwrap());

    text = INLINE_CODE_RE
        .replace_all(&text, |caps: &regex::Captures| {
            let idx = inline_codes.len();
            let placeholder = format!("\u{E000}IC{idx}\u{E000}");
            inline_codes.push(format!("<code>{}</code>", &caps[1]));
            placeholder
        })
        .into_owned();

    // Step 4: Restore balanced Telegram HTML tags the agent wrote literally
    text = restore_telegram_html_tags(&text);

    // Step 5: Bold (**text** or __text__)
    static BOLD_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\*\*(.+?)\*\*|__(.+?)__").unwrap());
    text = BOLD_RE
        .replace_all(&text, |caps: &regex::Captures| {
            let content = caps.get(1).or(caps.get(2)).unwrap().as_str();
            format!("<b>{content}</b>")
        })
        .into_owned();

    // Step 6: Italic (*text* or _text_)
    static ITALIC_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\*([^*\n]+?)\*").unwrap());
    text = ITALIC_RE
        .replace_all(&text, |caps: &regex::Captures| {
            let content = caps.get(1).or(caps.get(2)).unwrap().as_str();
            format!("<i>{content}</i>")
        })
        .into_owned();

    // Step 7: Links [text](url)
    static LINK_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\[([^\]]+)\]\(([^)]+)\)").unwrap());
    text = LINK_RE
        .replace_all(&text, |caps: &regex::Captures| {
            let link_text = &caps[1];
            let url = &caps[2];
            format!("<a href=\"{url}\">{link_text}</a>")
        })
        .into_owned();

    // Step 8: Blockquotes (> text)
    static BLOCKQUOTE_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?m)^&gt;\s?(.*)$").unwrap());
    text = BLOCKQUOTE_RE
        .replace_all(&text, |caps: &regex::Captures| {
            format!("<blockquote>{}</blockquote>", &caps[1])
        })
        .into_owned();

    // Step 9: Restore inline code placeholders
    for (idx, code) in inline_codes.iter().enumerate() {
        text = text.replace(&format!("\u{E000}IC{idx}\u{E000}"), code);
    }

    // Step 10: Restore code block placeholders
    for (idx, block) in code_blocks.iter().enumerate() {
        text = text.replace(&format!("\u{E000}CB{idx}\u{E000}"), block);
    }

    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_escape_html() {
        assert_eq!(escape_html("a & b"), "a &amp; b");
        assert_eq!(escape_html("<b>bold</b>"), "&lt;b&gt;bold&lt;/b&gt;");
    }

    #[test]
    fn test_code_block() {
        let input = "```rust\nfn main() {}\n```";
        let result = markdown_to_telegram_html(input);
        assert!(result.contains("<pre>"));
        assert!(result.contains("fn main() {}"));
    }

    #[test]
    fn test_inline_code() {
        let input = "use `cargo build` to compile";
        let result = markdown_to_telegram_html(input);
        assert!(result.contains("<code>cargo build</code>"));
    }

    #[test]
    fn test_bold() {
        let input = "this is **bold** text";
        let result = markdown_to_telegram_html(input);
        assert!(result.contains("<b>bold</b>"));
    }

    #[test]
    fn test_literal_html_bold_passthrough() {
        let input = "status: <b>green</b>";
        let result = markdown_to_telegram_html(input);
        assert!(result.contains("<b>green</b>"));
        assert!(!result.contains("&lt;b&gt;"));
    }

    #[test]
    fn test_literal_html_nested_tags() {
        let input = "<b>bold <i>and italic</i></b>";
        let result = markdown_to_telegram_html(input);
        assert!(result.contains("<b>bold <i>and italic</i></b>"));
    }

    #[test]
    fn test_unpaired_literal_html_stays_escaped() {
        let input = "if a <b then b &gt; 0";
        let result = markdown_to_telegram_html(input);
        assert!(result.contains("&lt;b"));
        assert!(!result.contains("<b>"));
    }

    #[test]
    fn test_literal_html_inside_inline_code_stays_literal() {
        let input = "write `<b>x</b>` to get bold";
        let result = markdown_to_telegram_html(input);
        assert!(result.contains("<code>&lt;b&gt;x&lt;/b&gt;</code>"));
    }

    #[test]
    fn test_literal_html_anchor() {
        let input = "see <a href=\"https://example.com\">docs</a>";
        let result = markdown_to_telegram_html(input);
        assert!(result.contains("<a href=\"https://example.com\">docs</a>"));
    }

    #[test]
    fn test_literal_html_anchor_with_unsupported_scheme_stays_escaped() {
        let input = "<a href=\"javascript:alert(1)\">x</a>";
        let result = markdown_to_telegram_html(input);
        assert!(!result.contains("<a href="));
        assert!(result.contains("&lt;a href="));
    }

    #[test]
    fn test_link() {
        let input = "[Rust](https://rust-lang.org)";
        let result = markdown_to_telegram_html(input);
        assert!(result.contains("<a href=\"https://rust-lang.org\">Rust</a>"));
    }
}
