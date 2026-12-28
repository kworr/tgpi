//! One rich-message transcript per prompt turn.
//!
//! Thinking, tool calls, answer text, errors and photos accumulate in a single
//! open Telegram rich message. When the rendered Markdown no longer fits the
//! rich message limits, the open message is closed and a new one starts. The
//! final answer, an abort or an error closes the active message.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use log::warn;
use smol::channel as mpsc;
use tgbot::api::Client;

use crate::bot::progress::{self, ToolCall};
use crate::bot::transport::{self, ChatId, MessageId, RichMedia, ThreadId};
use crate::config::ToolVerbosity;
use crate::error::Result;

/// Telegram rich message text limit (UTF-8 characters).
pub(crate) const RICH_CHAR_LIMIT: usize = 32_768;
/// Telegram rich message block limit (table rows and list items included).
pub(crate) const RICH_BLOCK_LIMIT: usize = 500;
/// Minimum interval between edits of the same open turn message.
pub(crate) const RICH_EDIT_INTERVAL: Duration = Duration::from_millis(1000);

/// One piece of the turn transcript, in display order.
#[derive(Debug, Clone)]
pub(crate) enum TurnPart {
    Thinking(String),
    Tool { call: ToolCall, tail: Vec<String> },
    Text(String),
    Error(String),
    Photo { id: String },
}

/// Break Telegram rich-HTML block tags in model text without hiding them.
///
/// Rich Markdown parses arbitrary HTML even inside code fences nested in a
/// `<details>` block, so a literal `<details>` or `</details>` in thinking,
/// tool output, or an answer can corrupt the wrapper or make Telegram reject
/// the message with `RICH_MESSAGE_CONTENT_REQUIRED`. A zero-width space after
/// `<` keeps the characters visible while making the tag literal.
fn neutralize_block_html(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'<' {
            let ch = text[index..].chars().next().expect("valid utf-8");
            out.push(ch);
            index += ch.len_utf8();
            continue;
        }
        let mut name_start = index + 1;
        if name_start < bytes.len() && bytes[name_start] == b'/' {
            name_start += 1;
        }
        let mut name_end = name_start;
        while name_end < bytes.len()
            && (bytes[name_end].is_ascii_alphanumeric() || bytes[name_end] == b'-')
        {
            name_end += 1;
        }
        let name = text[name_start..name_end].to_ascii_lowercase();
        out.push('<');
        if is_block_html_tag(&name) {
            out.push('\u{200b}');
        }
        out.push_str(&text[index + 1..name_end]);
        index = name_end;
    }
    out
}

fn is_block_html_tag(name: &str) -> bool {
    name.starts_with("tg-")
        || matches!(
            name,
            "details"
                | "summary"
                | "blockquote"
                | "aside"
                | "table"
                | "caption"
                | "thead"
                | "tbody"
                | "tfoot"
                | "tr"
                | "th"
                | "td"
                | "pre"
                | "ul"
                | "ol"
                | "li"
                | "p"
                | "h1"
                | "h2"
                | "h3"
                | "h4"
                | "h5"
                | "h6"
                | "footer"
                | "hr"
                | "figure"
                | "figcaption"
                | "cite"
                | "img"
                | "video"
                | "audio"
                | "input"
        )
}

fn fence(content: &str) -> String {
    let mut ticks = 3;
    while content.contains(&"`".repeat(ticks)) {
        ticks += 1;
    }
    let fence = "`".repeat(ticks);
    let content = content.trim_end_matches('\n');
    format!("{fence}\n{content}\n{fence}")
}

fn render_tool(call: &ToolCall, tail: &[String], verbosity: ToolVerbosity) -> String {
    if !progress::is_visible(verbosity, call) {
        return String::new();
    }
    let icon = match call.is_error {
        None => "🔧",
        Some(true) => "❌",
        Some(false) => "✅",
    };
    let name = neutralize_block_html(&call.name);
    let mut summary = format!("{icon} {name}");
    if let Some(duration_ms) = call.duration_ms {
        summary.push_str(&format!(" · {:.1}s", duration_ms as f64 / 1000.0));
    }
    let mut body = String::new();
    if let Some(command) = call
        .summary
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        body.push_str(&fence(&neutralize_block_html(command)));
    }
    if !tail.is_empty() && (verbosity == ToolVerbosity::All || call.is_error == Some(true)) {
        if !body.is_empty() {
            body.push_str("\n\n");
        }
        let tail = tail
            .iter()
            .map(|line| neutralize_block_html(line))
            .collect::<Vec<_>>()
            .join("\n");
        body.push_str(&fence(&tail));
    }
    if body.is_empty() {
        summary
    } else {
        format!("<details><summary>{summary}</summary>\n\n{body}\n\n</details>")
    }
}

fn render_part(part: &TurnPart, verbosity: ToolVerbosity) -> String {
    match part {
        TurnPart::Thinking(text) => {
            let text = text.trim();
            if text.is_empty() {
                String::new()
            } else {
                let text = neutralize_block_html(text);
                format!("<details><summary>💭 Thinking</summary>\n\n{text}\n\n</details>")
            }
        }
        TurnPart::Tool { call, tail } => render_tool(call, tail, verbosity),
        TurnPart::Text(text) => neutralize_block_html(text.trim_matches('\n')),
        TurnPart::Error(message) => format!("❌ {}", neutralize_block_html(message.trim())),
        TurnPart::Photo { id } => format!("![](tg://photo?id={id})"),
    }
}

/// Render turn parts into one rich Markdown document.
#[cfg(test)]
pub(crate) fn render_parts(parts: &[TurnPart], verbosity: ToolVerbosity) -> String {
    let mut rendered = Vec::new();
    for part in parts {
        let text = render_part(part, verbosity);
        if !text.trim().is_empty() {
            rendered.push(text);
        }
    }
    rendered.join("\n\n")
}

