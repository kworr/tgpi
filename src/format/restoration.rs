use html5ever::tendril::StrTendril;
use html5ever::tokenizer::{
    BufferQueue, Tag, Token, TokenSink, TokenSinkResult, Tokenizer, TokenizerOpts,
};
use std::cell::RefCell;

use super::{PlaceholderNamespace, RestoreNode, TagRestoration};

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

#[derive(Debug)]
pub(super) struct LiteralCodeRegion {
    pub(super) restored: String,
    pub(super) escaped: String,
}

impl TagRestoration {
    fn render_escaped_node(&self, node: &RestoreNode) -> String {
        match node {
            RestoreNode::Start(id) => self.elements[*id].escaped_start.clone(),
            RestoreNode::End(_, source) | RestoreNode::Text(source) => source.clone(),
        }
    }

    fn literal_code_region(
        &self,
        start: usize,
        end: usize,
        id: usize,
    ) -> LiteralCodeRegion {
        let element = &self.elements[id];
        let mut restored = element
            .restored_start
            .clone()
            .unwrap_or_else(|| element.escaped_start.clone());
        let mut escaped = element.escaped_start.clone();
        for node in &self.nodes[start + 1..end] {
            match node {
                RestoreNode::Start(inner) => {
                    let source = &self.elements[*inner].escaped_start;
                    restored.push_str(source);
                    escaped.push_str(source);
                }
                RestoreNode::End(_, source) | RestoreNode::Text(source) => {
                    restored.push_str(source);
                    escaped.push_str(source);
                }
            }
        }
        let RestoreNode::End(_, source) = &self.nodes[end] else {
            unreachable!("literal code region must end with its matched tag");
        };
        if element.restored_start.is_some() {
            restored.push_str(&format!("</{}>", element.name));
        } else {
            restored.push_str(source);
        }
        escaped.push_str(source);
        LiteralCodeRegion { restored, escaped }
    }

    fn render_with_literal_code_placeholders(
        &self,
        placeholders: &PlaceholderNamespace,
    ) -> (String, Vec<LiteralCodeRegion>) {
        let mut output = String::new();
        let mut regions = Vec::new();
        let mut index = 0;
        while index < self.nodes.len() {
            let opaque = match &self.nodes[index] {
                RestoreNode::Start(id) => {
                    let element = &self.elements[*id];
                    if matches!(element.name.as_str(), "pre" | "code") {
                        self.nodes[index + 1..]
                            .iter()
                            .position(|node| match node {
                                RestoreNode::End(end_id, _) => end_id == id,
                                _ => false,
                            })
                            .map(|offset| (index + 1 + offset, *id))
                    } else {
                        None
                    }
                }
                _ => None,
            };
            if let Some((end, id)) = opaque {
                let placeholder = placeholders.marker("LC", regions.len());
                regions.push(self.literal_code_region(index, end, id));
                output.push_str(&placeholder);
                index = end + 1;
            } else {
                output.push_str(&self.render_escaped_node(&self.nodes[index]));
                index += 1;
            }
        }
        (output, regions)
    }
}

/// Restore balanced pairs of Telegram HTML tags that survived `escape_html`.
/// Only complete tag candidates are decoded for html5ever. Other input and all
/// non-restored tags retain their exact escaped source spelling. A malformed
/// candidate stays literal without suppressing unrelated valid pairs.
fn parse_tag_restoration(text: &str) -> TagRestoration {
    let mut restoration = TagRestoration::default();
    if !text.contains("&lt;") {
        restoration
            .nodes
            .push(RestoreNode::Text(text.to_string()));
        return restoration;
    }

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
    restoration
}

pub(super) fn restore_telegram_html_tags(text: &str) -> String {
    parse_tag_restoration(text).render()
}

pub(super) fn protect_literal_code_regions(
    text: &str,
    placeholders: &PlaceholderNamespace,
) -> (String, Vec<LiteralCodeRegion>) {
    parse_tag_restoration(text).render_with_literal_code_placeholders(placeholders)
}

pub(super) fn restore_escaped_literal_code_regions(
    text: &str,
    regions: &[LiteralCodeRegion],
    placeholders: &PlaceholderNamespace,
) -> String {
    let mut text = text.to_string();
    for (index, region) in regions.iter().enumerate() {
        text = text.replace(&placeholders.marker("LC", index), &region.escaped);
    }
    text
}
