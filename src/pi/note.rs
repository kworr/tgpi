//! Notes appended to a session when tgpi changes a turn from outside.
//!
//! pi records an aborted turn as an assistant message with `stopReason:
//! "aborted"`. That message is empty, and the provider conversion drops empty
//! assistant messages, so the next turn reaches the model without any hint that
//! the user cancelled the work. The model then hunts for an error cause.
//!
//! A `custom_message` entry fixes that: pi converts it to a user message in the
//! model context, and the entry stays in the session for `/tree`.

use std::io::Write;
use std::path::Path;

use log::{info, warn};
use serde_json::{Value, json};
use stacked_errors::StackableErr;

use crate::error::Result;
use crate::pi::session_file::{iso_timestamp, last_entry_id};

/// What the model reads after the user stops a turn with `/abort`.
pub const ABORT_NOTE: &str = "\
The user stopped the previous turn with /abort. The work was cancelled on \
purpose and there was no error. Do not look for an error cause and do not resume \
the cancelled task unless the user asks for it.";

/// Append the abort note when pi recorded the last turn as aborted.
///
/// Blocking: call it from `smol::unblock`. Returns whether a note was written.
pub fn append_abort_note(path: &Path) -> Result<bool> {
    let text = std::fs::read_to_string(path).stack()?;
    // The last conversation message decides: a later `session_info` or `usage`
    // entry must not hide the aborted turn, and a new user message means the
    // next turn already started.
    let last_message = text.lines().rev().find_map(|line| {
        let entry = match serde_json::from_str::<Value>(line) {
            Ok(entry) => entry,
            Err(error) => {
                warn!("ignoring malformed session line: error={error}");
                return None;
            }
        };
        (entry.get("type").and_then(Value::as_str) == Some("message")).then_some(entry)
    });
    let aborted = last_message
        .as_ref()
        .and_then(|entry| entry.get("message"))
        .and_then(|message| message.get("stopReason"))
        .and_then(Value::as_str)
        == Some("aborted");
    if !aborted {
        return Ok(false);
    }

    let entry = json!({
        "type": "custom_message",
        "customType": "tgpi_abort",
        "content": ABORT_NOTE,
        "display": false,
        "id": uuid::Uuid::new_v4().to_string(),
        "parentId": last_entry_id(&text).map_or(Value::Null, Value::String),
        "timestamp": iso_timestamp(),
    });
    let mut line = serde_json::to_string(&entry).stack()?;
    line.push('\n');

    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(path)
        .stack()?;
    if !text.is_empty() && !text.ends_with('\n') {
        file.write_all(b"\n").stack()?;
    }
    file.write_all(line.as_bytes()).stack()?;
    info!("abort note appended: path={}", path.display());
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_note_is_written_after_an_aborted_turn() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("session.jsonl");
        std::fs::write(
            &path,
            concat!(
                "{\"type\":\"session\",\"id\":\"s1\"}\n",
                "{\"type\":\"message\",\"id\":\"a1\",\"parentId\":null,",
                "\"message\":{\"role\":\"assistant\",\"stopReason\":\"aborted\"}}\n",
            ),
        )
        .expect("write");

        assert!(append_abort_note(&path).expect("append"));

        let text = std::fs::read_to_string(&path).expect("read");
        let note: Value = serde_json::from_str(text.lines().last().expect("note")).expect("json");
        assert_eq!(note["type"], "custom_message");
        assert_eq!(note["customType"], "tgpi_abort");
        assert_eq!(note["parentId"], "a1");
        assert_eq!(note["display"], false);
        assert_eq!(note["content"], ABORT_NOTE);
    }

    #[test]
    fn test_a_later_session_info_does_not_hide_the_aborted_turn() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("session.jsonl");
        std::fs::write(
            &path,
            concat!(
                "{\"type\":\"message\",\"id\":\"a1\",\"message\":{\"role\":\"assistant\",\"stopReason\":\"aborted\"}}\n",
                "{\"type\":\"session_info\",\"id\":\"n1\",\"parentId\":\"a1\",\"name\":\"x\"}\n",
            ),
        )
        .expect("write");
        assert!(append_abort_note(&path).expect("append"));
    }

    #[test]
    fn test_no_note_after_a_finished_turn() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("session.jsonl");
        std::fs::write(
            &path,
            "{\"type\":\"message\",\"id\":\"a1\",\"message\":{\"role\":\"assistant\",\"stopReason\":\"stop\"}}\n",
        )
        .expect("write");
        assert!(!append_abort_note(&path).expect("append"));
        assert_eq!(
            std::fs::read_to_string(&path)
                .expect("read")
                .lines()
                .count(),
            1
        );
    }
}