// ---------------------------------------------------------------------------
// Block-aware Markdown splitting
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum UnitKind {
    Paragraph(Vec<String>),
    ListItem(Vec<String>),
    Quote(Vec<String>),
    Fence {
        open: String,
        body: Vec<String>,
        close: String,
    },
    Table {
        head: Vec<String>,
        rows: Vec<String>,
    },
    Details {
        open: String,
        body: Vec<Unit>,
        close: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
struct Unit {
    kind: UnitKind,
}

fn is_fence_line(line: &str) -> Option<(char, usize)> {
    let trimmed = line.trim_start();
    for marker in ['`', '~'] {
        let count = trimmed.chars().take_while(|ch| *ch == marker).count();
        if count >= 3 {
            return Some((marker, count));
        }
    }
    None
}

fn is_table_separator(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.contains('-')
        && trimmed.contains('|')
        && trimmed
            .chars()
            .all(|ch| matches!(ch, '|' | '-' | ':' | ' ' | '\t'))
}

fn is_heading(line: &str) -> bool {
    let trimmed = line.trim_start();
    let hashes = trimmed.chars().take_while(|ch| *ch == '#').count();
    (1..=6).contains(&hashes) && trimmed.chars().nth(hashes) == Some(' ')
}

fn is_hr(line: &str) -> bool {
    let trimmed = line.trim();
    ['-', '*', '_'].iter().any(|marker| {
        trimmed.len() >= 3
            && trimmed.chars().all(|ch| ch == *marker)
            && trimmed.chars().count() == trimmed.len()
    })
}

fn list_marker_len(line: &str) -> Option<usize> {
    let indent = line.len() - line.trim_start().len();
    let rest = &line[indent..];
    for marker in ["- ", "* ", "+ "] {
        if rest.starts_with(marker) {
            return Some(indent + marker.len());
        }
    }
    let digits = rest.chars().take_while(|ch| ch.is_ascii_digit()).count();
    if digits > 0 {
        let after = &rest[digits..];
        if let Some(stripped) = after.strip_prefix(". ")
            && !stripped.is_empty()
        {
            return Some(indent + digits + 2);
        }
    }
    None
}

fn is_list_item(line: &str) -> bool {
    list_marker_len(line).is_some()
}

fn is_details_open(line: &str) -> bool {
    line.trim_start().starts_with("<details")
}

fn is_details_close(line: &str) -> bool {
    line.trim_start().starts_with("</details>")
}

fn starts_block(line: &str) -> bool {
    let trimmed = line.trim_start();
    is_fence_line(line).is_some()
        || is_heading(line)
        || is_hr(line)
        || is_list_item(line)
        || trimmed.starts_with('>')
        || is_details_open(line)
        || is_details_close(line)
}

fn parse_units(lines: &[String]) -> Vec<Unit> {
    let mut units = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        let line = &lines[index];
        if line.trim().is_empty() {
            index += 1;
            continue;
        }
        if let Some((marker, count)) = is_fence_line(line) {
            let open = line.clone();
            let mut body = Vec::new();
            index += 1;
            let mut close = None;
            while index < lines.len() {
                if let Some((end_marker, end_count)) = is_fence_line(&lines[index])
                    && end_marker == marker
                    && end_count >= count
                {
                    close = Some(lines[index].clone());
                    index += 1;
                    break;
                }
                body.push(lines[index].clone());
                index += 1;
            }
            let close = close.unwrap_or_else(|| {
                let indent = &open[..open.len() - open.trim_start().len()];
                format!("{indent}{}", marker.to_string().repeat(count))
            });
            units.push(Unit {
                kind: UnitKind::Fence { open, body, close },
            });
            continue;
        }
        if line.contains('|') && index + 1 < lines.len() && is_table_separator(&lines[index + 1]) {
            let head = vec![line.clone(), lines[index + 1].clone()];
            index += 2;
            let mut rows = Vec::new();
            while index < lines.len()
                && lines[index].contains('|')
                && !lines[index].trim().is_empty()
            {
                rows.push(lines[index].clone());
                index += 1;
            }
            units.push(Unit {
                kind: UnitKind::Table { head, rows },
            });
            continue;
        }
        if is_details_open(line) {
            let open = line.clone();
            let mut depth = 1usize;
            let mut body_lines = Vec::new();
            index += 1;
            let mut close = None;
            while index < lines.len() {
                let current = &lines[index];
                if is_details_open(current) {
                    depth += 1;
                }
                if is_details_close(current) {
                    depth -= 1;
                    if depth == 0 {
                        close = Some(current.clone());
                        index += 1;
                        break;
                    }
                }
                body_lines.push(current.clone());
                index += 1;
            }
            let close = close.unwrap_or_else(|| "</details>".to_string());
            units.push(Unit {
                kind: UnitKind::Details {
                    open,
                    body: parse_units(&body_lines),
                    close,
                },
            });
            continue;
        }
        if line.trim_start().starts_with('>') {
            let mut quote = Vec::new();
            while index < lines.len() && lines[index].trim_start().starts_with('>') {
                quote.push(lines[index].clone());
                index += 1;
            }
            units.push(Unit {
                kind: UnitKind::Quote(quote),
            });
            continue;
        }
        if is_list_item(line) {
            let mut item = vec![line.clone()];
            index += 1;
            while index < lines.len() {
                let next = &lines[index];
                if next.trim().is_empty()
                    || is_list_item(next)
                    || starts_block(next)
                    || !next.starts_with([' ', '\t'])
                {
                    break;
                }
                item.push(next.clone());
                index += 1;
            }
            units.push(Unit {
                kind: UnitKind::ListItem(item),
            });
            continue;
        }
        if is_heading(line) || is_hr(line) {
            units.push(Unit {
                kind: UnitKind::Paragraph(vec![line.clone()]),
            });
            index += 1;
            continue;
        }
        let mut paragraph = Vec::new();
        while index < lines.len() {
            let current = &lines[index];
            if current.trim().is_empty() || (!paragraph.is_empty() && starts_block(current)) {
                break;
            }
            paragraph.push(current.clone());
            index += 1;
        }
        units.push(Unit {
            kind: UnitKind::Paragraph(paragraph),
        });
    }
    units
}

fn unit_blocks(unit: &Unit) -> usize {
    match &unit.kind {
        UnitKind::Paragraph(_) | UnitKind::ListItem(_) | UnitKind::Quote(_) => 1,
        UnitKind::Fence { .. } => 1,
        UnitKind::Table { rows, .. } => 1 + rows.len(),
        UnitKind::Details { body, .. } => 1 + body.iter().map(unit_blocks).sum::<usize>(),
    }
}

/// Count top-level rich blocks conservatively (table rows and list items count).
pub(crate) fn count_blocks(markdown: &str) -> usize {
    let lines: Vec<String> = markdown.lines().map(str::to_string).collect();
    parse_units(&lines).iter().map(unit_blocks).sum()
}

// ---------------------------------------------------------------------------
// Turn model and Telegram printer
// ---------------------------------------------------------------------------

/// One event from the session side to the printer task.
#[derive(Debug, Clone)]
pub(crate) enum TurnUpdate {
    Thinking(String),
    ToolStart {
        id: String,
        name: String,
        summary: Option<String>,
    },
    ToolOutput {
        id: String,
        output: String,
    },
    ToolEnd {
        id: String,
        is_error: Option<bool>,
        duration_ms: Option<u64>,
    },
    Text(String),
    Error(String),
    Photo {
        id: String,
        file_id: String,
    },
    Finish {
        fallback_text: String,
    },
    Steer,
}

#[derive(Debug, Clone)]
struct Chunk {
    owner: u64,
    text: String,
}

struct PartEntry {
    id: u64,
    part: TurnPart,
    chunks: Vec<u64>,
}

/// Answers are sent as their own rich messages, never mixed with progress parts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MessageKind {
    Activity,
    Answer,
    Error,
}

