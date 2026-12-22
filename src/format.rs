use html5ever::tendril::StrTendril;
use html5ever::tokenizer::{
    BufferQueue, Tag, TagKind, Token, TokenSink, TokenSinkResult, Tokenizer, TokenizerOpts,
};
use regex::{Regex, RegexBuilder};
use std::{borrow::Cow, cell::RefCell, sync::LazyLock};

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

#[derive(Debug)]
struct RestoreElement {
    name: String,
    escaped_start: String,
    restored_start: Option<String>,
}

#[derive(Debug)]
enum RestoreNode {
    Start(usize),
    End(usize, String),
    Text(String),
}

#[derive(Debug, Default)]
struct TagRestoration {
    nodes: Vec<RestoreNode>,
    elements: Vec<RestoreElement>,
    open: Vec<usize>,
}

impl TagRestoration {
    fn process_tag(&mut self, tag: Tag, source: String) {
        match tag.kind {
            TagKind::StartTag => self.start_tag(tag, source),
            TagKind::EndTag => self.end_tag(tag, source),
        }
    }

    fn start_tag(&mut self, tag: Tag, source: String) {
        let name = tag.name.to_string();
        if !is_restorable_tag(&name) || tag.self_closing || tag.had_duplicate_attributes {
            self.nodes.push(RestoreNode::Text(source));
            return;
        }

        let nested_anchor =
            name == "a" && self.open.iter().any(|id| self.elements[*id].name == "a");
        let restored_start = if name == "a" {
            restored_anchor_start(&tag, nested_anchor)
        } else if tag.attrs.is_empty() {
            Some(render_start_tag(&tag))
        } else {
            None
        };
        let id = self.elements.len();
        self.elements.push(RestoreElement {
            name,
            escaped_start: source,
            restored_start,
        });
        self.nodes.push(RestoreNode::Start(id));
        self.open.push(id);
    }

    fn end_tag(&mut self, tag: Tag, source: String) {
        let name = tag.name.to_string();
        if !is_restorable_tag(&name)
            || !tag.attrs.is_empty()
            || tag.self_closing
            || tag.had_duplicate_attributes
        {
            self.nodes.push(RestoreNode::Text(source));
            return;
        }

        let Some(position) = self
            .open
            .iter()
            .rposition(|id| self.elements[*id].name == name)
        else {
            self.nodes.push(RestoreNode::Text(source));
            return;
        };

        // Misnested children stay literal rather than making the parent unsafe.
        while self.open.len() > position + 1 {
            let id = self.open.pop().expect("open element above parent");
            self.elements[id].restored_start = None;
        }
        let id = self.open.pop().expect("matched open element");
        self.nodes.push(RestoreNode::End(id, source));
    }

    fn finish(&mut self) {
        for id in self.open.drain(..) {
            self.elements[id].restored_start = None;
        }
    }

    fn render(&self) -> String {
        let mut output = String::new();
        for node in &self.nodes {
            match node {
                RestoreNode::Start(id) => {
                    let element = &self.elements[*id];
                    output.push_str(
                        element
                            .restored_start
                            .as_deref()
                            .unwrap_or(&element.escaped_start),
                    );
                }
                RestoreNode::End(id, source) => {
                    let element = &self.elements[*id];
                    if element.restored_start.is_some() {
                        output.push_str(&format!("</{}>", element.name));
                    } else {
                        output.push_str(source);
                    }
                }
                RestoreNode::Text(text) => output.push_str(text),
            }
        }
        output
    }
}

#[derive(Debug, Default)]
struct SingleTag {
    tag: Option<Tag>,
    invalid: bool,
}

#[derive(Debug, Default)]
struct SingleTagSink {
    state: RefCell<SingleTag>,
}

impl TokenSink for SingleTagSink {
    type Handle = ();

    fn process_token(&self, token: Token, _line_number: u64) -> TokenSinkResult<()> {
        let mut state = self.state.borrow_mut();
        match token {
            Token::TagToken(tag) if state.tag.is_none() => state.tag = Some(tag),
            // Inserted CR references emit this warning but preserve the character.
            Token::ParseError(reason) if reason == "Invalid numeric character reference" => {}
            Token::EOFToken => {}
            _ => state.invalid = true,
        }
        TokenSinkResult::Continue
    }
}

fn is_restorable_tag(name: &str) -> bool {
    name == "a" || name == "tg-spoiler" || PASSTHROUGH_TAGS.contains(&name)
}

