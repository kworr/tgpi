use serde_json::Value;
use stacked_errors::StackableErr;

use crate::error::{Result, pi_session};
use crate::pi::cli_session::{
    AssistantMessageEvent, JsonEvent, JsonMessage, ToolOutputTracker, message_error, message_text,
    tool_result_text, tool_summary,
};
use crate::pi::session::{PiEvent, PromptResponse, TurnBuffer};

#[derive(Default)]
pub(super) struct EventMapper {
    turn: TurnBuffer,
    last_answer: String,
    tool_outputs: ToolOutputTracker,
    stream_error: Option<String>,
    usage_emitted: bool,
    user_messages_seen: bool,
}

impl EventMapper {
    pub(super) fn map(&mut self, record: Value) -> Result<Vec<PiEvent>> {
        if record.get("type").and_then(Value::as_str) == Some("command_output") {
            let text = record
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            self.last_answer = text.clone();
            return Ok(vec![PiEvent::TurnEnd { text }]);
        }
        let event = serde_json::from_value::<JsonEvent>(record).stack_err(
            crate::error::PiProcessError("Invalid RPC event".to_string()),
        )?;
        Ok(self.map_json(event))
    }

    fn map_json(&mut self, event: JsonEvent) -> Vec<PiEvent> {
        match event {
            JsonEvent::TurnStart => {
                self.turn.start();
                self.usage_emitted = false;
                vec![PiEvent::TurnStart]
            }
            JsonEvent::TurnEnd { message } => {
                let mut events = Vec::new();
                if let Some(message) = message {
                    if message.role.as_deref() == Some("assistant") {
                        self.stream_error = message_error(&message);
                        self.turn.set_final_text(message_text(&message));
                    }
                    events.extend(self.take_usage(&message));
                }
                let text = self.turn.finish();
                self.last_answer = text.clone();
                events.push(PiEvent::TurnEnd { text });
                events
            }
            JsonEvent::MessageStart { message } => {
                if message.role.as_deref() != Some("user") {
                    return Vec::new();
                }
                if self.user_messages_seen {
                    vec![PiEvent::Steer]
                } else {
                    self.user_messages_seen = true;
                    Vec::new()
                }
            }
            JsonEvent::MessageEnd { message } => {
                if message.role.as_deref() == Some("assistant") {
                    self.stream_error = message_error(&message);
                    self.turn.set_final_text(message_text(&message));
                }
                self.take_usage(&message).into_iter().collect()
            }
            JsonEvent::MessageUpdate {
                assistant_message_event: Some(event),
            } => self.map_assistant(event),
            JsonEvent::ToolExecutionStart {
                tool_call_id,
                tool_name,
                args,
            } => {
                let name = tool_name.unwrap_or_else(|| "unknown".to_string());
                vec![PiEvent::ToolStart {
                    summary: tool_summary(&name, args.as_ref()),
                    tool_name: name,
                    tool_call_id: tool_call_id.unwrap_or_else(|| "unknown".to_string()),
                }]
            }
            JsonEvent::ToolExecutionUpdate {
                tool_call_id,
                partial_result,
            } => {
                let id = tool_call_id.unwrap_or_else(|| "unknown".to_string());
                partial_result
                    .as_ref()
                    .and_then(tool_result_text)
                    .and_then(|text| self.tool_outputs.update(&id, &text))
                    .map(|output| {
                        vec![PiEvent::ToolOutput {
                            tool_call_id: id,
                            output,
                            is_error: false,
                        }]
                    })
                    .unwrap_or_default()
            }
            JsonEvent::ToolExecutionEnd {
                tool_call_id,
                result,
                is_error,
                duration_ms,
            } => {
                let id = tool_call_id.unwrap_or_else(|| "unknown".to_string());
                let final_text = result.as_ref().and_then(tool_result_text);
                let mut events = Vec::new();
                if let Some(output) = self.tool_outputs.finish(&id, final_text.as_deref()) {
                    events.push(PiEvent::ToolOutput {
                        tool_call_id: id.clone(),
                        output,
                        is_error: is_error.unwrap_or(false),
                    });
                }
                events.push(PiEvent::ToolEnd {
                    tool_call_id: id,
                    is_error: Some(is_error.unwrap_or(false)),
                    duration_ms,
                });
                events
            }
            JsonEvent::MessageUpdate {
                assistant_message_event: None,
            }
            | JsonEvent::Session { .. }
            | JsonEvent::AgentStart
            | JsonEvent::AgentEnd
            | JsonEvent::Unknown => Vec::new(),
        }
    }

    fn map_assistant(&mut self, event: AssistantMessageEvent) -> Vec<PiEvent> {
        match event {
            AssistantMessageEvent::ThinkingDelta { delta, .. } => {
                vec![PiEvent::ThinkingDelta { delta }]
            }
            AssistantMessageEvent::ThinkingEnd { .. } => vec![PiEvent::ThinkingEnd],
            AssistantMessageEvent::TextDelta { delta, .. } => {
                self.turn.push_delta(&delta);
                vec![PiEvent::TextDelta { delta }]
            }
            AssistantMessageEvent::ToolStart {
                tool_name,
                tool_call_id,
                ..
            } => vec![PiEvent::ToolStart {
                tool_name: tool_name.unwrap_or_else(|| "unknown".to_string()),
                tool_call_id: tool_call_id.unwrap_or_else(|| "unknown".to_string()),
                summary: None,
            }],
            AssistantMessageEvent::ToolEnd { tool_call_id, .. } => vec![PiEvent::ToolEnd {
                tool_call_id: tool_call_id.unwrap_or_else(|| "unknown".to_string()),
                is_error: None,
                duration_ms: None,
            }],
            _ => Vec::new(),
        }
    }

    fn take_usage(&mut self, message: &JsonMessage) -> Option<PiEvent> {
        if self.usage_emitted {
            return None;
        }
        let event = usage_event(message)?;
        self.usage_emitted = true;
        Some(event)
    }

    pub(super) fn finish(&mut self) -> Option<PiEvent> {
        let text = self.turn.finish_active()?;
        self.last_answer = text.clone();
        Some(PiEvent::TurnEnd { text })
    }

    pub(super) fn drain_tool_outputs(&mut self) -> Vec<PiEvent> {
        self.tool_outputs
            .drain_pending()
            .into_iter()
            .map(|(tool_call_id, output)| PiEvent::ToolOutput {
                tool_call_id,
                output,
                is_error: false,
            })
            .collect()
    }

    pub(super) fn finish_result(&self) -> Result<PromptResponse> {
        if let Some(message) = &self.stream_error {
            return Err(pi_session(message.clone()));
        }
        Ok(PromptResponse {
            text: self.last_answer.clone(),
            tool_calls: Vec::new(),
        })
    }

    #[cfg(test)]
    pub(super) fn into_result(self) -> Result<PromptResponse> {
        self.finish_result()
    }
}

fn usage_event(message: &JsonMessage) -> Option<PiEvent> {
    let usage = message.usage.as_ref()?;
    Some(PiEvent::Usage {
        tokens_in: usage.input.unwrap_or(0),
        tokens_out: usage.output.unwrap_or(0),
        cost: usage
            .cost
            .as_ref()
            .and_then(|cost| cost.total)
            .unwrap_or(0.0),
        model: String::new(),
    })
}
