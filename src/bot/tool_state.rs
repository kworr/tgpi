use std::collections::HashMap;

use crate::bot::progress::ToolCall;
use crate::bot::transport;

pub(crate) struct ActiveTool {
    pub call: ToolCall,
    pub tail: Vec<String>,
    pub first_chunk: Option<String>,
    pub message_ids: Vec<transport::MessageId>,
}

impl ActiveTool {
    pub(crate) fn new(call: ToolCall) -> Self {
        Self {
            call,
            tail: Vec::new(),
            first_chunk: None,
            message_ids: Vec::new(),
        }
    }
}

pub(crate) type ActiveTools = HashMap<String, ActiveTool>;

/// Insert a new call or enrich the existing call with its execution arguments.
/// Returns whether this call was already present.
pub(crate) fn start(
    tools: &mut ActiveTools,
    tool_call_id: String,
    tool_name: String,
    summary: Option<String>,
) -> bool {
    let repeated = tools.contains_key(&tool_call_id);
    let summary = summary.or_else(|| {
        tools
            .get(&tool_call_id)
            .and_then(|tool| tool.call.summary.clone())
    });
    if repeated {
        if let Some(tool) = tools.get_mut(&tool_call_id) {
            tool.call.summary = summary;
        }
    } else {
        tools.insert(
            tool_call_id.clone(),
            ActiveTool::new(ToolCall::new(tool_call_id, tool_name, summary)),
        );
    }
    repeated
}

/// Append output to the call identified by the event, not the latest call.
pub(crate) fn output(tools: &mut ActiveTools, tool_call_id: &str, output: &str) {
    if let Some(tool) = tools.get_mut(tool_call_id) {
        crate::bot::progress::push_tail(&mut tool.tail, output);
    }
}

/// Remove a completed call only after its final duration was published.
pub(crate) fn finish(tools: &mut ActiveTools, tool_call_id: &str, published: bool) {
    if published {
        tools.remove(tool_call_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_events_are_tracked_by_call_id() {
        let mut tools = ActiveTools::new();
        assert!(!start(&mut tools, "one".to_string(), "bash".to_string(), None));
        assert!(!start(&mut tools, "two".to_string(), "bash".to_string(), None));

        output(&mut tools, "one", "first output");
        assert!(start(
            &mut tools,
            "one".to_string(),
            "bash".to_string(),
            Some("cargo test".to_string()),
        ));

        assert_eq!(tools.len(), 2);
        assert_eq!(tools["one"].tail, vec!["first output"]);
        assert_eq!(tools["one"].call.summary.as_deref(), Some("cargo test"));
        assert!(tools["two"].tail.is_empty());

        finish(&mut tools, "one", false);
        assert!(tools.contains_key("one"));
        finish(&mut tools, "one", true);
        assert!(!tools.contains_key("one"));
        assert!(tools.contains_key("two"));
    }
}