fn escape_attribute(text: &str) -> String {
    escape_html(text).replace('"', "&quot;")
}

fn render_start_tag(tag: &Tag) -> String {
    let mut rendered = format!("<{}", tag.name);
    for attribute in &tag.attrs {
        rendered.push(' ');
        rendered.push_str(&attribute.name.local);
        rendered.push_str("=\"");
        rendered.push_str(&escape_attribute(&attribute.value));
        rendered.push('"');
    }
    rendered.push('>');
    rendered
}

/// Keep inner anchors escaped because HTML forbids nested links.
fn restored_anchor_start(tag: &Tag, nested: bool) -> Option<String> {
    if nested || tag.attrs.len() != 1 {
        return None;
    }
    let attribute = &tag.attrs[0];
    let href = attribute.value.to_string();
    if attribute.name.local.to_string() != "href" || !is_supported_href(&href) {
        return None;
    }
    Some(render_start_tag(tag))
}

/// Find the end of one tag-shaped source span, ignoring brackets inside quotes.
/// A nested opening bracket invalidates this candidate so a later valid tag can
/// still be considered independently.
fn source_tag_end(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut cursor = start + "&lt;".len();
    if bytes.get(cursor) == Some(&b'/') {
        cursor += 1;
    }
    if !bytes
        .get(cursor)
        .is_some_and(|byte| byte.is_ascii_alphabetic())
    {
        return None;
    }
    cursor += 1;

    let mut quote = None;
    while cursor < bytes.len() {
        let byte = bytes[cursor];
        if let Some(delimiter) = quote {
            if byte == delimiter {
                quote = None;
            }
        } else {
            match byte {
                b'\'' | b'"' => quote = Some(byte),
                b'&' if bytes[cursor..].starts_with(b"&lt;") => return None,
                b'&' if bytes[cursor..].starts_with(b"&gt;") => {
                    return Some(cursor + "&gt;".len());
                }
                _ => {}
            }
        }
        cursor += 1;
    }
    None
}

/// Tokenize one complete source tag without decoding any surrounding text.
fn parse_source_tag(source: &str) -> Option<Tag> {
    let parser_input = format!("<{}>", &source["&lt;".len()..source.len() - "&gt;".len()])
        // Character references bypass the tokenizer's CR-to-LF normalization.
        .replace('\r', "&#13;");
    let input = BufferQueue::default();
    input.push_back(StrTendril::from(parser_input));
    let options = TokenizerOpts {
        discard_bom: false,
        ..TokenizerOpts::default()
    };
    let tokenizer = Tokenizer::new(SingleTagSink::default(), options);
    let _ = tokenizer.feed(&input);
    tokenizer.end();
    let state = tokenizer.sink.state.into_inner();
    if state.invalid { None } else { state.tag }
}

