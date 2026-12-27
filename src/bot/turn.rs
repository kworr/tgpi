//! One rich-message transcript per prompt turn.
//!
//! Thinking, tool calls, answer text, errors and photos accumulate in a single
//! open Telegram rich message. When the rendered Markdown no longer fits the
//! rich message limits, the open message is closed and a new one starts. The
//! final answer, an abort or an error closes the active message.

use std::time::{Duration, Instant};

use log::warn;
use tgbot::api::Client;

use crate::bot::progress::{self, ToolCall};
use crate::bot::transport::{self, ChatId, MessageId, RichMedia, ThreadId};
use crate::config::ToolVerbosity;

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
    Tool {
        id: String,
        call: ToolCall,
        tail: Vec<String>,
    },
    Text(String),
    Error(String),
    Photo {
        id: String,
    },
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
    let mut out = format!("{icon} **{}**", call.name);
    if let Some(duration_ms) = call.duration_ms {
        out.push_str(&format!(" · {:.1}s", duration_ms as f64 / 1000.0));
    }
    if let Some(summary) = call
        .summary
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        out.push_str("\n\n");
        out.push_str(&fence(summary));
    }
    if !tail.is_empty() && (verbosity == ToolVerbosity::All || call.is_error == Some(true)) {
        out.push_str("\n\n");
        out.push_str(&fence(&tail.join("\n")));
    }
    out
}

fn render_part(part: &TurnPart, verbosity: ToolVerbosity) -> String {
    match part {
        TurnPart::Thinking(text) => {
            let text = text.trim();
            if text.is_empty() {
                String::new()
            } else {
                format!("<details>\n<summary>💭 Thinking</summary>\n\n{text}\n\n</details>")
            }
        }
        TurnPart::Tool { call, tail, .. } => render_tool(call, tail, verbosity),
        TurnPart::Text(text) => text.trim_matches('\n').to_string(),
        TurnPart::Error(message) => format!("❌ {}", message.trim()),
        TurnPart::Photo { id } => format!("![](tg://photo?id={id})"),
    }
}

/// Render turn parts into one rich Markdown document.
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

