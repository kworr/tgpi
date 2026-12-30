//! Auto-naming a session after its first prompt.
//!
//! pi names a new session after its first prompt only in ACP mode; in `--mode json`, which
//! tgpi drives, nothing does, so a fresh chat keeps an untitled forum topic. This module
//! appends the same `session_info` entry pi writes for `/name`, holding the first user
//! prompt cut to a readable length.
//!
//! A session that already has any `session_info` entry is left alone: that covers a name the
//! user chose (in the TUI or over RPC) and a name cleared on purpose, which is not restored.

use std::io::Write;
use std::path::Path;

use log::{info, warn};
use serde_json::Value;
use stacked_errors::StackableErr;

use crate::error::Result;
use crate::pi::session_file::{iso_timestamp, last_entry_id};

/// Longest name derived from a prompt. The topic title keeps pi's own 128-character limit.
const TITLE_LIMIT: usize = 60;

/// Name a session that has none yet after its first prompt, and return the new name.
///
/// Blocking: reads and appends to the session file. Call it from `smol::unblock`.
/// Failures are logged and leave the session unnamed; they never fail the turn.
pub fn auto_title(path: &Path) -> Option<String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            warn!(
                "cannot read session for auto-naming: path={} error={error}",
                path.display()
            );
            return None;
        }
    };
    let (named, prompt) = scan(&text);
    if named {
        return None;
    }
    let name = derive(prompt.as_deref()?)?;
    match append_session_info(path, &text, &name) {
        Ok(()) => {
            info!(
                "session named after its first prompt: path={} name={}",
                path.display(),
                name
            );
            Some(name)
        }
        Err(e) => {
            warn!(
                "cannot name the session: path={} error={}",
                path.display(),
                e
            );
            None
        }
    }
}

/// First line of `prompt`, whitespace collapsed, cut to [`TITLE_LIMIT`] characters.
pub fn derive(prompt: &str) -> Option<String> {
    let line = prompt
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let mut title = line.split_whitespace().collect::<Vec<_>>().join(" ");
    if title.chars().count() > TITLE_LIMIT {
        let cut = title
            .char_indices()
            .nth(TITLE_LIMIT)
            .map_or(title.len(), |(index, _)| index);
        title.truncate(cut);
        // Prefer a word boundary, but keep a single very long word rather than nothing.
        if let Some(space) = title.rfind(' ').filter(|space| *space > 0) {
            title.truncate(space);
        }
        title.push('…');
    }
    Some(title)
}

/// Whether the session already has a name entry, and its first user prompt.
fn scan(text: &str) -> (bool, Option<String>) {
    let mut named = false;
    let mut prompt = None;
    for line in text.lines() {
        let value = match serde_json::from_str::<Value>(line) {
            Ok(value) => value,
            Err(error) => {
                warn!("ignoring malformed session line while auto-naming: error={error}");
                continue;
            }
        };
        match value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
        {
            // An empty name clears the one before it: it still means the session was named.
            "session_info" => named = true,
            "message" if prompt.is_none() => {
                let Some(message) = value.get("message") else {
                    continue;
                };
                if message.get("role").and_then(Value::as_str) != Some("user") {
                    continue;
                }
                prompt = message_text(message.get("content"));
            }
            _ => {}
        }
    }
    (named, prompt)
}

/// Text of a message content, which is either a string or a list of content blocks.
fn message_text(content: Option<&Value>) -> Option<String> {
    match content? {
        Value::String(text) => Some(text.clone()).filter(|text| !text.trim().is_empty()),
        Value::Array(blocks) => {
            let text = blocks
                .iter()
                .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(" ");
            Some(text).filter(|text| !text.trim().is_empty())
        }
        _ => None,
    }
}

/// Append a `session_info` entry as pi writes it, as the child of the current leaf.
fn append_session_info(path: &Path, text: &str, name: &str) -> Result<()> {
    let parent = last_entry_id(text).map_or_else(|| "null".to_string(), |id| json_string(&id));
    let line = format!(
        "{{\"type\":\"session_info\",\"id\":{},\"parentId\":{parent},\"timestamp\":{},\"name\":{}}}\n",
        json_string(&uuid::Uuid::new_v4().to_string()),
        json_string(&iso_timestamp()),
        json_string(name),
    );
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(path)
        .stack()?;
    if !text.is_empty() && !text.ends_with('\n') {
        file.write_all(b"\n").stack()?;
    }
    file.write_all(line.as_bytes()).stack()
}