/// Restore balanced pairs of Telegram HTML tags that survived `escape_html`.
/// Only complete tag candidates are decoded for html5ever. Other input and all
/// non-restored tags retain their exact escaped source spelling. A malformed
/// candidate stays literal without suppressing unrelated valid pairs.
fn restore_telegram_html_tags(text: &str) -> String {
    if !text.contains("&lt;") {
        return text.to_string();
    }

    let mut restoration = TagRestoration::default();
    let mut copied_until = 0;
    let mut search_from = 0;
    while let Some(relative_start) = text[search_from..].find("&lt;") {
        let start = search_from + relative_start;
        let Some(end) = source_tag_end(text, start) else {
            search_from = start + "&lt;".len();
            continue;
        };
        let source = &text[start..end];
        let Some(tag) = parse_source_tag(source) else {
            search_from = start + "&lt;".len();
            continue;
        };

        restoration
            .nodes
            .push(RestoreNode::Text(text[copied_until..start].to_string()));
        restoration.process_tag(tag, source.to_string());
        copied_until = end;
        search_from = end;
    }
    restoration
        .nodes
        .push(RestoreNode::Text(text[copied_until..].to_string()));
    restoration.finish();
    restoration.render()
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
    fn test_literal_html_same_tag_nesting() {
        for input in [
            "<b>outer <b>inner</b> tail</b>",
            "<i>outer <i>inner</i> tail</i>",
        ] {
            assert_eq!(markdown_to_telegram_html(input), input);
        }
    }

    #[test]
    fn test_literal_html_same_tag_spoiler_nesting() {
        let input = "<tg-spoiler>outer <tg-spoiler>inner</tg-spoiler> tail</tg-spoiler>";
        assert_eq!(markdown_to_telegram_html(input), input);
    }

    #[test]
    fn test_literal_html_anchor_with_nested_content() {
        let input = "<a href=\"https://example.com\">outer <b>bold <b>inner</b></b> tail</a>";
        assert_eq!(markdown_to_telegram_html(input), input);
    }

    #[test]
    fn test_nested_literal_anchors_keep_inner_tags_escaped() {
        // Nested links are invalid HTML. Preserve the outer link, but do not
        // invent nested-link support by restoring the inner anchor.
        let input = "<a href=\"https://outer.example\">outer <a href=\"https://inner.example\">inner</a> tail</a>";
        let expected = "<a href=\"https://outer.example\">outer &lt;a href=\"https://inner.example\"&gt;inner&lt;/a&gt; tail</a>";
        assert_eq!(markdown_to_telegram_html(input), expected);
    }

    #[test]
    fn test_literal_html_mixed_same_tag_nesting() {
        let input = "<b>outer <i>italic <b>inner</b></i> tail</b>";
        assert_eq!(markdown_to_telegram_html(input), input);
    }

    #[test]
    fn test_unpaired_literal_tag_pairs_stay_escaped() {
        for (input, expected) in [
            ("<b>unclosed", "&lt;b&gt;unclosed"),
            ("orphan</b>", "orphan&lt;/b&gt;"),
            (
                "<b>unclosed <i>paired</i>",
                "&lt;b&gt;unclosed <i>paired</i>",
            ),
        ] {
            assert_eq!(markdown_to_telegram_html(input), expected);
        }
    }

    #[test]
    fn test_unsupported_anchor_with_nested_formatting_stays_escaped() {
        let input = "<a href=\"javascript:alert(1)\"><b>x</b></a>";
        let expected = "&lt;a href=\"javascript:alert(1)\"&gt;<b>x</b>&lt;/a&gt;";
        assert_eq!(markdown_to_telegram_html(input), expected);
    }

    #[test]
    fn test_literal_entity_spellings_are_preserved() {
        let input = "&lt;b&gt;literal&lt;/b&gt; &amp; &#60; <b>&lt;&amp;&#60;</b>";
        let expected = "&amp;lt;b&amp;gt;literal&amp;lt;/b&amp;gt; &amp;amp; &amp;#60; <b>&amp;lt;&amp;amp;&amp;#60;</b>";
        assert_eq!(markdown_to_telegram_html(input), expected);
    }

    #[test]
    fn test_literal_tag_restoration_preserves_bom_and_carriage_returns() {
        let input = "\u{feff}<b>one</b>\r\n<i>two</i>\rthree";
        assert_eq!(markdown_to_telegram_html(input), input);
    }

    #[test]
    fn test_code_placeholders_survive_literal_tag_restoration() {
        let input = "<b>outside</b> `<i>inline</i>`\n```\n<tg-spoiler>block</tg-spoiler>\n```";
        let expected = "<b>outside</b> <code>&lt;i&gt;inline&lt;/i&gt;</code>\n<pre>&lt;tg-spoiler&gt;block&lt;/tg-spoiler&gt;</pre>";
        assert_eq!(markdown_to_telegram_html(input), expected);
    }

    #[test]
    fn test_literal_html_source_comparison_preserves_valid_pair() {
        let input = "2 < 3 and <b>bold</b>";
        let expected = "2 &lt; 3 and <b>bold</b>";
        assert_eq!(markdown_to_telegram_html(input), expected);
    }

    #[test]
    fn test_literal_html_source_unknown_tag_spelling() {
        let input = "<not a tag> and <b>bold</b>";
        let expected = "&lt;not a tag&gt; and <b>bold</b>";
        assert_eq!(markdown_to_telegram_html(input), expected);
    }

    #[test]
    fn test_literal_html_source_malformed_suffix_preserves_valid_pair() {
        let input = "<b>good</b> and <broken";
        let expected = "<b>good</b> and &lt;broken";
        assert_eq!(markdown_to_telegram_html(input), expected);
    }

    #[test]
    fn test_literal_html_source_unquoted_attributes() {
        for (input, expected) in [
            ("<b class=x>literal", "&lt;b class=x&gt;literal"),
            ("<not class=x>literal", "&lt;not class=x&gt;literal"),
            ("literal</b class=x>", "literal&lt;/b class=x&gt;"),
        ] {
            assert_eq!(markdown_to_telegram_html(input), expected);
        }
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