fn part_kind(part: &TurnPart) -> MessageKind {
    match part {
        TurnPart::Thinking(_) | TurnPart::Tool { .. } | TurnPart::Photo { .. } => {
            MessageKind::Activity
        }
        TurnPart::Text(_) => MessageKind::Answer,
        TurnPart::Error(_) => MessageKind::Error,
    }
}

struct TrackedMessage {
    kind: MessageKind,
    id: Option<MessageId>,
    chunks: Vec<u64>,
    dirty: bool,
    sealed: bool,
}

struct TurnState {
    verbosity: ToolVerbosity,
    parts: Vec<PartEntry>,
    chunks: HashMap<u64, Chunk>,
    messages: Vec<TrackedMessage>,
    next_part_id: u64,
    next_chunk_id: u64,
    tool_parts: HashMap<String, u64>,
    pending_tools: HashSet<u64>,
    media: HashMap<String, String>,
    text_seen: bool,
    no_more_content: bool,
    force_new_message: bool,
}

impl TurnState {
    fn new(verbosity: ToolVerbosity) -> Self {
        Self {
            verbosity,
            parts: Vec::new(),
            chunks: HashMap::new(),
            messages: Vec::new(),
            next_part_id: 1,
            next_chunk_id: 1,
            tool_parts: HashMap::new(),
            pending_tools: HashSet::new(),
            media: HashMap::new(),
            text_seen: false,
            no_more_content: false,
            force_new_message: false,
        }
    }

    /// One turn part is one atomic block: it is never split or reformatted.
    fn part_chunks(&self, part: &TurnPart) -> Vec<String> {
        let markdown = render_part(part, self.verbosity);
        if markdown.trim().is_empty() {
            Vec::new()
        } else {
            vec![markdown]
        }
    }

    fn alloc_chunk(&mut self, owner: u64, text: String) -> u64 {
        let id = self.next_chunk_id;
        self.next_chunk_id += 1;
        self.chunks.insert(id, Chunk { owner, text });
        id
    }

    fn ensure_tail(&mut self, kind: MessageKind) -> usize {
        if self
            .messages
            .last()
            .is_none_or(|message| message.kind != kind || message.sealed)
        {
            self.messages.push(TrackedMessage {
                kind,
                id: None,
                chunks: Vec::new(),
                dirty: false,
                sealed: false,
            });
        }
        self.messages.len() - 1
    }

    fn overflows(&self, tail: usize, ids: &[u64]) -> bool {
        let current = self.render_chunks(&self.messages[tail].chunks);
        if current.is_empty() {
            return false;
        }
        let added = self.render_chunks(ids);
        if added.is_empty() {
            return false;
        }
        let chars = current.chars().count() + 2 + added.chars().count();
        let blocks = count_blocks(&current) + count_blocks(&added);
        chars > RICH_CHAR_LIMIT || blocks > RICH_BLOCK_LIMIT
    }

    fn start_new_message(&mut self) {
        self.force_new_message = true;
    }

    fn append_chunks_to_tail(&mut self, kind: MessageKind, ids: &[u64]) {
        if ids.is_empty() {
            return;
        }
        let force_new = std::mem::take(&mut self.force_new_message);
        if force_new
            && self
                .messages
                .last()
                .is_some_and(|message| !message.chunks.is_empty())
        {
            self.messages.push(TrackedMessage {
                kind,
                id: None,
                chunks: Vec::new(),
                dirty: false,
                sealed: false,
            });
        }
        let mut tail = self.ensure_tail(kind);
        if self.overflows(tail, ids) {
            self.messages.push(TrackedMessage {
                kind,
                id: None,
                chunks: Vec::new(),
                dirty: false,
                sealed: false,
            });
            tail = self.messages.len() - 1;
        }
        let message = &mut self.messages[tail];
        message.chunks.extend_from_slice(ids);
        message.dirty = true;
        message.sealed = false;
    }

    fn insert_new_message(&mut self, index: usize, kind: MessageKind, chunks: Vec<u64>) {
        let dirty = !chunks.is_empty();
        self.messages.insert(
            index,
            TrackedMessage {
                kind,
                id: None,
                chunks,
                dirty,
                sealed: false,
            },
        );
    }

    #[cfg(test)]
    fn append_new_message(&mut self, kind: MessageKind, chunks: Vec<u64>) {
        let index = self.messages.len();
        self.insert_new_message(index, kind, chunks);
    }

    fn add_part(&mut self, part: TurnPart) -> u64 {
        let part_id = self.next_part_id;
        self.next_part_id += 1;
        let kind = part_kind(&part);
        let texts = self.part_chunks(&part);
        let chunk_ids: Vec<u64> = texts
            .into_iter()
            .map(|text| self.alloc_chunk(part_id, text))
            .collect();
        self.parts.push(PartEntry {
            id: part_id,
            part,
            chunks: chunk_ids.clone(),
        });
        self.append_chunks_to_tail(kind, &chunk_ids);
        part_id
    }

    fn replace_part_chunks(&mut self, part_idx: usize, texts: Vec<String>) {
        let part_id = self.parts[part_idx].id;
        let kind = part_kind(&self.parts[part_idx].part);
        let old_ids = self.parts[part_idx].chunks.clone();
        let new_ids: Vec<u64> = texts
            .into_iter()
            .map(|text| self.alloc_chunk(part_id, text))
            .collect();
        self.parts[part_idx].chunks = new_ids.clone();
        if old_ids.is_empty() {
            self.append_chunks_to_tail(kind, &new_ids);
            return;
        }
        let mut first_location = None;
        for (message_index, message) in self.messages.iter().enumerate() {
            if let Some(position) = message.chunks.iter().position(|id| old_ids.contains(id)) {
                first_location = Some((message_index, position));
                break;
            }
        }
        for message in &mut self.messages {
            let before = message.chunks.len();
            message.chunks.retain(|id| !old_ids.contains(id));
            if message.chunks.len() != before {
                message.dirty = true;
                message.sealed = false;
            }
        }
        match first_location {
            Some((message_index, position)) => {
                let message = &mut self.messages[message_index];
                let position = position.min(message.chunks.len());
                message.chunks.splice(position..position, new_ids);
                message.dirty = true;
                message.sealed = false;
            }
            None => self.append_chunks_to_tail(kind, &new_ids),
        }
    }