fn json_string(text: &str) -> String {
    match serde_json::to_string(text) {
        Ok(text) => text,
        Err(error) => {
            warn!("cannot serialize JSON string: error={error}");
            "\"\"".to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_session(lines: &[&str]) -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().expect("temp file");
        for line in lines {
            writeln!(file, "{line}").expect("write line");
        }
        file
    }

    fn prompt(text: &str) -> String {
        format!(
            r#"{{"type":"message","id":"m1","parentId":null,"timestamp":"2026-01-01T00:00:00.000Z","message":{{"role":"user","content":[{{"type":"text","text":{}}}]}}}}"#,
            json_string(text)
        )
    }

    #[test]
    fn test_derive_takes_the_first_line_and_collapses_whitespace() {
        assert_eq!(
            derive("\n  Fix the   status\tline\nsecond"),
            Some("Fix the status line".into())
        );
        assert_eq!(derive("   \n \n"), None);
    }

    #[test]
    fn test_derive_cuts_long_titles_at_a_word_boundary() {
        let title = derive(&"word ".repeat(40)).expect("title");
        assert!(title.chars().count() <= TITLE_LIMIT + 1, "{title}");
        assert!(title.ends_with("word…"), "{title}");
    }

    #[test]
    fn test_derive_keeps_a_single_long_word() {
        let title = derive(&"x".repeat(200)).expect("title");
        assert_eq!(
            title.chars().filter(|ch| *ch == 'x').count(),
            TITLE_LIMIT,
            "{title}"
        );
        assert!(title.ends_with('…'), "{title}");
    }

    #[test]
    fn test_auto_title_names_an_unnamed_session() {
        let session = write_session(&[
            r#"{"type":"session","version":3,"id":"s1","timestamp":"2026-01-01T00:00:00.000Z"}"#,
            r#"{"type":"model_change","id":"e1","parentId":null}"#,
            &prompt("  Fix the status line  "),
        ]);

        assert_eq!(
            auto_title(session.path()).as_deref(),
            Some("Fix the status line")
        );
        let snapshot = crate::status::read_session_status(session.path());
        assert_eq!(
            snapshot.session_name.as_deref(),
            Some("Fix the status line")
        );
    }

    #[test]
    fn test_auto_title_appends_the_entry_under_the_leaf() {
        let session = write_session(&[
            r#"{"type":"session","id":"s1"}"#,
            r#"{"type":"model_change","id":"e1","parentId":null}"#,
            &prompt("Name me"),
        ]);

        auto_title(session.path()).expect("named");

        let text = std::fs::read_to_string(session.path()).expect("session file");
        let entry: Value =
            serde_json::from_str(text.lines().last().expect("last line")).expect("json");
        assert_eq!(entry["type"], "session_info");
        assert_eq!(entry["name"], "Name me");
        assert_eq!(entry["parentId"], "m1");
        assert!(entry["id"].as_str().is_some_and(|id| !id.is_empty()));
        assert!(
            entry["timestamp"]
                .as_str()
                .is_some_and(|ts| ts.ends_with('Z'))
        );
    }

    #[test]
    fn test_auto_title_only_names_once() {
        let session = write_session(&[r#"{"type":"session","id":"s1"}"#, &prompt("First")]);

        assert!(auto_title(session.path()).is_some());
        assert_eq!(auto_title(session.path()), None);
    }

    #[test]
    fn test_auto_title_leaves_a_named_session_alone() {
        let session = write_session(&[
            r#"{"type":"session","id":"s1"}"#,
            &prompt("First"),
            r#"{"type":"session_info","id":"e2","parentId":"m1","name":"Chosen"}"#,
        ]);
        let before = std::fs::read_to_string(session.path()).expect("session file");

        assert_eq!(auto_title(session.path()), None);
        assert_eq!(
            std::fs::read_to_string(session.path()).expect("session file"),
            before
        );
    }

    #[test]
    fn test_auto_title_does_not_restore_a_cleared_name() {
        let session = write_session(&[
            r#"{"type":"session","id":"s1"}"#,
            &prompt("First"),
            r#"{"type":"session_info","id":"e2","parentId":"m1","name":""}"#,
        ]);

        assert_eq!(auto_title(session.path()), None);
    }

    #[test]
    fn test_auto_title_without_a_prompt_changes_nothing() {
        let session = write_session(&[r#"{"type":"session","id":"s1"}"#]);
        let before = std::fs::read_to_string(session.path()).expect("session file");

        assert_eq!(auto_title(session.path()), None);
        assert_eq!(
            std::fs::read_to_string(session.path()).expect("session file"),
            before
        );
    }

    #[test]
    fn test_auto_title_tolerates_a_missing_file() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        assert_eq!(auto_title(&dir.path().join("absent.jsonl")), None);
    }
}