fn join_base(base: &str, rendered: &str) -> String {
    match (base.trim().is_empty(), rendered.trim().is_empty()) {
        (true, true) => String::new(),
        (true, false) => rendered.to_string(),
        (false, true) => base.to_string(),
        (false, false) => format!("{}\n\n{rendered}", base.trim_end()),
    }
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

fn render_unit(unit: &Unit) -> String {
    match &unit.kind {
        UnitKind::Paragraph(lines) | UnitKind::ListItem(lines) | UnitKind::Quote(lines) => {
            lines.join("\n")
        }
        UnitKind::Fence { open, body, close } => {
            let mut out = String::new();
            out.push_str(open);
            out.push('\n');
            if !body.is_empty() {
                out.push_str(&body.join("\n"));
                out.push('\n');
            }
            out.push_str(close);
            out
        }
        UnitKind::Table { head, rows } => {
            let mut lines = head.clone();
            lines.extend(rows.iter().cloned());
            lines.join("\n")
        }
        UnitKind::Details { open, body, close } => {
            let inner = render_units(body);
            if inner.is_empty() {
                format!("{open}\n{close}")
            } else {
                format!("{open}\n{inner}\n{close}")
            }
        }
    }
}

fn unit_blocks(unit: &Unit) -> usize {
    match &unit.kind {
        UnitKind::Paragraph(_) | UnitKind::ListItem(_) | UnitKind::Quote(_) => 1,
        UnitKind::Fence { .. } => 1,
        UnitKind::Table { rows, .. } => 1 + rows.len(),
        UnitKind::Details { body, .. } => 1 + body.iter().map(unit_blocks).sum::<usize>(),
    }
}

fn separator_len(previous: &Unit, next: &Unit) -> usize {
    if matches!(previous.kind, UnitKind::ListItem(_)) && matches!(next.kind, UnitKind::ListItem(_))
    {
        1
    } else {
        2
    }
}

fn render_units(units: &[Unit]) -> String {
    let mut out = String::new();
    for (index, unit) in units.iter().enumerate() {
        if index > 0 {
            out.push_str(if separator_len(&units[index - 1], unit) == 1 {
                "\n"
            } else {
                "\n\n"
            });
        }
        out.push_str(&render_unit(unit));
    }
    out
}

fn hard_split_chars(line: &str, max_chars: usize) -> Vec<String> {
    let max_chars = max_chars.max(1);
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut count = 0;
    for ch in line.chars() {
        if count == max_chars {
            chunks.push(std::mem::take(&mut current));
            count = 0;
        }
        current.push(ch);
        count += 1;
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    if chunks.is_empty() {
        chunks.push(String::new());
    }
    chunks
}

fn split_lines_like(
    lines: &[String],
    char_limit: usize,
    make: impl Fn(Vec<String>) -> UnitKind,
) -> Vec<Unit> {
    let mut pieces = Vec::new();
    for line in lines {
        let chars = line.chars().count();
        if chars > char_limit {
            pieces.extend(hard_split_chars(line, char_limit));
        } else {
            pieces.push(line.clone());
        }
    }
    let mut units = Vec::new();
    let mut current = Vec::new();
    let mut current_chars = 0usize;
    for piece in pieces {
        let chars = piece.chars().count();
        let sep = usize::from(!current.is_empty());
        if !current.is_empty() && current_chars + sep + chars > char_limit {
            units.push(Unit {
                kind: make(std::mem::take(&mut current)),
            });
            current_chars = 0;
        }
        let sep = usize::from(!current.is_empty());
        current_chars += sep + chars;
        current.push(piece);
    }
    if !current.is_empty() {
        units.push(Unit {
            kind: make(current),
        });
    }
    units
}

fn split_unit(unit: &Unit, char_limit: usize, block_limit: usize) -> Vec<Unit> {
    let block_limit = block_limit.max(1);
    let char_limit = char_limit.max(1);
    match &unit.kind {
        UnitKind::Paragraph(lines) => split_lines_like(lines, char_limit, UnitKind::Paragraph),
        UnitKind::ListItem(lines) => split_lines_like(lines, char_limit, UnitKind::ListItem),
        UnitKind::Quote(lines) => split_lines_like(lines, char_limit, UnitKind::Quote),
        UnitKind::Fence { open, body, close } => {
            let overhead = open.chars().count() + close.chars().count() + 2;
            let inner_limit = char_limit.saturating_sub(overhead).max(1);
            let mut pieces = Vec::new();
            for line in body {
                if line.chars().count() > inner_limit {
                    pieces.extend(hard_split_chars(line, inner_limit));
                } else {
                    pieces.push(line.clone());
                }
            }
            let mut units = Vec::new();
            let mut current = Vec::new();
            let mut current_chars = 0usize;
            for piece in pieces {
                let chars = piece.chars().count();
                let sep = usize::from(!current.is_empty());
                if !current.is_empty() && current_chars + sep + chars > inner_limit {
                    units.push(Unit {
                        kind: UnitKind::Fence {
                            open: open.clone(),
                            body: std::mem::take(&mut current),
                            close: close.clone(),
                        },
                    });
                    current_chars = 0;
                }
                let sep = usize::from(!current.is_empty());
                current_chars += sep + chars;
                current.push(piece);
            }
            if !current.is_empty() || units.is_empty() {
                units.push(Unit {
                    kind: UnitKind::Fence {
                        open: open.clone(),
                        body: current,
                        close: close.clone(),
                    },
                });
            }
            units
        }
        UnitKind::Table { head, rows } => {
            let head_chars: usize = head.iter().map(|line| line.chars().count()).sum::<usize>()
                + head.len().saturating_sub(1);
            let row_budget = char_limit.saturating_sub(head_chars + 1).max(1);
            let mut pieces = Vec::new();
            for row in rows {
                if row.chars().count() > row_budget {
                    pieces.extend(hard_split_chars(row, row_budget));
                } else {
                    pieces.push(row.clone());
                }
            }
            let row_blocks = block_limit.saturating_sub(1).max(1);
            let mut units = Vec::new();
            let mut current: Vec<String> = Vec::new();
            let mut current_chars = 0usize;
            for piece in pieces {
                let chars = piece.chars().count();
                let sep = usize::from(!current.is_empty());
                if !current.is_empty()
                    && (current_chars + sep + chars > row_budget || current.len() + 1 >= row_blocks)
                {
                    units.push(Unit {
                        kind: UnitKind::Table {
                            head: head.clone(),
                            rows: std::mem::take(&mut current),
                        },
                    });
                    current_chars = 0;
                }
                let sep = usize::from(!current.is_empty());
                current_chars += sep + chars;
                current.push(piece);
            }
            if !current.is_empty() || units.is_empty() {
                units.push(Unit {
                    kind: UnitKind::Table {
                        head: head.clone(),
                        rows: current,
                    },
                });
            }
            units
        }
        UnitKind::Details { open, body, close } => {
            let overhead = open.chars().count() + close.chars().count() + 2;
            let inner_chars = char_limit.saturating_sub(overhead).max(1);
            let inner_blocks = block_limit.saturating_sub(1).max(1);
            let groups = pack_groups(body.clone(), inner_chars, inner_blocks);
            groups
                .into_iter()
                .map(|group| Unit {
                    kind: UnitKind::Details {
                        open: open.clone(),
                        body: group,
                        close: close.clone(),
                    },
                })
                .collect()
        }
    }
}

fn pack_groups(units: Vec<Unit>, char_limit: usize, block_limit: usize) -> Vec<Vec<Unit>> {
    let char_limit = char_limit.max(1);
    let block_limit = block_limit.max(1);
    let mut expanded = Vec::new();
    for unit in units {
        let chars = render_unit(&unit).chars().count();
        let blocks = unit_blocks(&unit);
        if chars > char_limit || blocks > block_limit {
            expanded.extend(split_unit(&unit, char_limit, block_limit));
        } else {
            expanded.push(unit);
        }
    }
    let mut groups: Vec<Vec<Unit>> = Vec::new();
    let mut current: Vec<Unit> = Vec::new();
    let mut current_chars = 0usize;
    let mut current_blocks = 0usize;
    for unit in expanded {
        let chars = render_unit(&unit).chars().count();
        let blocks = unit_blocks(&unit);
        let sep = current
            .last()
            .map_or(0, |previous| separator_len(previous, &unit));
        if !current.is_empty()
            && (current_chars + sep + chars > char_limit || current_blocks + blocks > block_limit)
        {
            groups.push(std::mem::take(&mut current));
            current_chars = 0;
            current_blocks = 0;
        }
        let sep = current
            .last()
            .map_or(0, |previous| separator_len(previous, &unit));
        current_chars += sep + chars;
        current_blocks += blocks;
        current.push(unit);
    }
    if !current.is_empty() {
        groups.push(current);
    }
    groups
}

/// Count top-level rich blocks conservatively (table rows and list items count).
pub(crate) fn count_blocks(markdown: &str) -> usize {
    let lines: Vec<String> = markdown.lines().map(str::to_string).collect();
    parse_units(&lines).iter().map(unit_blocks).sum()
}

fn fits(markdown: &str) -> bool {
    markdown.chars().count() <= RICH_CHAR_LIMIT && count_blocks(markdown) <= RICH_BLOCK_LIMIT
}

/// Split Markdown into chunks that fit the rich message limits.
///
/// Splits only at top-level block boundaries; long code fences reopen the
/// fence in every chunk and long tables repeat the header row.
pub(crate) fn split_markdown(markdown: &str, char_limit: usize, block_limit: usize) -> Vec<String> {
    let lines: Vec<String> = markdown.lines().map(str::to_string).collect();
    let units = parse_units(&lines);
    if units.is_empty() {
        return Vec::new();
    }
    let groups = pack_groups(units, char_limit, block_limit);
    groups
        .into_iter()
        .map(|group| render_units(&group))
        .filter(|chunk| !chunk.trim().is_empty())
        .collect()
}

// ---------------------------------------------------------------------------
// Async turn poster
// ---------------------------------------------------------------------------

struct OpenMessage {
    id: Option<MessageId>,
    base: String,
    parts: Vec<TurnPart>,
    plain: bool,
}

impl OpenMessage {
    fn new() -> Self {
        Self {
            id: None,
            base: String::new(),
            parts: Vec::new(),
            plain: false,
        }
    }
}

/// Owns the open rich message of one prompt turn.
pub(crate) struct TurnPoster {
    bot: Client,
    chat: ChatId,
    thread: Option<ThreadId>,
    verbosity: ToolVerbosity,
    media: Vec<RichMedia>,
    open: OpenMessage,
    last_edit: Option<Instant>,
    dirty: bool,
    posted: bool,
    text_seen: bool,
    closed: bool,
}

impl TurnPoster {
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
            verbosity,
            media: Vec::new(),
            open: OpenMessage::new(),
            last_edit: None,
            dirty: false,
            posted: false,
            text_seen: false,
            closed: false,
        }
    }

    fn render_open(&self) -> String {
        let rendered = render_parts(&self.open.parts, self.verbosity);
        join_base(&self.open.base, &rendered)
    }

    fn media_for(&self, markdown: &str) -> Vec<RichMedia> {
        self.media
            .iter()
            .filter(|media| markdown.contains(&format!("tg://photo?id={}", media.id)))
            .cloned()
            .collect()
    }

    pub(crate) fn has_text(&self) -> bool {
        self.text_seen
    }

    pub(crate) fn add_photo(&mut self, id: &str, file_id: &str) {
        if self.closed {
            return;
        }
        self.media.push(RichMedia {
            id: id.to_string(),
            file_id: file_id.to_string(),
        });
        self.open.parts.push(TurnPart::Photo { id: id.to_string() });
        self.dirty = true;
    }

    async fn send_open(&mut self) {
        let markdown = self.render_open();
        if markdown.trim().is_empty() {
            return;
        }
        let media = self.media_for(&markdown);
        match transport::send_rich(&self.bot, self.chat, self.thread, &markdown, &media).await {
            Ok(sent) => {
                self.open.id = Some(sent.message.id);
                self.open.plain = sent.plain;
                self.posted = true;
                self.dirty = false;
                self.last_edit = Some(Instant::now());
            }
            Err(error) => {
                warn!("failed to send rich turn message: error={error}");
            }
        }
    }

    async fn edit_open(&mut self, force: bool) {
        let Some(id) = self.open.id else {
            return;
        };
        if !self.dirty {
            return;
        }
        if !force
            && self
                .last_edit
                .is_some_and(|time| time.elapsed() < RICH_EDIT_INTERVAL)
        {
            return;
        }
        let markdown = self.render_open();
        let media = self.media_for(&markdown);
        if self.open.plain {
            match transport::edit_plain(&self.bot, self.chat, id, &markdown).await {
                Ok(()) => {
                    self.dirty = false;
                    self.last_edit = Some(Instant::now());
                }
                Err(error) => warn!("failed to edit plain turn message: error={error}"),
            }
            return;
        }
        match transport::edit_rich(&self.bot, self.chat, id, &markdown, &media).await {
            Ok(plain) => {
                self.open.plain = plain;
                self.dirty = false;
                self.last_edit = Some(Instant::now());
            }
            Err(error) => warn!("failed to edit rich turn message: error={error}"),
        }
    }

    async fn close_with(&mut self, markdown: &str) {
        let media = self.media_for(markdown);
        match self.open.id {
            Some(id) => {
                if self.open.plain {
                    if let Err(error) =
                        transport::edit_plain(&self.bot, self.chat, id, markdown).await
                    {
                        warn!("failed to close plain turn message: error={error}");
                    }
                } else if let Err(error) =
                    transport::edit_rich(&self.bot, self.chat, id, markdown, &media).await
                {
                    warn!("failed to close rich turn message: error={error}");
                }
            }
            None => match transport::send_rich(&self.bot, self.chat, self.thread, markdown, &media)
                .await
            {
                Ok(sent) => {
                    self.posted = true;
                    self.open.id = Some(sent.message.id);
                }
                Err(error) => warn!("failed to send closed turn message: error={error}"),
            },
        }
    }

    async fn send_closed_chunk(&mut self, markdown: &str) {
        let media = self.media_for(markdown);
        match transport::send_rich(&self.bot, self.chat, self.thread, markdown, &media).await {
            Ok(sent) => {
                self.posted = true;
                self.open.id = Some(sent.message.id);
            }
            Err(error) => warn!("failed to send turn message chunk: error={error}"),
        }
    }

    async fn sync(&mut self, force: bool) {
        if self.closed {
            return;
        }
        loop {
            let markdown = self.render_open();
            if markdown.trim().is_empty() || fits(&markdown) {
                break;
            }
            let chunks = split_markdown(&markdown, RICH_CHAR_LIMIT, RICH_BLOCK_LIMIT);
            if chunks.len() <= 1 {
                break;
            }
            self.close_with(&chunks[0]).await;
            for chunk in &chunks[1..chunks.len() - 1] {
                self.send_closed_chunk(chunk).await;
            }
            let last = chunks.last().cloned().unwrap_or_default();
            self.open = OpenMessage {
                id: None,
                base: last,
                parts: Vec::new(),
                plain: false,
            };
            self.dirty = true;
            self.last_edit = None;
        }
        if self.open.id.is_none() {
            self.send_open().await;
        } else {
            self.edit_open(force).await;
        }
    }

    /// Append a part and flush when allowed by the edit throttle.
    pub(crate) async fn push_part(&mut self, part: TurnPart, force: bool) {
        if self.closed {
            return;
        }
        self.open.parts.push(part);
        self.dirty = true;
        self.sync(force).await;
    }

    pub(crate) async fn append_thinking(&mut self, text: &str, force: bool) {
        if text.trim().is_empty() {
            return;
        }
        self.push_part(TurnPart::Thinking(text.to_string()), force)
            .await;
    }

    pub(crate) async fn append_text(&mut self, text: &str) {
        if text.trim().is_empty() || self.closed {
            return;
        }
        self.text_seen = true;
        self.push_part(TurnPart::Text(text.to_string()), true).await;
    }

    pub(crate) async fn append_error(&mut self, message: &str) {
        if message.trim().is_empty() {
            return;
        }
        self.push_part(TurnPart::Error(message.to_string()), true)
            .await;
    }

    fn tool_part_mut(&mut self, id: &str) -> Option<(&mut ToolCall, &mut Vec<String>)> {
        for part in &mut self.open.parts {
            if let TurnPart::Tool {
                id: tool_id,
                call,
                tail,
            } = part
                && tool_id == id
            {
                return Some((call, tail));
            }
        }
        None
    }

    pub(crate) async fn tool_start(
        &mut self,
        id: &str,
        name: &str,
        summary: Option<String>,
        force: bool,
    ) {
        if self.closed {
            return;
        }
        if let Some((call, _)) = self.tool_part_mut(id) {
            if summary.is_some() {
                call.summary = summary;
            }
        } else {
            self.open.parts.push(TurnPart::Tool {
                id: id.to_string(),
                call: ToolCall::new(id.to_string(), name.to_string(), summary),
                tail: Vec::new(),
            });
        }
        self.dirty = true;
        self.sync(force).await;
    }

    pub(crate) async fn tool_output(&mut self, id: &str, output: &str) {
        if self.closed {
            return;
        }
        let Some((_, tail)) = self.tool_part_mut(id) else {
            return;
        };
        progress::push_tail(tail, output);
        self.dirty = true;
        self.sync(false).await;
    }

    pub(crate) async fn tool_end(
        &mut self,
        id: &str,
        is_error: Option<bool>,
        duration_ms: Option<u64>,
    ) {
        if self.closed {
            return;
        }
        let Some((call, _)) = self.tool_part_mut(id) else {
            return;
        };
        call.is_error = is_error;
        call.duration_ms = duration_ms;
        self.dirty = true;
        self.sync(true).await;
    }

    /// Flush pending edits; a no-op once the turn is closed.
    pub(crate) async fn flush(&mut self, force: bool) {
        self.sync(force).await;
    }

    /// Close the active message: flush and never edit this turn again.
    pub(crate) async fn close(&mut self) {
        if self.closed {
            return;
        }
        self.sync(true).await;
        self.closed = true;
    }
}