    fn render_chunks(&self, ids: &[u64]) -> String {
        let mut out = String::new();
        for id in ids {
            let Some(chunk) = self.chunks.get(id) else {
                continue;
            };
            let text = chunk.text.trim();
            if text.is_empty() {
                continue;
            }
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            out.push_str(text);
        }
        out
    }

    fn media_for(&self, markdown: &str) -> Vec<RichMedia> {
        self.media
            .iter()
            .filter(|(id, _)| markdown.contains(&format!("tg://photo?id={id}")))
            .map(|(id, file_id)| RichMedia {
                id: id.clone(),
                file_id: file_id.clone(),
            })
            .collect()
    }

    fn message_has_pending_tools(&self, message: &TrackedMessage) -> bool {
        message.chunks.iter().any(|id| {
            self.chunks
                .get(id)
                .is_some_and(|chunk| self.pending_tools.contains(&chunk.owner))
        })
    }

    fn find_tool_part(&self, tool_id: &str) -> Option<usize> {
        let part_id = *self.tool_parts.get(tool_id)?;
        self.parts.iter().position(|part| part.id == part_id)
    }

    fn update_tool_part(&mut self, tool_id: &str, update: impl FnOnce(&mut TurnPart)) -> bool {
        let Some(index) = self.find_tool_part(tool_id) else {
            return false;
        };
        update(&mut self.parts[index].part);
        let part = self.parts[index].part.clone();
        let texts = self.part_chunks(&part);
        self.replace_part_chunks(index, texts);
        true
    }

    fn add_thinking(&mut self, text: &str) {
        if text.trim().is_empty() {
            return;
        }
        self.add_part(TurnPart::Thinking(text.to_string()));
    }

    fn tool_start(&mut self, id: &str, name: &str, summary: Option<String>) {
        if let Some(&part_id) = self.tool_parts.get(id) {
            if let Some(index) = self.parts.iter().position(|part| part.id == part_id)
                && let TurnPart::Tool { call, .. } = &mut self.parts[index].part
            {
                if summary.is_some() {
                    call.summary = summary;
                }
                let part = self.parts[index].part.clone();
                let texts = self.part_chunks(&part);
                self.replace_part_chunks(index, texts);
            }
            self.pending_tools.insert(part_id);
            return;
        }
        let part = TurnPart::Tool {
            call: ToolCall::new(id.to_string(), name.to_string(), summary),
            tail: Vec::new(),
        };
        let part_id = self.add_part(part);
        self.tool_parts.insert(id.to_string(), part_id);
        self.pending_tools.insert(part_id);
    }

    fn tool_output(&mut self, id: &str, output: &str) {
        self.update_tool_part(id, |part| {
            if let TurnPart::Tool { tail, .. } = part {
                progress::push_tail(tail, output);
            }
        });
    }

    fn tool_end(&mut self, id: &str, is_error: Option<bool>, duration_ms: Option<u64>) {
        let Some(part_id) = self.tool_parts.get(id).copied() else {
            return;
        };
        self.update_tool_part(id, |part| {
            if let TurnPart::Tool { call, .. } = part {
                call.is_error = is_error;
                call.duration_ms = duration_ms;
            }
        });
        if is_error.is_some() {
            self.pending_tools.remove(&part_id);
        }
    }

    fn add_text(&mut self, text: &str) {
        if text.trim().is_empty() {
            return;
        }
        self.text_seen = true;
        self.add_part(TurnPart::Text(text.to_string()));
    }

    fn add_error(&mut self, message: &str) {
        if message.trim().is_empty() {
            return;
        }
        self.add_part(TurnPart::Error(message.to_string()));
        self.no_more_content = true;
    }

    fn add_photo(&mut self, id: &str, file_id: &str) {
        self.media.insert(id.to_string(), file_id.to_string());
        self.add_part(TurnPart::Photo { id: id.to_string() });
    }

    fn spill_suffix(&mut self, index: usize, suffix: Vec<u64>) {
        let kind = self.messages[index].kind;
        if index + 1 < self.messages.len()
            && !self.messages[index + 1].sealed
            && self.messages[index + 1].kind == kind
        {
            let next = &mut self.messages[index + 1];
            let mut combined = suffix;
            combined.extend(next.chunks.iter().copied());
            next.chunks = combined;
            next.dirty = true;
            next.sealed = false;
        } else {
            self.insert_new_message(index + 1, kind, suffix);
        }
    }

    fn has_dirty(&self) -> bool {
        self.messages
            .iter()
            .any(|message| message.dirty && !message.sealed)
    }

    fn tail_unsent(&self) -> bool {
        self.messages
            .last()
            .is_some_and(|message| message.id.is_none() && !message.chunks.is_empty())
    }
}

/// Prints one turn's updates as rich Telegram messages.
///
/// The printer owns all Telegram I/O for the turn: it buffers updates while
/// throttled, drains them in one batch after the deadline, retries 429
/// indefinitely, and packs whole blocks into messages, splitting overflowing
/// messages only between blocks. It tracks earlier messages while they contain
/// unfinished tools.
pub(crate) struct TurnPrinter {
    bot: Client,
    chat: ChatId,
    thread: Option<ThreadId>,
    state: TurnState,
    blocked_until: Option<Instant>,
    next_edit: Option<Instant>,
    force: bool,
    finish_requested: bool,
}

impl TurnPrinter {
    pub(crate) fn new(
        bot: Client,
        chat: ChatId,
        thread: Option<ThreadId>,
        verbosity: ToolVerbosity,
    ) -> Self {
        Self {
            bot,
            chat,
            thread,
            state: TurnState::new(verbosity),
            blocked_until: None,
            next_edit: None,
            force: false,
            finish_requested: false,
        }
    }

