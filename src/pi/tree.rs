use stacked_errors::StackableErr;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use log::warn;
use serde::Deserialize;

use crate::error::Result;

/// A single entry from a session JSONL file.
#[derive(Debug, Clone, Deserialize)]
pub struct SessionEntry {
    #[serde(rename = "type")]
    pub entry_type: String,
    pub id: String,
    #[serde(rename = "parentId")]
    pub parent_id: Option<String>,
    pub timestamp: Option<String>,
    pub message: Option<EntryMessage>,
    /// `custom_message` content: a string or a list of content blocks.
    pub content: Option<serde_json::Value>,
    #[serde(rename = "customType")]
    pub custom_type: Option<String>,
    #[serde(rename = "modelId")]
    pub model_id: Option<String>,
    pub provider: Option<String>,
    #[serde(rename = "thinkingLevel")]
    pub thinking_level: Option<String>,
    /// User-assigned label (stored in memory, not in JSONL).
    #[serde(skip)]
    pub label: Option<String>,
}

/// Message content within a session entry.
#[derive(Debug, Clone, Deserialize)]
pub struct EntryMessage {
    pub role: Option<String>,
    pub content: Option<serde_json::Value>,
}

/// A node in the session tree.
#[derive(Debug, Clone)]
pub struct TreeNode {
    pub entry: SessionEntry,
    pub children: Vec<TreeNode>,
}

impl TreeNode {
    /// Get a short description of this entry for display.
    pub fn describe(&self) -> String {
        match self.entry.entry_type.as_str() {
            "session" => "📋 Session start".to_string(),
            "model_change" => {
                let model = self.entry.model_id.as_deref().unwrap_or("unknown");
                let provider = self.entry.provider.as_deref().unwrap_or("");
                if provider.is_empty() {
                    format!("🤖 Model: {model}")
                } else {
                    format!("🤖 Model: {provider}/{model}")
                }
            }
            "thinking_level_change" => {
                let level = self.entry.thinking_level.as_deref().unwrap_or("unknown");
                format!("🧠 Thinking: {level}")
            }
            "message" => {
                if let Some(ref msg) = self.entry.message {
                    let role = msg.role.as_deref().unwrap_or("unknown");
                    let preview = extract_text_preview(msg);
                    match role {
                        "user" => format!("👤 {preview}"),
                        "assistant" => format!("🤖 {preview}"),
                        "toolResult" => format!("🔧 {preview}"),
                        _ => format!("💬 {role}: {preview}"),
                    }
                } else {
                    "💬 Message".to_string()
                }
            }
            "custom_message" => match self.entry.custom_type.as_deref() {
                Some("tgpi_abort") => "⛔ Turn aborted by the user".to_string(),
                _ => match self.entry.content.as_ref().map(value_preview) {
                    Some(preview) if !preview.is_empty() => format!("💬 {preview}"),
                    _ => "💬 Message".to_string(),
                },
            },
            other => format!("❓ {other}"),
        }
    }

    /// Get the label or describe text.
    pub fn display_text(&self) -> String {
        if let Some(ref label) = self.entry.label {
            format!("🏷️ {label}")
        } else {
            self.describe()
        }
    }
}

/// First text of a `custom_message` content value.
fn value_preview(content: &serde_json::Value) -> String {
    match content {
        serde_json::Value::String(text) => truncate(text, 60),
        serde_json::Value::Array(blocks) => blocks
            .iter()
            .find_map(|block| block.get("text").and_then(|text| text.as_str()))
            .map_or_else(String::new, |text| truncate(text, 60)),
        _ => String::new(),
    }
}

