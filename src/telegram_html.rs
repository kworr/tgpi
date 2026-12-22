//! Validation and splitting for Telegram's HTML subset.
//!
//! Text is decoded before measuring, so entities and UTF-8 bytes never count as
//! visible characters. UTF-16 code units match Telegram entity offsets and stay
//! conservative if the message-length check counts Unicode scalar values instead.

use std::cell::RefCell;
use std::fmt::Write as _;

use html5ever::tendril::StrTendril;
use html5ever::tokenizer::{
    BufferQueue, Tag, TagKind, Token, TokenSink, TokenSinkResult, Tokenizer, TokenizerOpts,
};
use html5ever::Attribute as HtmlAttribute;

const CONTEXT_CHARS: usize = 256;
const SUPPORTED_TAGS: [&str; 15] = [
    "a",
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
    "tg-spoiler",
    "span",
];

/// One validation repair or failure, with rejected input context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub line: u64,
    pub reason: String,
    pub context: String,
}

/// Fully prepared chunks. Every chunk uses the same parse mode.
#[derive(Debug)]
pub enum PreparedMessage {
    Html {
        chunks: Vec<String>,
        diagnostics: Vec<Diagnostic>,
    },
    Plain {
        chunks: Vec<String>,
        diagnostic: Diagnostic,
    },
}

#[derive(Clone, Debug)]
struct Element {
    name: String,
    start_tag: String,
}

impl Element {
    fn end_tag(&self) -> String {
        format!("</{}>", self.name)
    }
}

#[derive(Debug)]
enum Node {
    Start(Element),
    End(String),
    Text(String),
}

#[derive(Debug, Default)]
struct Validation {
    nodes: Vec<Node>,
    open: Vec<Element>,
    visible: String,
    diagnostics: Vec<Diagnostic>,
    failure: Option<Diagnostic>,
    line: u64,
}

impl Validation {
    fn process_token(&mut self, token: Token, line: u64) {
        self.line = line;
        match token {
            Token::CharacterTokens(text) => {
                self.visible.push_str(&text);
                if self.failure.is_none() {
                    self.nodes.push(Node::Text(text.to_string()));
                }
            }
            Token::TagToken(tag) => {
                if self.failure.is_none() {
                    self.process_tag(tag, line);
                }
            }
            Token::ParseError(reason) => {
                self.fail(line, reason.to_string(), "HTML tokenizer".to_string());
            }
            Token::CommentToken(text) => {
                self.fail(line, "HTML comments are not supported".to_string(), text.to_string());
            }
            Token::DoctypeToken(token) => {
                self.fail(
                    line,
                    "HTML doctypes are not supported".to_string(),
                    format!("{token:?}"),
                );
            }
            Token::NullCharacterToken => {
                self.fail(line, "null characters are not supported".to_string(), "\\0".to_string());
            }
            Token::EOFToken => {}
        }
    }

    fn process_tag(&mut self, tag: Tag, line: u64) {
        if tag.had_duplicate_attributes {
            self.fail(line, "duplicate HTML attributes".to_string(), tag_context(&tag));
            return;
        }
        match tag.kind {
            TagKind::StartTag => self.start_tag(tag, line),
            TagKind::EndTag => self.end_tag(tag, line),
        }
    }

    fn start_tag(&mut self, tag: Tag, line: u64) {
        let name = tag.name.to_string();
        if !SUPPORTED_TAGS.contains(&name.as_str()) {
            self.fail(
                line,
                format!("unsupported HTML tag <{name}>"),
                tag_context(&tag),
            );
            return;
        }
        let parent = self.open.last().map(|element| element.name.as_str());
        let attributes = match validate_attributes(&name, parent, &tag.attrs) {
            Ok(attributes) => attributes,
            Err(reason) => {
                self.fail(line, reason, tag_context(&tag));
                return;
            }
        };
        let element = Element {
            start_tag: render_start(&name, &attributes),
            name: name.clone(),
        };
        self.nodes.push(Node::Start(element.clone()));
        if tag.self_closing {
            self.nodes.push(Node::End(name));
        } else {
            self.open.push(element);
        }
    }

