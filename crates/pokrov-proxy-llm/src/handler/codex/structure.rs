//! Native structural baselines and decoded function-call argument slots.
//!
//! The helpers recognize only documented native Responses locations. Free-form
//! strings, tool results, schema examples and custom tool input are never
//! interpreted as executable JSON arguments.

use std::fmt;

use serde_json::{Map, Value};

/// Bounded cause for a native structural failure without payload excerpts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeShapeError {
    ArgumentsNotString,
    MalformedArgumentJson,
    MissingArgumentSlot,
    ArgumentSerializationFailed,
}

impl fmt::Display for NativeShapeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::ArgumentsNotString => "function call arguments must be a string",
            Self::MalformedArgumentJson => "function call arguments must contain complete JSON",
            Self::MissingArgumentSlot => "decoded function argument slot is missing",
            Self::ArgumentSerializationFailed => {
                "decoded function arguments could not be serialized"
            }
        })
    }
}

impl std::error::Error for NativeShapeError {}

const ENVELOPE_STRUCTURAL_KEYS: &[&str] = &[
    "model",
    "id",
    "object",
    "status",
    "type",
    "role",
    "call_id",
    "name",
    "item_id",
    "previous_response_id",
    "response_id",
    "output_index",
    "content_index",
    "sequence_number",
    "index",
    "tool_choice",
];

const ITEM_STRUCTURAL_KEYS: &[&str] = &[
    "id",
    "object",
    "status",
    "type",
    "role",
    "call_id",
    "name",
    "item_id",
    "output_index",
    "content_index",
    "sequence_number",
    "index",
];

const PART_STRUCTURAL_KEYS: &[&str] = &["id", "type", "role"];

const TOOL_STRUCTURAL_KEYS: &[&str] = &["type", "name"];

/// Protocol-owned values captured before input policy evaluation.
///
/// Only fixed native protocol fields are retained: identifiers, item types,
/// roles, call identifiers, tool names and selection, and index identities.
/// Decoded function argument contents are never captured.
pub struct StructuralFields {
    fields: Vec<CapturedField>,
}