/// Extract a text preview from a message entry.
fn extract_text_preview(msg: &EntryMessage) -> String {
    let content = match &msg.content {
        Some(c) => c,
        None => return "(empty)".to_string(),
    };

    // content is usually an array of content blocks
    if let Some(arr) = content.as_array() {
        for block in arr {
            if let Some(obj) = block.as_object()
                && let Some(t) = obj.get("type").and_then(|v| v.as_str())
			{
				match t {
					"text" => {
						if let Some(text) = obj.get("text").and_then(|v| v.as_str()) {
							return truncate(text, 60);
						}
					}
					"thinking" => {
						if let Some(thinking) = obj.get("thinking").and_then(|v| v.as_str()) {
							return format!("💭 {}", truncate(thinking, 50));
						}
					}
					"tool_use" => {
						if let Some(name) = obj.get("name").and_then(|v| v.as_str()) {
							return format!("🔧 {name}");
						}
					}
					"toolResult" => {
						if let Some(name) = obj.get("toolName").and_then(|v| v.as_str()) {
							return format!("📋 {name} result");
						}
					}
					_ => {}
				}
            }
        }
    }

    // Fallback: try as string
    if let Some(s) = content.as_str() {
        return truncate(s, 60);
    }

    "(unknown)".to_string()
}

fn truncate(s: &str, max_len: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= max_len {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(max_len).collect::<String>())
    }
}

/// Parse a session JSONL file into a list of entries.
pub fn parse_session_jsonl(path: &Path) -> Result<Vec<SessionEntry>> {
    let content = std::fs::read_to_string(path).stack_err(crate::error::PiSessionError(
        format!("failed to read session file: {}", path.display()),
    ))?;

    let mut entries = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<SessionEntry>(trimmed) {
            Ok(entry) => entries.push(entry),
            Err(error) => {
                warn!(
                    "skipping malformed session line: path={} error={error}",
                    path.display()
                );
            }
        }
    }

    Ok(entries)
}

/// Build a tree from a flat list of entries.
pub fn build_tree(entries: Vec<SessionEntry>) -> Vec<TreeNode> {
    let mut node_map: HashMap<String, TreeNode> = HashMap::new();
    let mut root_ids: Vec<String> = Vec::new();

    // Create nodes
    for entry in entries {
        let id = entry.id.clone();
        let parent_id = entry.parent_id.clone();

        let node = TreeNode {
            entry,
            children: Vec::new(),
        };

        if parent_id.is_none() {
            root_ids.push(id.clone());
        }

        node_map.insert(id, node);
    }

    // Build parent-child relationships
    let child_ids: Vec<(String, String)> = node_map
        .iter()
        .filter_map(|(id, node)| {
            node.entry
                .parent_id
                .as_ref()
                .map(|pid| (pid.clone(), id.clone()))
        })
        .collect();

    for (parent_id, child_id) in child_ids {
        if let Some(child) = node_map.remove(&child_id)
            && let Some(parent) = node_map.get_mut(&parent_id)
		{
			parent.children.push(child);
		}
    }

    // Collect roots
    root_ids
        .into_iter()
        .filter_map(|id| node_map.remove(&id))
        .collect()
}

/// Render a tree as text with box-drawing characters.
pub fn render_tree(nodes: &[TreeNode], max_depth: usize, max_entries: usize) -> String {
    let mut output = String::new();
    let mut count = 0;
    render_tree_inner(nodes, &mut output, "", max_depth, &mut count, max_entries);
    output
}

fn render_tree_inner(
    nodes: &[TreeNode],
    output: &mut String,
    prefix: &str,
    max_depth: usize,
    count: &mut usize,
    max_entries: usize,
) {
    if *count >= max_entries || max_depth == 0 {
        return;
    }

    for (i, node) in nodes.iter().enumerate() {
        if *count >= max_entries {
            output.push_str(&format!("{prefix}└── … (more entries)\n"));
            return;
        }

        let is_last = i == nodes.len() - 1;
        let connector = if is_last { "└── " } else { "├── " };
        let child_prefix = if is_last { "    " } else { "│   " };

        let label = node.display_text();
        let entry_id = &node.entry.id[..8.min(node.entry.id.len())];
        output.push_str(&format!("{prefix}{connector}{label} [{entry_id}]\n"));
        *count += 1;

        if !node.children.is_empty() {
            render_tree_inner(
                &node.children,
                output,
                &format!("{prefix}{child_prefix}"),
                max_depth - 1,
                count,
                max_entries,
            );
        }
    }
}