    fn end_tag(&mut self, tag: Tag, line: u64) {
        let name = tag.name.to_string();
        if !tag.attrs.is_empty() || tag.self_closing {
            self.fail(line, "invalid HTML end tag".to_string(), tag_context(&tag));
            return;
        }
        let Some(position) = self.open.iter().rposition(|element| element.name == name) else {
            self.fail(
                line,
                format!("unexpected HTML end tag </{name}>"),
                tag_context(&tag),
            );
            return;
        };

        let reopen = self.open[position + 1..].to_vec();
        if !reopen.is_empty() {
            self.diagnostics.push(Diagnostic {
                line,
                reason: format!("misnested HTML end tag </{name}> repaired"),
                context: tag_context(&tag),
            });
        }
        while self.open.len() > position {
            let element = self.open.pop().expect("open element above");
            self.nodes.push(Node::End(element.name));
        }
        for element in reopen {
            self.nodes.push(Node::Start(element.clone()));
            self.open.push(element);
        }
    }

    fn fail(&mut self, line: u64, reason: String, context: String) {
        if self.failure.is_some() {
            return;
        }
        self.failure = Some(Diagnostic {
            line,
            reason,
            context: context.chars().take(CONTEXT_CHARS).collect(),
        });
    }

    fn finish_open(&mut self) {
        if self.failure.is_some() || self.open.is_empty() {
            return;
        }
        let context = self
            .open
            .iter()
            .map(|element| element.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        self.diagnostics.push(Diagnostic {
            line: self.line,
            reason: "unclosed HTML tags closed at end of input".to_string(),
            context,
        });
        while let Some(element) = self.open.pop() {
            self.nodes.push(Node::End(element.name));
        }
    }
}

#[derive(Default)]
struct Validator {
    state: RefCell<Validation>,
}

impl TokenSink for Validator {
    type Handle = ();

    fn process_token(&self, token: Token, line_number: u64) -> TokenSinkResult<()> {
        self.state.borrow_mut().process_token(token, line_number);
        TokenSinkResult::Continue
    }

    fn end(&self) {
        self.state.borrow_mut().finish_open();
    }
}

#[derive(Debug)]
enum TelegramAttribute {
    Href(String),
    Expandable,
    Language(String),
    Spoiler,
}

fn validate_attributes(
    tag_name: &str,
    parent: Option<&str>,
    attributes: &[HtmlAttribute],
) -> Result<Vec<TelegramAttribute>, String> {
    let mut validated = Vec::new();
    for attribute in attributes {
        let name = attribute.name.local.to_string();
        let value = attribute.value.to_string();
        let parsed = match (tag_name, name.as_str()) {
            ("a", "href") if supported_href(&value) => TelegramAttribute::Href(value),
            ("blockquote", "expandable") if value.is_empty() => TelegramAttribute::Expandable,
            ("code", "class") if parent == Some("pre") && supported_language(&value) => {
                TelegramAttribute::Language(value)
            }
            ("span", "class") if value == "tg-spoiler" => TelegramAttribute::Spoiler,
            _ => {
                return Err(format!(
                    "unsupported attribute {name}={value:?} on <{tag_name}>"
                ));
            }
        };
        validated.push(parsed);
    }
    Ok(validated)
}

fn supported_href(href: &str) -> bool {
    let lower = href.trim().to_ascii_lowercase();
    ["https://", "http://", "tg://", "mailto:"]
        .iter()
        .any(|scheme| lower.starts_with(scheme))
}

fn supported_language(class: &str) -> bool {
    class.strip_prefix("language-").is_some_and(|language| {
        !language.is_empty()
            && language.chars().all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '_' | '-' | '+')
            })
    })
}

fn render_start(name: &str, attributes: &[TelegramAttribute]) -> String {
    let mut tag = format!("<{name}");
    for attribute in attributes {
        match attribute {
            TelegramAttribute::Href(value) => {
                write!(tag, " href=\"{}\"", escape_attribute(value))
                    .expect("write to String");
            }
            TelegramAttribute::Expandable => tag.push_str(" expandable"),
            TelegramAttribute::Language(value) => {
                write!(tag, " class=\"{}\"", escape_attribute(value)).expect("write to String");
            }
            TelegramAttribute::Spoiler => tag.push_str(" class=\"tg-spoiler\""),
        }
    }
    tag.push('>');
    tag
}