    fn apply(&mut self, update: TurnUpdate) {
        match update {
            TurnUpdate::Thinking(text) => {
                if !self.state.no_more_content {
                    self.state.add_thinking(&text);
                }
            }
            TurnUpdate::ToolStart { id, name, summary } => {
                if !self.state.no_more_content {
                    self.state.tool_start(&id, &name, summary);
                }
            }
            TurnUpdate::ToolOutput { id, output } => {
                if !self.state.no_more_content {
                    self.state.tool_output(&id, &output);
                }
            }
            TurnUpdate::ToolEnd {
                id,
                is_error,
                duration_ms,
            } => {
                if !self.state.no_more_content {
                    self.state.tool_end(&id, is_error, duration_ms);
                }
            }
            TurnUpdate::Text(text) => {
                if !self.state.no_more_content {
                    self.state.add_text(&text);
                }
            }
            TurnUpdate::Error(message) => {
                if !self.state.no_more_content {
                    self.state.add_error(&message);
                }
                self.force = true;
            }
            TurnUpdate::Photo { id, file_id } => {
                if !self.state.no_more_content {
                    self.state.add_photo(&id, &file_id);
                }
            }
            TurnUpdate::Finish { fallback_text } => {
                if !self.state.no_more_content
                    && !self.state.text_seen
                    && !fallback_text.trim().is_empty()
                {
                    self.state.add_text(&fallback_text);
                }
                self.finish_requested = true;
                self.force = true;
            }
            TurnUpdate::Steer => self.state.start_new_message(),
        }
    }

    fn should_flush(&self) -> bool {
        if !self.state.has_dirty() {
            return false;
        }
        let now = Instant::now();
        if self.blocked_until.is_some_and(|deadline| now < deadline) {
            return false;
        }
        if self.force || self.state.tail_unsent() {
            return true;
        }
        self.next_edit.is_none_or(|deadline| now >= deadline)
    }

    fn next_wakeup(&self) -> Option<Instant> {
        if !self.state.has_dirty() {
            return None;
        }
        let now = Instant::now();
        let blocked = self.blocked_until.unwrap_or(now);
        let throttle = if self.force || self.state.tail_unsent() {
            now
        } else {
            self.next_edit.unwrap_or(now)
        };
        Some(blocked.max(throttle))
    }

    async fn flush_batch(&mut self) -> Result<()> {
        while let Some(index) = self
            .state
            .messages
            .iter()
            .position(|message| message.dirty && !message.sealed)
        {
            self.sync_message(index).await?;
        }
        self.seal_finished_messages();
        self.next_edit = Some(Instant::now() + RICH_EDIT_INTERVAL);
        Ok(())
    }

    fn seal_finished_messages(&mut self) {
        let last = self.state.messages.len().saturating_sub(1);
        for index in 0..self.state.messages.len() {
            if index == last {
                continue;
            }
            let message = &self.state.messages[index];
            if message.id.is_some()
                && !message.dirty
                && !self.state.message_has_pending_tools(message)
            {
                self.state.messages[index].sealed = true;
            }
        }
    }

    async fn sync_message(&mut self, index: usize) -> Result<()> {
        let Some(message) = self.state.messages.get(index) else {
            return Ok(());
        };
        if message.sealed {
            self.state.messages[index].dirty = false;
            return Ok(());
        }
        let chunks = message.chunks.clone();
        if chunks.is_empty() {
            self.state.messages[index].dirty = false;
            self.state.messages[index].sealed = true;
            return Ok(());
        }
        let markdown = self.state.render_chunks(&chunks);
        if markdown.trim().is_empty() {
            self.state.messages[index].dirty = false;
            return Ok(());
        }
        let media = self.state.media_for(&markdown);
        if let Some(id) = self.state.messages[index].id {
            match transport::edit_rich(&self.bot, self.chat, id, &markdown, &media).await {
                Ok(()) => {
                    self.state.messages[index].dirty = false;
                    Ok(())
                }
                Err(error) if transport::is_message_too_long(&error) => {
                    self.handle_existing_too_long(index, chunks).await
                }
                Err(error) => Err(error),
            }
        } else {
            match transport::send_rich(&self.bot, self.chat, self.thread, &markdown, &media).await {
                Ok(message) => {
                    self.state.messages[index].id = Some(message.id);
                    self.state.messages[index].dirty = false;
                    Ok(())
                }
                Err(error) if transport::is_message_too_long(&error) => {
                    self.handle_new_too_long(index, chunks, error).await
                }
                Err(error) => Err(error),
            }
        }
    }

    async fn edit_prefix(&self, id: MessageId, chunks: &[u64], count: usize) -> Result<()> {
        let markdown = self.state.render_chunks(&chunks[..count]);
        let media = self.state.media_for(&markdown);
        transport::edit_rich(&self.bot, self.chat, id, &markdown, &media).await
    }

    async fn binary_search_prefix(&self, id: MessageId, chunks: &[u64]) -> Result<usize> {
        let mut best = 1usize;
        if chunks.len() <= 2 {
            return Ok(best);
        }
        let mut low = 2usize;
        let mut high = chunks.len() - 1;
        while low <= high {
            let mid = (low + high) / 2;
            match self.edit_prefix(id, chunks, mid).await {
                Ok(()) => {
                    best = mid;
                    low = mid + 1;
                }
                Err(error) if transport::is_message_too_long(&error) => {
                    high = mid - 1;
                }
                Err(error) => return Err(error),
            }
        }
        Ok(best)
    }

    async fn handle_new_too_long(
        &mut self,
        index: usize,
        chunks: Vec<u64>,
        original_error: stacked_errors::Error,
    ) -> Result<()> {
        if chunks.len() <= 1 {
            return Err(original_error.add_err("rich message block does not fit a new message"));
        }
        let first_markdown = self.state.render_chunks(&chunks[..1]);
        let first_media = self.state.media_for(&first_markdown);
        let message = match transport::send_rich(
            &self.bot,
            self.chat,
            self.thread,
            &first_markdown,
            &first_media,
        )
        .await
        {
            Ok(message) => message,
            Err(error) if transport::is_message_too_long(&error) => {
                return Err(error.add_err("rich message block does not fit a new message"));
            }
            Err(error) => return Err(error),
        };
        self.state.messages[index].id = Some(message.id);
        let best = self.binary_search_prefix(message.id, &chunks).await?;
        self.state.messages[index].chunks = chunks[..best].to_vec();
        self.state.messages[index].dirty = false;
        let suffix = chunks[best..].to_vec();
        if !suffix.is_empty() {
            let kind = self.state.messages[index].kind;
            self.state.insert_new_message(index + 1, kind, suffix);
        }
        Ok(())
    }