/// Find all session directories for a workspace.
pub fn find_session_dirs(workspace: &Path) -> Vec<PathBuf> {
    let encoded = encode_workspace_path(workspace);
    let sessions_base = dirs::home_dir()
        .unwrap_or_default()
        .join(".pi")
        .join("agent")
        .join("sessions")
        .join(&encoded);

    let mut dirs = Vec::new();
    match std::fs::read_dir(&sessions_base) {
        Ok(entries) => {
            for entry in entries {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(error) => {
                        warn!(
                            "cannot read session directory entry: path={} error={error}",
                            sessions_base.display()
                        );
                        continue;
                    }
                };
                match entry.file_type() {
                    Ok(file_type) if file_type.is_dir() => dirs.push(entry.path()),
                    Ok(_) => {}
                    Err(error) => warn!(
                        "cannot inspect session directory entry: path={} error={error}",
                        entry.path().display()
                    ),
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => warn!(
            "cannot scan sessions directory: path={} error={error}",
            sessions_base.display()
        ),
    }

    dirs.sort();
    dirs
}

/// Find the latest session.jsonl in a session directory.
pub fn find_latest_session_file(session_dir: &Path) -> Option<PathBuf> {
    let mut latest: Option<(std::time::SystemTime, PathBuf)> = None;

    // Walk: session_dir/<uuid>/run-N/session.jsonl
    match std::fs::read_dir(session_dir) {
        Ok(entries) => {
            for entry in entries {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(error) => {
                        warn!(
                            "cannot read session directory entry: path={} error={error}",
                            session_dir.display()
                        );
                        continue;
                    }
                };
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                // Look for run-N directories
                let runs = match std::fs::read_dir(&path) {
                    Ok(runs) => runs,
                    Err(error) => {
                        warn!(
                            "cannot scan session run directory: path={} error={error}",
                            path.display()
                        );
                        continue;
                    }
                };
                for run in runs {
                    let run = match run {
                        Ok(run) => run,
                        Err(error) => {
                            warn!(
                                "cannot read session run entry: path={} error={error}",
                                path.display()
                            );
                            continue;
                        }
                    };
                    let run_path = run.path();
                    if !run_path.is_dir() {
                        continue;
                    }
                    let jsonl = run_path.join("session.jsonl");
                    if !jsonl.exists() {
                        continue;
                    }
                    let meta = match std::fs::metadata(&jsonl) {
                        Ok(meta) => meta,
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(error) => {
                            warn!(
                                "cannot inspect session file: path={} error={error}",
                                jsonl.display()
                            );
                            continue;
                        }
                    };
                    let modified = match meta.modified() {
                        Ok(modified) => modified,
                        Err(error) => {
                            warn!(
                                "cannot read session modification time: path={} error={error}",
                                jsonl.display()
                            );
                            continue;
                        }
                    };
                    if latest.as_ref().is_none_or(|(latest, _)| modified > *latest) {
                        latest = Some((modified, jsonl));
                    }
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => warn!(
            "cannot scan session directory: path={} error={error}",
            session_dir.display()
        ),
    }

    latest.map(|(_, path)| path)
}

/// Encode a workspace path to the directory name format used by Pi.
fn encode_workspace_path(workspace: &Path) -> String {
    let s = workspace.to_string_lossy();
    let mut encoded = s.replace('/', "-");
    if !encoded.starts_with('-') {
        encoded = format!("-{encoded}");
    }
    if !encoded.ends_with('-') {
        encoded.push('-');
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_truncate() {
        assert_eq!(truncate("hello", 10), "hello");
        assert_eq!(truncate("hello world", 5), "hello…");
        assert_eq!(truncate(&format!("{}é", "a".repeat(60)), 60), format!("{}…", "a".repeat(60)));
        assert_eq!(truncate(&format!("{}é", "a".repeat(59)), 60), format!("{}é", "a".repeat(59)));
    }

    #[test]
    fn test_encode_workspace_path() {
        let path = PathBuf::from("/Users/test/code");
        let encoded = encode_workspace_path(&path);
        assert!(encoded.starts_with('-'));
        assert!(encoded.ends_with('-'));
    }
}