#[derive(Clone, PartialEq, Eq)]
struct CapturedField {
    path: Vec<PathPart>,
    value: Value,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PathPart {
    Key(&'static str),
    Index(usize),
}

impl StructuralFields {
    /// Captures the protocol-owned structural baseline of a native payload.
    pub fn capture(payload: &Value) -> Self {
        let mut fields = Vec::new();
        let mut path = Vec::new();
        if let Some(object) = payload.as_object() {
            capture_envelope_object(object, &mut path, &mut fields);
        }
        Self { fields }
    }

    /// Reports whether every captured protocol field is still present and
    /// byte-for-byte equal in the evaluated payload.
    pub fn unchanged(&self, payload: &Value) -> bool {
        let current = Self::capture(payload);
        self.fields.len() == current.fields.len()
            && self
                .fields
                .iter()
                .zip(current.fields.iter())
                .all(|(left, right)| left.path == right.path && left.value == right.value)
    }

    /// Returns JSON pointers for captured protocol-owned fields so callers can
    /// exclude entire structural subtrees from restoration.
    pub(crate) fn protected_pointers(&self) -> Vec<String> {
        self.fields
            .iter()
            .map(|field| {
                let mut pointer = String::new();
                for part in &field.path {
                    pointer.push('/');
                    match part {
                        PathPart::Key(key) => pointer.push_str(key),
                        PathPart::Index(index) => pointer.push_str(&index.to_string()),
                    }
                }
                pointer
            })
            .collect()
    }
}

fn capture_envelope_object(
    object: &Map<String, Value>,
    path: &mut Vec<PathPart>,
    fields: &mut Vec<CapturedField>,
) {
    capture_keys(object, ENVELOPE_STRUCTURAL_KEYS, path, fields);
    capture_item_containers(object, path, fields);
    capture_tools(object, path, fields);
}

fn capture_item_containers(
    object: &Map<String, Value>,
    path: &mut Vec<PathPart>,
    fields: &mut Vec<CapturedField>,
) {
    if let Some(Value::Array(items)) = object.get("input") {
        capture_items(items, "input", path, fields);
    }
    if let Some(Value::Array(items)) = object.get("output") {
        capture_items(items, "output", path, fields);
    }
    if let Some(Value::Object(item)) = object.get("item") {
        path.push(PathPart::Key("item"));
        capture_item(item, path, fields);
        path.pop();
    }
    if let Some(Value::Object(part)) = object.get("part") {
        path.push(PathPart::Key("part"));
        capture_keys(part, PART_STRUCTURAL_KEYS, path, fields);
        path.pop();
    }
    if let Some(Value::Object(response)) = object.get("response") {
        path.push(PathPart::Key("response"));
        capture_envelope_object(response, path, fields);
        path.pop();
    }
}

fn capture_items(
    items: &[Value],
    key: &'static str,
    path: &mut Vec<PathPart>,
    fields: &mut Vec<CapturedField>,
) {
    for (index, item) in items.iter().enumerate() {
        let Some(object) = item.as_object() else {
            continue;
        };
        path.push(PathPart::Key(key));
        path.push(PathPart::Index(index));
        capture_item(object, path, fields);
        path.pop();
        path.pop();
    }
}

fn capture_item(
    object: &Map<String, Value>,
    path: &mut Vec<PathPart>,
    fields: &mut Vec<CapturedField>,
) {
    capture_keys(object, ITEM_STRUCTURAL_KEYS, path, fields);
    capture_parts(object.get("content"), "content", path, fields);
    capture_parts(object.get("output"), "output", path, fields);
    capture_parts(object.get("summary"), "summary", path, fields);
    capture_tools(object, path, fields);
}

fn capture_parts(
    value: Option<&Value>,
    key: &'static str,
    path: &mut Vec<PathPart>,
    fields: &mut Vec<CapturedField>,
) {
    let Some(Value::Array(parts)) = value else {
        return;
    };
    for (index, part) in parts.iter().enumerate() {
        let Some(object) = part.as_object() else {
            continue;
        };
        path.push(PathPart::Key(key));
        path.push(PathPart::Index(index));
        capture_keys(object, PART_STRUCTURAL_KEYS, path, fields);
        path.pop();
        path.pop();
    }
}

fn capture_tools(
    object: &Map<String, Value>,
    path: &mut Vec<PathPart>,
    fields: &mut Vec<CapturedField>,
) {
    let Some(Value::Array(tools)) = object.get("tools") else {
        return;
    };
    for (index, tool) in tools.iter().enumerate() {
        let Some(tool_object) = tool.as_object() else {
            continue;
        };
        path.push(PathPart::Key("tools"));
        path.push(PathPart::Index(index));
        capture_tool_entry(tool_object, path, fields);
        path.pop();
        path.pop();
    }
}

fn capture_tool_entry(
    tool: &Map<String, Value>,
    path: &mut Vec<PathPart>,
    fields: &mut Vec<CapturedField>,
) {
    capture_keys(tool, TOOL_STRUCTURAL_KEYS, path, fields);
    if let Some(Value::Object(function)) = tool.get("function") {
        path.push(PathPart::Key("function"));
        capture_keys(function, TOOL_STRUCTURAL_KEYS, path, fields);
        path.pop();
    }
    if let Some(Value::Array(nested)) = tool.get("tools") {
        for (index, entry) in nested.iter().enumerate() {
            let Some(entry_object) = entry.as_object() else {
                continue;
            };
            path.push(PathPart::Key("tools"));
            path.push(PathPart::Index(index));
            capture_tool_entry(entry_object, path, fields);
            path.pop();
            path.pop();
        }
    }
}

fn capture_keys(
    object: &Map<String, Value>,
    keys: &'static [&'static str],
    path: &mut Vec<PathPart>,
    fields: &mut Vec<CapturedField>,
) {
    for &key in keys {
        if let Some(value) = object.get(key) {
            let mut field_path = path.clone();
            field_path.push(PathPart::Key(key));
            fields.push(CapturedField { path: field_path, value: value.clone() });
        }
    }
}

/// Locations of decoded executable function-call argument slots.
///
/// Decoding replaces recognized complete JSON argument strings with owned JSON
/// values in place. Encoding serializes only those recorded locations back to
/// compact JSON strings after policy evaluation.
pub struct ArgumentSlots {
    locations: Vec<Vec<PathPart>>,
}

impl fmt::Debug for ArgumentSlots {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ArgumentSlots")
            .field("slots", &self.locations.len())
            .finish()
    }
}