    async fn handle_existing_too_long(&mut self, index: usize, chunks: Vec<u64>) -> Result<()> {
        let Some(id) = self.state.messages[index].id else {
            return Ok(());
        };
        match self.edit_prefix(id, &chunks, 1).await {
            Ok(()) => {}
            Err(error) if transport::is_message_too_long(&error) => {
                // Not even one chunk fits the old message: post its whole
                // content as a new message instead.
                let kind = self.state.messages[index].kind;
                self.state.messages[index].chunks.clear();
                self.state.messages[index].dirty = false;
                self.state.messages[index].sealed = true;
                self.state.insert_new_message(index + 1, kind, chunks);
                return Ok(());
            }
            Err(error) => return Err(error),
        }
        let best = self.binary_search_prefix(id, &chunks).await?;
        self.state.messages[index].chunks = chunks[..best].to_vec();
        self.state.messages[index].dirty = false;
        let suffix = chunks[best..].to_vec();
        if !suffix.is_empty() {
            self.state.spill_suffix(index, suffix);
        }
        Ok(())
    }

    /// Run the printer until the turn is finished and fully delivered.
    pub(crate) async fn run(mut self, rx: mpsc::Receiver<TurnUpdate>) -> Result<()> {
        loop {
            while let Ok(update) = rx.try_recv() {
                self.apply(update);
            }
            if self.finish_requested && !self.state.has_dirty() {
                return Ok(());
            }
            if self.should_flush() {
                match self.flush_batch().await {
                    Ok(()) => {
                        self.force = false;
                    }
                    Err(error) => match transport::retry_after(error) {
                        Ok(seconds) => {
                            let delay = Duration::from_secs(seconds.max(1));
                            self.blocked_until = Some(Instant::now() + delay);
                            warn!(
                                "telegram rate limit: retrying turn update in {}s",
                                delay.as_secs()
                            );
                        }
                        Err(error) => return Err(error),
                    },
                }
                continue;
            }
            let received = match self.next_wakeup() {
                Some(deadline) => {
                    smol::future::or(async { Some(rx.recv().await) }, async {
                        smol::Timer::at(deadline).await;
                        None
                    })
                    .await
                }
                None => Some(rx.recv().await),
            };
            match received {
                Some(Ok(update)) => self.apply(update),
                Some(Err(_)) => {
                    self.finish_requested = true;
                    self.force = true;
                }
                None => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(summary: &str) -> TurnPart {
        TurnPart::Tool {
            call: ToolCall::new(
                "c1".to_string(),
                "bash".to_string(),
                Some(summary.to_string()),
            ),
            tail: Vec::new(),
        }
    }

    #[test]
    fn model_html_block_tags_cannot_break_details_wrappers() {
        let parts = vec![
            TurnPart::Thinking("literal <details><summary> and </details>".to_string()),
            tool("printf '</details>' && printf '<details>'"),
            TurnPart::Text("answer <details> <tg-collage> and </details>".to_string()),
            TurnPart::Error("error <details>".to_string()),
        ];
        let rendered = render_parts(&parts, ToolVerbosity::Summary);
        assert_eq!(rendered.matches("<details>").count(), 2);
        assert_eq!(rendered.matches("</details>").count(), 2);
        assert!(rendered.contains("<\u{200b}details><\u{200b}summary>"));
        assert!(rendered.contains("<\u{200b}/details>"));
        assert!(rendered.contains("<\u{200b}tg-collage>"));
    }

    #[test]
    fn inline_html_tags_stay_markdown() {
        let rendered = render_parts(
            &[TurnPart::Text(
                "keep <b>bold</b> and <https://t.me>".to_string(),
            )],
            ToolVerbosity::Summary,
        );
        assert_eq!(rendered, "keep <b>bold</b> and <https://t.me>");
    }

    #[test]
    fn parts_render_as_one_markdown_document() {
        let parts = vec![
            TurnPart::Thinking("plan".to_string()),
            tool("cargo test"),
            TurnPart::Text("**answer**".to_string()),
        ];
        let rendered = render_parts(&parts, ToolVerbosity::Summary);
        assert!(rendered.contains("<details><summary>💭 Thinking</summary>"));
        assert!(rendered.contains("<details><summary>🔧 bash</summary>"));
        assert!(rendered.contains("```\ncargo test\n```"));
        assert!(rendered.ends_with("**answer**"));
    }

    #[test]
    fn whole_blocks_are_packed_into_messages() {
        let first = "a".repeat(20_000);
        let second = "b".repeat(20_000);
        let third = "c".repeat(1_000);
        let mut state = TurnState::new(ToolVerbosity::Summary);
        state.add_thinking(&first);
        state.add_thinking(&second);
        state.add_thinking(&third);

        assert_eq!(state.messages.len(), 2);
        assert_eq!(state.messages[0].chunks.len(), 1);
        assert_eq!(state.messages[1].chunks.len(), 2);
        let first_message = state.render_chunks(&state.messages[0].chunks);
        assert!(first_message.starts_with("<details><summary>💭 Thinking</summary>"));
        assert!(first_message.contains(&first));
        assert!(first_message.ends_with("</details>"));
        let second_message = state.render_chunks(&state.messages[1].chunks);
        assert!(second_message.contains(&second));
        assert!(second_message.contains(&third));
        assert_eq!(second_message.matches("<details>").count(), 2);
        assert_eq!(second_message.matches("</details>").count(), 2);
    }

    #[test]
    fn many_blocks_are_never_dropped_across_messages() {
        let mut state = TurnState::new(ToolVerbosity::Summary);
        for index in 0..20 {
            state.add_thinking(&format!("block-{index}-{}", "x".repeat(5_000)));
        }
        assert!(state.messages.len() > 1);
        let mut rendered = String::new();
        for message in &state.messages {
            let markdown = state.render_chunks(&message.chunks);
            assert_eq!(
                markdown.matches("<details>").count(),
                markdown.matches("</details>").count()
            );
            rendered.push_str(&markdown);
        }
        for index in 0..20 {
            let marker = format!("block-{index}-");
            assert_eq!(rendered.matches(&marker).count(), 1, "marker {marker}");
        }
    }

    #[test]
    fn steering_starts_a_new_message_for_the_next_block() {
        let mut state = TurnState::new(ToolVerbosity::Summary);
        state.add_thinking("before steer");
        state.start_new_message();
        state.add_thinking("after steer");

        assert_eq!(state.messages.len(), 2);
        assert_eq!(
            state.render_chunks(&state.messages[0].chunks),
            "<details><summary>💭 Thinking</summary>\n\nbefore steer\n\n</details>"
        );
        assert_eq!(
            state.render_chunks(&state.messages[1].chunks),
            "<details><summary>💭 Thinking</summary>\n\nafter steer\n\n</details>"
        );
    }

    #[test]
    fn steering_between_answers_starts_a_new_answer_message() {
        let mut state = TurnState::new(ToolVerbosity::Summary);
        state.add_text("first");
        state.start_new_message();
        state.add_text("second");

        assert_eq!(state.messages.len(), 2);
        assert_eq!(state.messages[0].kind, MessageKind::Answer);
        assert_eq!(state.messages[1].kind, MessageKind::Answer);
        assert_eq!(state.render_chunks(&state.messages[0].chunks), "first");
        assert_eq!(state.render_chunks(&state.messages[1].chunks), "second");
    }

    #[test]
    fn steering_before_any_block_does_not_create_an_empty_message() {
        let mut state = TurnState::new(ToolVerbosity::Summary);
        state.start_new_message();
        state.add_thinking("first block");

        assert_eq!(state.messages.len(), 1);
        assert_eq!(state.messages[0].chunks.len(), 1);
    }

    #[test]
    fn steering_boundary_keeps_a_dirty_previous_message() {
        let mut state = TurnState::new(ToolVerbosity::Summary);
        state.add_thinking("before steer");
        state.start_new_message();
        state.add_thinking("after steer");

        assert!(state.messages[0].dirty);
        assert!(state.messages[1].dirty);
        assert!(state.has_dirty());
    }

    #[test]
    fn an_oversized_block_stays_whole_in_its_own_message() {
        let mut state = TurnState::new(ToolVerbosity::Summary);
        let text = "word ".repeat(20_000);
        state.add_text(&text);
        assert_eq!(state.messages.len(), 1);
        assert_eq!(state.messages[0].chunks.len(), 1);
        let markdown = state.render_chunks(&state.messages[0].chunks);
        assert_eq!(markdown, text.trim());
        assert!(markdown.chars().count() > RICH_CHAR_LIMIT);
    }

    #[test]
    fn block_limit_packs_whole_blocks_into_messages() {
        let block = (0..300)
            .map(|index| format!("paragraph {index}"))
            .collect::<Vec<_>>()
            .join("\n\n");
        let mut state = TurnState::new(ToolVerbosity::Summary);
        state.add_thinking(&block);
        state.add_thinking(&block);
        assert_eq!(state.messages.len(), 2);
        for message in &state.messages {
            assert_eq!(message.chunks.len(), 1);
            let markdown = state.render_chunks(&message.chunks);
            assert!(markdown.starts_with("<details><summary>💭 Thinking</summary>"));
            assert!(markdown.ends_with("</details>"));
        }
    }

    #[test]
    fn table_rows_count_as_blocks() {
        let markdown = "| a | b |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |";
        assert_eq!(count_blocks(markdown), 3);
    }

    #[test]
    fn tool_chunks_are_collapsible_details() {
        let mut state = TurnState::new(ToolVerbosity::Summary);
        state.tool_start("c1", "bash", Some("ls".to_string()));
        let markdown = state.render_chunks(&state.messages[0].chunks);
        assert!(markdown.contains("<details>"));
        assert!(markdown.contains("<summary>🔧 bash</summary>"));
        assert!(markdown.contains("```\nls\n```"));
        state.tool_end("c1", Some(false), Some(1200));
        let markdown = state.render_chunks(&state.messages[0].chunks);
        assert!(markdown.contains("<summary>✅ bash · 1.2s</summary>"));
        assert!(!state.message_has_pending_tools(&state.messages[0]));
    }

    #[test]
    fn unfinished_tool_keeps_its_old_message_dirty_until_done() {
        let mut state = TurnState::new(ToolVerbosity::Summary);
        state.tool_start("c1", "bash", Some("ls".to_string()));
        let old_chunks = state.messages[0].chunks.clone();
        state.append_new_message(MessageKind::Answer, Vec::new());
        state.add_text("answer");
        assert_eq!(state.messages.len(), 2);
        assert!(state.message_has_pending_tools(&state.messages[0]));

        state.tool_output("c1", "line one");
        assert_ne!(state.messages[0].chunks, old_chunks);
        assert!(state.messages[0].dirty);
        assert!(state.message_has_pending_tools(&state.messages[0]));
        assert!(state.messages[1].dirty);

        state.tool_end("c1", Some(true), Some(250));
        assert!(!state.message_has_pending_tools(&state.messages[0]));
        let markdown = state.render_chunks(&state.messages[0].chunks);
        assert!(markdown.contains("❌ bash"));
    }

    async fn read_raw_request(stream: &mut smol::net::TcpStream) -> String {
        use smol::io::AsyncReadExt;
        let mut buffer = [0; 4096];
        let mut request = Vec::new();
        let header_end = loop {
            let read = stream.read(&mut buffer).await.expect("read request");
            assert!(read > 0, "connection closed before headers");
            request.extend_from_slice(&buffer[..read]);
            if let Some(position) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                break position + 4;
            }
        };
        let headers = String::from_utf8_lossy(&request[..header_end]).into_owned();
        let content_length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().expect("content length"))
            })
            .unwrap_or(0);
        while request.len() < header_end + content_length {
            let read = stream.read(&mut buffer).await.expect("read request body");
            assert!(read > 0, "connection closed before request body");
            request.extend_from_slice(&buffer[..read]);
        }
        String::from_utf8_lossy(&request).into_owned()
    }

    async fn write_json_response(stream: &mut smol::net::TcpStream, body: &str) {
        use smol::io::AsyncWriteExt;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream
            .write_all(response.as_bytes())
            .await
            .expect("write response");
    }

    #[test]
    fn printer_binary_searches_whole_blocks_on_size_error() {
        use std::sync::{Arc, Mutex};
        smol::block_on(async_compat::Compat::new(async {
            let listener = smol::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("listener");
            let address = listener.local_addr().expect("address");
            let seen = Arc::new(Mutex::new(Vec::new()));
            let seen_server = seen.clone();
            let server = smol::spawn(async move {
                let mut next_id = 10;
                loop {
                    let (mut stream, _) = listener.accept().await.expect("connection");
                    let request = read_raw_request(&mut stream).await;
                    let send = request.contains("sendRichMessage");
                    let edit = request.contains("editMessageText");
                    seen_server
                        .lock()
                        .unwrap()
                        .push((send, edit, request.len()));
                    let body = if request.matches("Thinking").count() > 1 {
                        r#"{"ok":false,"description":"Bad Request: MESSAGE_TOO_LONG","error_code":400}"#.to_string()
                    } else if send {
                        let body = format!(
                            r#"{{"ok":true,"result":{{"message_id":{next_id},"date":0,"chat":{{"type":"group","id":1,"title":"Test"}}}}}}"#
                        );
                        next_id += 1;
                        body
                    } else if edit {
                        r#"{"ok":true,"result":true}"#.to_string()
                    } else {
                        r#"{"ok":false,"description":"unexpected method","error_code":400}"#
                            .to_string()
                    };
                    write_json_response(&mut stream, &body).await;
                }
            });

            let http = reqwest::Client::builder()
                .no_proxy()
                .timeout(std::time::Duration::from_secs(1))
                .build()
                .expect("HTTP client");
            let bot = transport::client(http, "token").with_host(format!("http://{address}"));
            let printer = TurnPrinter::new(bot, 1, None, ToolVerbosity::Summary);
            let (tx, rx) = mpsc::unbounded();
            let block = "a".repeat(500);
            for _ in 0..3 {
                let _ = tx.try_send(TurnUpdate::Thinking(block.clone()));
            }
            let _ = tx.try_send(TurnUpdate::Finish {
                fallback_text: String::new(),
            });
            drop(tx);
            printer.run(rx).await.expect("printer");

            let requests = seen.lock().unwrap().clone();
            assert!(requests.iter().any(|(send, _, _)| *send));
            assert!(requests.iter().any(|(_, edit, _)| *edit));
            assert!(
                requests.len() >= 3,
                "expected multiple rich messages: {requests:?}"
            );
            server.cancel().await;
        }));
    }

    #[test]
    fn printer_propagates_unhandled_error_with_stack() {
        smol::block_on(async_compat::Compat::new(async {
            let listener = smol::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("listener");
            let address = listener.local_addr().expect("address");
            let server = smol::spawn(async move {
                let (mut stream, _) = listener.accept().await.expect("connection");
                let request = read_raw_request(&mut stream).await;
                assert!(request.contains("sendRichMessage"), "{request}");
                write_json_response(
                    &mut stream,
                    r#"{"ok":false,"description":"Bad Request: RICH_MESSAGE_CONTENT_REQUIRED","error_code":400}"#,
                )
                .await;
            });

            let http = reqwest::Client::builder()
                .no_proxy()
                .timeout(std::time::Duration::from_secs(1))
                .build()
                .expect("HTTP client");
            let bot = transport::client(http, "token").with_host(format!("http://{address}"));
            let printer = TurnPrinter::new(bot, 1, None, ToolVerbosity::Summary);
            let (tx, rx) = mpsc::unbounded();
            let _ = tx.try_send(TurnUpdate::Thinking("hi".to_string()));
            let _ = tx.try_send(TurnUpdate::Finish {
                fallback_text: String::new(),
            });
            drop(tx);
            let error = printer
                .run(rx)
                .await
                .expect_err("fatal rejection must propagate");
            let text = error.to_string();
            assert!(text.contains("RICH_MESSAGE_CONTENT_REQUIRED"), "{text}");
            assert!(text.contains("src/bot/transport.rs"), "{text}");
            server.await;
        }));
    }

    #[test]
    fn answers_are_sent_in_their_own_rich_messages() {
        let mut state = TurnState::new(ToolVerbosity::Summary);
        state.add_thinking("plan");
        state.tool_start("c1", "bash", Some("ls".to_string()));
        state.tool_end("c1", Some(false), Some(10));
        state.add_text("the answer");

        assert_eq!(state.messages.len(), 2);
        assert_eq!(state.messages[0].kind, MessageKind::Activity);
        assert_eq!(state.messages[1].kind, MessageKind::Answer);
        let activity = state.render_chunks(&state.messages[0].chunks);
        let answer = state.render_chunks(&state.messages[1].chunks);
        assert!(activity.contains("<details>"));
        assert_eq!(answer, "the answer");
        assert!(!answer.contains("bash"));
    }

    #[test]
    fn answer_after_more_activity_gets_a_new_message() {
        let mut state = TurnState::new(ToolVerbosity::Summary);
        state.add_text("first");
        state.add_thinking("hmm");
        state.add_text("second");

        let kinds: Vec<MessageKind> = state.messages.iter().map(|m| m.kind).collect();
        assert_eq!(
            kinds,
            vec![
                MessageKind::Answer,
                MessageKind::Activity,
                MessageKind::Answer
            ]
        );
        assert_eq!(state.render_chunks(&state.messages[0].chunks), "first");
        assert_eq!(state.render_chunks(&state.messages[2].chunks), "second");
    }

    #[test]
    fn spilled_activity_stays_before_the_answer_message() {
        let mut state = TurnState::new(ToolVerbosity::Summary);
        state.add_thinking("plan");
        state.add_text("answer");
        let owner = state.parts[0].id;
        let chunk = state.alloc_chunk(owner, "more".to_string());
        state.spill_suffix(0, vec![chunk]);

        let kinds: Vec<MessageKind> = state.messages.iter().map(|m| m.kind).collect();
        assert_eq!(
            kinds,
            vec![
                MessageKind::Activity,
                MessageKind::Activity,
                MessageKind::Answer
            ]
        );
    }

    #[test]
    fn errors_are_not_mixed_with_answers() {
        let mut state = TurnState::new(ToolVerbosity::Summary);
        state.add_thinking("plan");
        state.add_text("partial answer");
        state.add_error("boom");

        let kinds: Vec<MessageKind> = state.messages.iter().map(|m| m.kind).collect();
        assert_eq!(
            kinds,
            vec![
                MessageKind::Activity,
                MessageKind::Answer,
                MessageKind::Error
            ]
        );
        assert_eq!(state.render_chunks(&state.messages[2].chunks), "❌ boom");
    }

    #[test]
    fn a_long_part_is_one_atomic_block() {
        let mut state = TurnState::new(ToolVerbosity::Summary);
        let text = "word ".repeat(20_000);
        state.add_text(&text);
        assert_eq!(state.messages[0].chunks.len(), 1);
        assert_eq!(state.render_chunks(&state.messages[0].chunks), text.trim());
        assert!(text.chars().count() > RICH_CHAR_LIMIT);
    }
}