fn tag_context(tag: &Tag) -> String {
    format!("{tag:?}")
}

fn escape_text(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn escape_attribute(text: &str) -> String {
    escape_text(text).replace('"', "&quot;")
}

fn validate(html: &str) -> Validation {
    let input = BufferQueue::default();
    input.push_back(StrTendril::from(html));
    let tokenizer = Tokenizer::new(Validator::default(), TokenizerOpts::default());
    let _ = tokenizer.feed(&input);
    tokenizer.end();
    tokenizer.sink.state.into_inner()
}

/// Extract visible text for plain-text fallback.
/// Markup is removed and character references are decoded exactly once.
pub(crate) fn visible_text(html: &str) -> String {
    validate(html).visible
}

/// Validate and prepare all chunks before any Telegram request is sent.
///
/// `limit` counts decoded UTF-16 code units. A limit of at least two is
/// required to fit one astral character.
pub fn prepare(html: &str, limit: usize) -> PreparedMessage {
    assert!(limit >= 2, "Telegram limit must fit an astral character");
    let Validation {
        nodes,
        visible,
        diagnostics,
        failure,
        ..
    } = validate(html);
    if let Some(diagnostic) = failure {
        return plain_fallback(&visible, limit, diagnostic);
    }
    if visible.is_empty() {
        return PreparedMessage::Html {
            chunks: Vec::new(),
            diagnostics,
        };
    }

    let chunks = split_nodes(&nodes, limit, true);
    for chunk in &chunks {
        let checked = validate(chunk);
        let diagnostic = match checked.failure {
            Some(diagnostic) => Some(diagnostic),
            None => checked.diagnostics.into_iter().next(),
        };
        if let Some(diagnostic) = diagnostic {
            return plain_fallback(&visible, limit, diagnostic);
        }
        if visible_len(&checked.visible) > limit {
            return plain_fallback(
                &visible,
                limit,
                Diagnostic {
                    line: 0,
                    reason: "prepared chunk exceeds the visible Telegram limit".to_string(),
                    context: chunk.chars().take(CONTEXT_CHARS).collect(),
                },
            );
        }
    }
    PreparedMessage::Html {
        chunks,
        diagnostics,
    }
}

fn plain_fallback(visible: &str, limit: usize, diagnostic: Diagnostic) -> PreparedMessage {
    PreparedMessage::Plain {
        chunks: split_plain(visible, limit),
        diagnostic,
    }
}

fn split_plain(text: &str, limit: usize) -> Vec<String> {
    split_nodes(&[Node::Text(text.to_string())], limit, false)
}

struct ChunkBuilder {
    limit: usize,
    escape_text: bool,
    chunks: Vec<String>,
    current: String,
    visible: usize,
    open: Vec<Element>,
}

impl ChunkBuilder {
    fn new(limit: usize, escape_text: bool) -> Self {
        Self {
            limit,
            escape_text,
            chunks: Vec::new(),
            current: String::new(),
            visible: 0,
            open: Vec::new(),
        }
    }

    fn push_start(&mut self, element: &Element) {
        self.current.push_str(&element.start_tag);
        self.open.push(element.clone());
    }

    fn push_end(&mut self, name: &str) {
        let element = self.open.pop().expect("validated open element");
        debug_assert_eq!(element.name, name);
        self.current.push_str(&element.end_tag());
    }

    fn push_text(&mut self, text: &str) {
        let mut remainder = text;
        while !remainder.is_empty() {
            let fit = fit_prefix(remainder, self.limit - self.visible);
            if fit == 0 {
                self.finish_chunk();
                continue;
            }
            let cut = if fit == remainder.len() {
                fit
            } else {
                preferred_cut(remainder, fit)
            };
            let piece = &remainder[..cut];
            let rendered = self.render_text(piece);
            self.current.push_str(&rendered);
            self.visible += visible_len(piece);
            remainder = &remainder[cut..];
            if !remainder.is_empty() {
                self.finish_chunk();
            }
        }
    }

    fn render_text(&self, text: &str) -> String {
        if self.escape_text {
            escape_text(text)
        } else {
            text.to_string()
        }
    }

    fn finish_chunk(&mut self) {
        if self.current.is_empty() {
            return;
        }
        for element in self.open.iter().rev() {
            self.current.push_str(&element.end_tag());
        }
        self.chunks.push(std::mem::take(&mut self.current));
        self.visible = 0;
        for element in &self.open {
            self.current.push_str(&element.start_tag);
        }
    }

    fn finish(mut self) -> Vec<String> {
        if self.current.is_empty() {
            return self.chunks;
        }
        if self.visible == 0 && !self.chunks.is_empty() {
            self.chunks
                .last_mut()
                .expect("nonempty chunks")
                .push_str(&self.current);
        } else {
            self.chunks.push(self.current);
        }
        self.chunks
    }
}

fn split_nodes(nodes: &[Node], limit: usize, escape_text: bool) -> Vec<String> {
    let mut builder = ChunkBuilder::new(limit, escape_text);
    for node in nodes {
        match node {
            Node::Start(element) => builder.push_start(element),
            Node::End(name) => builder.push_end(name),
            Node::Text(text) => builder.push_text(text),
        }
    }
    builder.finish()
}

fn fit_prefix(text: &str, limit: usize) -> usize {
    let mut units = 0;
    let mut end = 0;
    for (index, character) in text.char_indices() {
        let next = units + character.len_utf16();
        if next > limit {
            break;
        }
        units = next;
        end = index + character.len_utf8();
    }
    end
}

fn preferred_cut(text: &str, fit: usize) -> usize {
    let prefix = &text[..fit];
    if let Some(index) = prefix.rfind('\n') {
        return index + 1;
    }
    if let Some((index, character)) = prefix
        .char_indices()
        .rev()
        .find(|(_, character)| character.is_whitespace())
    {
        return index + character.len_utf8();
    }
    fit
}

fn visible_len(text: &str) -> usize {
    text.encode_utf16().count()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn html_chunks(prepared: PreparedMessage) -> Vec<String> {
        match prepared {
            PreparedMessage::Html { chunks, .. } => chunks,
            PreparedMessage::Plain { diagnostic, .. } => {
                panic!("unexpected plain fallback: {}", diagnostic.reason)
            }
        }
    }

    fn plain_chunks(prepared: PreparedMessage) -> Vec<String> {
        match prepared {
            PreparedMessage::Plain { chunks, .. } => chunks,
            PreparedMessage::Html { chunks, .. } => {
                panic!("unexpected HTML result: {chunks:?}")
            }
        }
    }

    #[test]
    fn short_html_stays_whole() {
        assert_eq!(
            html_chunks(prepare("<b>hi</b>", 4096)),
            vec!["<b>hi</b>".to_string()]
        );
    }

    #[test]
    fn nested_tags_close_and_reopen_across_three_chunks() {
        let chunks = html_chunks(prepare(
            "<blockquote expandable><b><a href=\"https://example.com\">abcdef</a></b></blockquote>",
            2,
        ));
        assert_eq!(chunks.len(), 3);
        for (chunk, text) in chunks.iter().zip(["ab", "cd", "ef"]) {
            assert_eq!(
                chunk,
                &format!(
                    "<blockquote expandable><b><a href=\"https://example.com\">{text}</a></b></blockquote>"
                )
            );
            assert!(visible_len(text) <= 2);
        }
    }

    #[test]
    fn splitting_prefers_newline_then_word_then_utf8_boundary() {
        assert_eq!(
            html_chunks(prepare("<b>aaaa\nbbbb</b>", 5)),
            vec!["<b>aaaa\n</b>".to_string(), "<b>bbbb</b>".to_string()]
        );
        assert_eq!(
            html_chunks(prepare("<b>aaaa bbbb</b>", 6)),
            vec!["<b>aaaa </b>".to_string(), "<b>bbbb</b>".to_string()]
        );
        assert_eq!(
            html_chunks(prepare("<b>éé😀</b>", 2)),
            vec!["<b>éé</b>".to_string(), "<b>😀</b>".to_string()]
        );
    }

    #[test]
    fn entities_are_decoded_before_measuring() {
        let chunks = html_chunks(prepare("<b>&lt;&amp;&#x1F600;</b>", 2));
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks.concat(), "<b>&lt;&amp;</b><b>😀</b>");
    }

    #[test]
    fn allowed_misnesting_is_repaired_and_reported() {
        let prepared = prepare("<b>bold <i>both</b> italic</i>", 4096);
        match prepared {
            PreparedMessage::Html { chunks, diagnostics } => {
                assert_eq!(
                    chunks,
                    vec!["<b>bold <i>both</i></b><i> italic</i>".to_string()]
                );
                assert!(!diagnostics.is_empty());
            }
            PreparedMessage::Plain { diagnostic, .. } => {
                panic!("unexpected plain fallback: {}", diagnostic.reason)
            }
        }
    }

    #[test]
    fn telegram_attributes_are_validated() {
        assert_eq!(
            html_chunks(prepare(
                "<pre><code class=\"language-rust\">x</code></pre><span class=\"tg-spoiler\">s</span>",
                4096
            )),
            vec![
                "<pre><code class=\"language-rust\">x</code></pre><span class=\"tg-spoiler\">s</span>"
                    .to_string()
            ]
        );
        for invalid in [
            "<blockquote expandable=\"expandable\">x</blockquote>",
            "<code class=\"language-rust\">x</code>",
            "<span class=\"other\">x</span>",
            "<a href=\"javascript:alert(1)\">x</a>",
        ] {
            let _ = plain_chunks(prepare(invalid, 4096));
        }
    }

    #[test]
    fn invalid_html_uses_decoded_visible_plain_text() {
        let chunks = plain_chunks(prepare(
            "<b>ok</b><div>visible &amp; &#x1F600;</div>",
            4096,
        ));
        assert_eq!(chunks, vec!["okvisible & 😀".to_string()]);
    }

    #[test]
    fn plain_fallback_also_obeys_visible_limit() {
        let chunks = plain_chunks(prepare("<div>aaaa\nbbbb 😀</div>", 5));
        assert!(chunks.len() > 1);
        assert!(chunks.iter().all(|chunk| visible_len(chunk) <= 5));
        assert_eq!(chunks.concat(), "aaaa\nbbbb 😀");
    }

    #[test]
    fn unclosed_and_self_closing_tags_are_repaired() {
        let prepared = prepare("<b>unclosed", 4096);
        match prepared {
            PreparedMessage::Html { chunks, diagnostics } => {
                assert_eq!(chunks, vec!["<b>unclosed</b>".to_string()]);
                assert!(!diagnostics.is_empty());
            }
            PreparedMessage::Plain { diagnostic, .. } => {
                panic!("unexpected plain fallback: {}", diagnostic.reason)
            }
        }
        assert_eq!(
            html_chunks(prepare("<b/>x", 4096)),
            vec!["<b></b>x".to_string()]
        );
    }

    #[test]
    fn trailing_empty_elements_do_not_create_empty_messages() {
        assert_eq!(
            html_chunks(prepare("<b>aa</b><i></i>", 2)),
            vec!["<b>aa</b><i></i>".to_string()]
        );
        let chunks = html_chunks(prepare("<b>aa</b><i>bb</i>", 2));
        assert_eq!(chunks.len(), 2);
        assert!(chunks.iter().all(|chunk| !chunk.is_empty()));
    }

    #[test]
    fn attribute_entities_are_decoded_and_escaped() {
        assert_eq!(
            html_chunks(prepare(
                "<a href=\"https://example.com?a=1&amp;b=2\">x</a>",
                4096
            )),
            vec!["<a href=\"https://example.com?a=1&amp;b=2\">x</a>".to_string()]
        );
    }
}