impl ArgumentSlots {
    /// Decodes recognized complete JSON function-call arguments in place.
    pub fn decode(payload: &mut Value) -> Result<Self, NativeShapeError> {
        let mut paths = Vec::new();
        collect_argument_paths(payload, &mut paths);
        for path in &paths {
            decode_argument_at(payload, path)?;
        }
        Ok(Self { locations: paths })
    }

    /// Serializes only the previously decoded argument slots back to JSON
    /// strings inside the evaluated payload.
    pub fn encode(self, payload: &mut Value) -> Result<(), NativeShapeError> {
        for path in self.locations {
            let slot = value_at_mut(payload, &path)
                .ok_or(NativeShapeError::MissingArgumentSlot)?;
            let serialized = Self::encode_text(slot)?;
            *slot = Value::String(serialized);
        }
        Ok(())
    }

    /// Parses one complete JSON-encoded argument string.
    pub(crate) fn decode_text(text: &str) -> Result<Value, NativeShapeError> {
        serde_json::from_str(text).map_err(|_| NativeShapeError::MalformedArgumentJson)
    }

    /// Serializes one approved argument value as compact JSON.
    pub(crate) fn encode_text(value: &Value) -> Result<String, NativeShapeError> {
        serde_json::to_string(value)
            .map_err(|_| NativeShapeError::ArgumentSerializationFailed)
    }
}

fn collect_argument_paths(payload: &Value, paths: &mut Vec<Vec<PathPart>>) {
    let Some(object) = payload.as_object() else {
        return;
    };
    if is_function_call_item(object) {
        push_arguments_path(object, &[], paths);
    }
    if is_function_arguments_done(object) {
        push_arguments_path(object, &[], paths);
    }
    if let Some(Value::Array(items)) = object.get("input") {
        collect_function_call_items(items, &[PathPart::Key("input")], paths);
    }
    if let Some(Value::Array(items)) = object.get("output") {
        collect_function_call_items(items, &[PathPart::Key("output")], paths);
    }
    if let Some(Value::Object(item)) = object.get("item") {
        collect_function_call_object(item, &[PathPart::Key("item")], paths);
    }
    if let Some(Value::Object(response)) = object.get("response") {
        if let Some(Value::Array(items)) = response.get("output") {
            collect_function_call_items(
                items,
                &[PathPart::Key("response"), PathPart::Key("output")],
                paths,
            );
        }
    }
}

fn collect_function_call_items(
    items: &[Value],
    base: &[PathPart],
    paths: &mut Vec<Vec<PathPart>>,
) {
    for (index, item) in items.iter().enumerate() {
        let Some(object) = item.as_object() else {
            continue;
        };
        let mut path = base.to_vec();
        path.push(PathPart::Index(index));
        collect_function_call_object(object, &path, paths);
    }
}

fn collect_function_call_object(
    object: &Map<String, Value>,
    base: &[PathPart],
    paths: &mut Vec<Vec<PathPart>>,
) {
    if is_function_call_item(object) {
        push_arguments_path(object, base, paths);
    }
}

fn push_arguments_path(
    object: &Map<String, Value>,
    base: &[PathPart],
    paths: &mut Vec<Vec<PathPart>>,
) {
    if !object.contains_key("arguments") {
        return;
    }
    let mut path = base.to_vec();
    path.push(PathPart::Key("arguments"));
    paths.push(path);
}

fn is_function_call_item(object: &Map<String, Value>) -> bool {
    object.get("type").and_then(Value::as_str) == Some("function_call")
}

fn is_function_arguments_done(object: &Map<String, Value>) -> bool {
    object.get("type").and_then(Value::as_str) == Some("response.function_call_arguments.done")
}

fn decode_argument_at(
    payload: &mut Value,
    path: &[PathPart],
) -> Result<(), NativeShapeError> {
    let slot = value_at_mut(payload, path).ok_or(NativeShapeError::MissingArgumentSlot)?;
    let decoded = match slot {
        Value::String(text) => ArgumentSlots::decode_text(text)?,
        _ => return Err(NativeShapeError::ArgumentsNotString),
    };
    *slot = decoded;
    Ok(())
}

fn value_at_mut<'a>(root: &'a mut Value, path: &[PathPart]) -> Option<&'a mut Value> {
    let mut current = root;
    for part in path {
        current = match part {
            PathPart::Key(key) => current.as_object_mut()?.get_mut(*key)?,
            PathPart::Index(index) => current.as_array_mut()?.get_mut(*index)?,
        };
    }
    Some(current)
}
