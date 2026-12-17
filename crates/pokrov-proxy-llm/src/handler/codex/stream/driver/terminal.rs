//! Native terminal reconciliation for text, argument and custom input fields.

use serde_json::Value;

use super::super::remainder::FieldSegment;
use super::super::terminal::NativeTerminal;
use super::super::text::collect_item_texts;
use super::super::{NativeFrame, NativeStreamFailure};
use super::support::TerminalError;
use super::{EvalState, ItemFamily, TerminalApprovals};

pub(super) fn item_family(item: &Value) -> ItemFamily {
    match item.get("type").and_then(Value::as_str) {
        Some("message") | Some("reasoning") => ItemFamily::Text,
        Some("function_call") => ItemFamily::FunctionCall,
        Some("custom_tool_call") => ItemFamily::CustomToolCall,
        _ => ItemFamily::Other,
    }
}

pub(super) fn item_identity_ref(frame: &NativeFrame) -> Option<(&str, u64)> {
    let object = frame.value().as_object()?;
    let output_index = object.get("output_index")?.as_u64()?;
    let item_id = object
        .get("item")?
        .get("id")?
        .as_str()
        .filter(|id| !id.trim().is_empty())?;
    Some((item_id, output_index))
}

impl EvalState {
    pub(super) fn prepare_terminal(
        &mut self,
        frame: &mut NativeFrame,
        terminal: NativeTerminal,
    ) -> Result<TerminalApprovals, TerminalError> {
        let expected_status = match terminal {
            NativeTerminal::Completed => "completed",
            NativeTerminal::Incomplete => "incomplete",
            NativeTerminal::ProviderFailed => "failed",
            _ => return Err(TerminalError::Shape(NativeStreamFailure::invalid_frame())),
        };
        let policy = self
            .policy
            .as_ref()
            .ok_or_else(|| TerminalError::Shape(NativeStreamFailure::invalid_frame()))?;
        let response = frame
            .value_mut()
            .as_object_mut()
            .and_then(|object| object.get_mut("response"))
            .and_then(Value::as_object_mut)
            .ok_or_else(|| TerminalError::Shape(NativeStreamFailure::invalid_frame()))?;
        let valid_id = response
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(|id| !id.trim().is_empty());
        let valid_object = response
            .get("object")
            .is_none_or(|object| object.as_str() == Some("response"));
        let valid_status = response.get("status").and_then(Value::as_str) == Some(expected_status);
        if !valid_id || !valid_object || !valid_status {
            return Err(TerminalError::Shape(NativeStreamFailure::invalid_frame()));
        }
        let output_present = match response.get("output") {
            Some(Value::Array(_)) => true,
            Some(_) => return Err(TerminalError::Shape(NativeStreamFailure::invalid_frame())),
            None if terminal != NativeTerminal::Completed => false,
            None => return Err(TerminalError::Shape(NativeStreamFailure::invalid_frame())),
        };
        let mut approvals = TerminalApprovals::default();
        if output_present {
            let Some(Value::Array(items)) = response.get_mut("output") else {
                return Err(TerminalError::Shape(NativeStreamFailure::invalid_frame()));
            };
            for (index, item) in items.iter_mut().enumerate() {
                let item_id = item
                    .as_object()
                    .and_then(|object| object.get("id"))
                    .and_then(Value::as_str)
                    .filter(|id| !id.trim().is_empty())
                    .map(str::to_string)
                    .ok_or_else(|| TerminalError::Shape(NativeStreamFailure::invalid_frame()))?;
                let item_type = item
                    .as_object()
                    .and_then(|object| object.get("type"))
                    .and_then(Value::as_str);
                self.text
                    .bind_item_identity(&item_id, index as u64, item_family(item))
                    .map_err(TerminalError::Text)?;
                let is_call = item_type == Some("function_call");
                let is_custom = item_type == Some("custom_tool_call");
                if is_call {
                    let approved = if terminal == NativeTerminal::Completed {
                        self.arguments
                            .rewrite_item(item, index as u64, policy, &mut self.pending)
                            .map_err(TerminalError::Arguments)?;
                        let arguments = item
                            .as_object()
                            .and_then(|object| object.get("arguments"))
                            .and_then(Value::as_str)
                            .map(str::to_string)
                            .ok_or_else(|| {
                                TerminalError::Shape(NativeStreamFailure::invalid_frame())
                            })?;
                        item.as_object_mut()
                            .ok_or_else(|| {
                                TerminalError::Shape(NativeStreamFailure::invalid_frame())
                            })?
                            .remove("arguments");
                        Some(arguments)
                    } else {
                        self.arguments
                            .resolve_unsuccessful_item(
                                item,
                                index as u64,
                                &mut self.pending,
                                policy,
                            )
                            .map_err(TerminalError::Arguments)?
                    };
                    if let Some(arguments) = approved {
                        approvals.arguments.push((index, arguments));
                    }
                } else if is_custom {
                    if terminal == NativeTerminal::Completed {
                        self.text
                            .rewrite_custom_item(item, index as u64, policy, &mut self.pending)
                            .map_err(TerminalError::Text)?;
                        let input = item
                            .as_object()
                            .and_then(|object| object.get("input"))
                            .and_then(Value::as_str)
                            .map(str::to_string)
                            .ok_or_else(|| {
                                TerminalError::Shape(NativeStreamFailure::invalid_frame())
                            })?;
                        item.as_object_mut()
                            .ok_or_else(|| {
                                TerminalError::Shape(NativeStreamFailure::invalid_frame())
                            })?
                            .remove("input");
                        approvals.custom_inputs.push((index, input));
                    } else if let Some(input) = self
                        .text
                        .resolve_unsuccessful_custom_item(item, index as u64)
                        .map_err(TerminalError::Text)?
                    {
                        approvals.custom_inputs.push((index, input));
                    }
                } else {
                    let base = vec![
                        FieldSegment::Key("response"),
                        FieldSegment::Key("output"),
                        FieldSegment::Index(index),
                    ];
                    let fields = collect_item_texts(item, base, &item_id, index as u64)
                        .map_err(TerminalError::Text)?;
                    let texts = self
                        .text
                        .resolve_item_texts(fields, &mut self.pending, policy)
                        .map_err(TerminalError::Text)?;
                    approvals.texts.extend(texts);
                    self.text
                        .finish_item(&item_id, index as u64, &mut self.pending, policy)
                        .map_err(TerminalError::Text)?;
                }
            }
        }
        if terminal == NativeTerminal::Completed {
            self.arguments.finish().map_err(TerminalError::Arguments)?;
            self.text.finish_custom().map_err(TerminalError::Text)?;
        } else {
            self.arguments.discard_unfinished(&mut self.pending);
            self.text.discard_unfinished_custom(&mut self.pending);
        }
        Ok(approvals)
    }
}
