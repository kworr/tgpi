use regex::{Regex, RegexBuilder};
use std::{borrow::Cow, sync::LazyLock};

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

/// Remove the tags `markdown_to_telegram_html` produced, for the plain-text
/// fallback used when Telegram refuses a message's entities.
///
/// Literal `<` characters were already escaped to `&lt;`, so every `<...>` left
/// in the string is one of our own tags.
pub fn strip_html_tags(html: &str) -> String {
    static TAG_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"</?[a-zA-Z][^>]*>").unwrap());
    TAG_RE.replace_all(html, "").into_owned()
}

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
/// Supports: code blocks, inline code, headings, bullet lists, horizontal
/// rules, bold, italic, strikethrough, links, blockquotes, plus balanced pairs
/// of Telegram HTML tags the agent wrote literally. Every produced tag is one
/// Telegram accepts, so the result is safe to send with `ParseMode::Html`.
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

    // Step 5: Headings (# text) — Telegram has no heading entity, use bold
    static HEADING_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?m)^#{1,6}[ \t]+(.+?)[ \t]*$").unwrap());
    text = HEADING_RE
        .replace_all(&text, |caps: &regex::Captures| {
            format!("<b>{}</b>", &caps[1])
        })
        .into_owned();

    // Step 6: Horizontal rules (---, ***, ___) — no entity, use a rule of dashes
    static RULE_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?m)^[ \t]*(?:-{3,}|\*{3,}|_{3,})[ \t]*$").unwrap());
    text = RULE_RE.replace_all(&text, "────────").into_owned();

    // Step 7: Bullet list items (-, *, +) become a real bullet character
    static BULLET_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?m)^([ \t]*)[-*+][ \t]+").unwrap());
    text = BULLET_RE
        .replace_all(&text, |caps: &regex::Captures| format!("{}• ", &caps[1]))
        .into_owned();

    // Step 8: Bold (**text** or __text__)
    static BOLD_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\*\*(.+?)\*\*|__(.+?)__").unwrap());
    text = BOLD_RE
        .replace_all(&text, |caps: &regex::Captures| {
            let content = caps.get(1).or(caps.get(2)).unwrap().as_str();
            format!("<b>{content}</b>")
        })
        .into_owned();

    // Step 9: Strikethrough (~~text~~)
    static STRIKE_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"~~(.+?)~~").unwrap());
    text = STRIKE_RE
        .replace_all(&text, |caps: &regex::Captures| {
            format!("<s>{}</s>", &caps[1])
        })
        .into_owned();

    // Step 10: Italic (*text*) — content must touch both asterisks, so "2 * 3 * 4"
    // and a lone asterisk stay literal.
    static ITALIC_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\*(\S(?:[^*\n]*?\S)?)\*").unwrap());
    text = ITALIC_RE
        .replace_all(&text, |caps: &regex::Captures| {
            format!("<i>{}</i>", &caps[1])
        })
        .into_owned();

    // Step 11: Italic (_text_) — only when the underscore starts a word and ends
    // one, so snake_case identifiers are left alone.
    // The closing delimiter is captured and re-emitted, so the pattern cannot use
    // look-ahead (unsupported here); that makes adjacent pairs share a separator,
    // and a second pass picks up the pair the first one consumed the space before.
    static UNDERSCORE_ITALIC_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(^|[^\w])_([^\s_](?:[^_\n]*[^\s_])?)_($|[^\w])").unwrap());
    for _ in 0..2 {
        text = UNDERSCORE_ITALIC_RE
            .replace_all(&text, |caps: &regex::Captures| {
                format!("{}<i>{}</i>{}", &caps[1], &caps[2], &caps[3])
            })
            .into_owned();
    }

    // Step 12: Links [text](url)
    static LINK_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\[([^\]]+)\]\(([^)]+)\)").unwrap());
    text = LINK_RE
        .replace_all(&text, |caps: &regex::Captures| {
            let link_text = &caps[1];
            let url = &caps[2];
            format!("<a href=\"{url}\">{link_text}</a>")
        })
        .into_owned();

    // Step 13: Blockquotes (> text)
    static BLOCKQUOTE_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?m)^&gt;[ \t]?(.*)$").unwrap());
    text = BLOCKQUOTE_RE
        .replace_all(&text, |caps: &regex::Captures| {
            format!("<blockquote>{}</blockquote>", &caps[1])
        })
        .into_owned();

    // Step 14: Restore inline code placeholders
    for (idx, code) in inline_codes.iter().enumerate() {
        text = text.replace(&format!("\u{E000}IC{idx}\u{E000}"), code);
    }

    // Step 15: Restore code block placeholders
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
    fn test_validate_escaping_behavior() {
        for (input, expected) in [
            (
                "<p>Some <b>valid</b> HTML</p>",
                "&lt;p&gt;Some &lt;b&gt;valid&lt;/b&gt; HTML&lt;/p&gt;",
            ),
            ("", ""),
            ("5 > 3 & 2 < 4", "5 &gt; 3 &amp; 2 &lt; 4"),
        ] {
            assert_eq!(validate(input).unwrap().as_ref(), expected);
        }
        assert_eq!(
            preformatted("plain & <text>").unwrap(),
            "<pre>plain &amp; &lt;text&gt;</pre>"
        );
    }

    #[test]
    fn test_validate_closing_tag_behavior() {
        for input in ["</pre>", "</  pre  >", "</\tcode\t>", "</Code>", "</PRE>"] {
            assert!(validate(input).is_err(), "{input}");
        }
        for input in ["</b>", "</div>", "<pre>"] {
            assert!(validate(input).is_ok(), "{input}");
        }
        assert!(preformatted("bad </pre>").is_err());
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

    #[test]
    fn test_heading_becomes_bold() {
        let result = markdown_to_telegram_html("# Title\n\nbody");
        assert!(result.contains("<b>Title</b>"));
        assert!(!result.contains('#'));
    }

    #[test]
    fn test_bullet_list() {
        let result = markdown_to_telegram_html("- one\n- two");
        assert!(result.contains("• one"));
        assert!(result.contains("• two"));
    }

    #[test]
    fn test_strikethrough() {
        let result = markdown_to_telegram_html("~~gone~~");
        assert_eq!(result, "<s>gone</s>");
    }

    #[test]
    fn test_underscore_italic() {
        let result = markdown_to_telegram_html("this is _emphasised_ text");
        assert!(result.contains("<i>emphasised</i>"));
    }

    #[test]
    fn test_snake_case_underscores_stay_literal() {
        for input in ["markdown_to_telegram_html", "MY_CONSTANT value", "a_b"] {
            let result = markdown_to_telegram_html(input);
            assert!(result.contains(input), "{input} was rewritten to {result}");
        }
    }

    #[test]
    fn test_arithmetic_asterisks_stay_literal() {
        let result = markdown_to_telegram_html("2 * 3 * 4");
        assert!(!result.contains("<i>"));
    }

    #[test]
    fn test_horizontal_rule() {
        let result = markdown_to_telegram_html("a\n\n---\n\nb");
        assert!(!result.contains("---"));
        assert!(result.contains('─'));
    }

    #[test]
    fn test_strip_html_tags() {
        let html = markdown_to_telegram_html("# T\n**b** and `c`");
        let plain = strip_html_tags(&html);
        assert_eq!(plain, "T\nb and c");
    }

    #[test]
    fn test_markdown_in_fenced_code_stays_literal() {
        let input = "```\n# not a heading\n- not a bullet\n```";
        let result = markdown_to_telegram_html(input);
        assert!(result.contains("# not a heading"));
        assert!(result.contains("- not a bullet"));
    }
}