impl Drop for TurnPoster {
    fn drop(&mut self) {
        if self.closed {
            return;
        }
        let markdown = self.render_open();
        if self.open.id.is_none() && markdown.trim().is_empty() {
            return;
        }
        let bot = self.bot.clone();
        let chat = self.chat;
        let thread = self.thread;
        let id = self.open.id;
        let plain = self.open.plain;
        let media = self.media_for(&markdown);
        smol::spawn(async_compat::Compat::new(async move {
            if let Some(id) = id {
                if plain {
                    if let Err(error) = transport::edit_plain(&bot, chat, id, &markdown).await {
                        warn!("failed to close dropped plain turn message: error={error}");
                    }
                } else if let Err(error) =
                    transport::edit_rich(&bot, chat, id, &markdown, &media).await
                {
                    warn!("failed to close dropped rich turn message: error={error}");
                }
            } else if let Err(error) =
                transport::send_rich(&bot, chat, thread, &markdown, &media).await
            {
                warn!("failed to send dropped turn message: error={error}");
            }
        }))
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(summary: &str) -> TurnPart {
        TurnPart::Tool {
            id: "c1".to_string(),
            call: ToolCall::new(
                "c1".to_string(),
                "bash".to_string(),
                Some(summary.to_string()),
            ),
            tail: Vec::new(),
        }
    }

    #[test]
    fn parts_render_as_one_markdown_document() {
        let parts = vec![
            TurnPart::Thinking("plan".to_string()),
            tool("cargo test"),
            TurnPart::Text("**answer**".to_string()),
        ];
        let rendered = render_parts(&parts, ToolVerbosity::Summary);
        assert!(rendered.contains("<details>\n<summary>💭 Thinking</summary>"));
        assert!(rendered.contains("🔧 **bash**"));
        assert!(rendered.contains("```\ncargo test\n```"));
        assert!(rendered.ends_with("**answer**"));
    }

    #[test]
    fn long_fence_reopens_in_every_chunk() {
        let lines: Vec<String> = (0..10).map(|index| format!("line {index}")).collect();
        let markdown = format!("```rust\n{}\n```", lines.join("\n"));
        let chunks = split_markdown(&markdown, 60, 500);
        assert!(chunks.len() > 1);
        for chunk in &chunks {
            assert!(chunk.starts_with("```rust\n"), "chunk: {chunk:?}");
            assert!(chunk.ends_with("\n```"), "chunk: {chunk:?}");
            assert!(chunk.chars().count() <= 60, "chunk too long: {chunk:?}");
        }
    }

    #[test]
    fn long_table_repeats_the_header_in_every_chunk() {
        let rows: Vec<String> = (0..20)
            .map(|index| format!("| row {index} | value {index} |"))
            .collect();
        let markdown = format!("| name | value |\n|:-----|------:|\n{}", rows.join("\n"));
        let chunks = split_markdown(&markdown, 120, 500);
        assert!(chunks.len() > 1);
        for chunk in &chunks {
            let lines: Vec<&str> = chunk.lines().collect();
            assert_eq!(lines[0], "| name | value |");
            assert_eq!(lines[1], "|:-----|------:|");
            assert!(chunk.chars().count() <= 120);
        }
    }

    #[test]
    fn block_limit_splits_between_list_items() {
        let markdown = (0..20)
            .map(|index| format!("- item {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let chunks = split_markdown(&markdown, 10_000, 5);
        assert!(chunks.len() >= 4);
        for chunk in &chunks {
            assert!(count_blocks(chunk) <= 5);
            assert!(chunk.starts_with("- item "));
        }
    }

    #[test]
    fn long_paragraph_is_hard_split_by_characters() {
        let markdown = "a".repeat(25);
        let chunks = split_markdown(&markdown, 10, 500);
        assert_eq!(chunks, vec!["aaaaaaaaaa", "aaaaaaaaaa", "aaaaa"]);
    }

    #[test]
    fn details_wrapper_is_reopened_when_split() {
        let markdown = format!(
            "<details>\n<summary>💭 Thinking</summary>\n\n{}\n\n</details>",
            (0..6)
                .map(|index| format!("paragraph {index}"))
                .collect::<Vec<_>>()
                .join("\n\n")
        );
        let chunks = split_markdown(&markdown, 120, 500);
        assert!(chunks.len() > 1);
        for chunk in &chunks {
            assert!(chunk.starts_with("<details>"), "chunk: {chunk:?}");
            assert!(chunk.ends_with("</details>"), "chunk: {chunk:?}");
            assert!(chunk.chars().count() <= 120, "chunk: {chunk:?}");
        }
    }

    #[test]
    fn table_rows_count_as_blocks() {
        let markdown = "| a | b |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |";
        assert_eq!(count_blocks(markdown), 3);
    }
}
