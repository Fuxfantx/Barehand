//! The editable context transcript.
//!
//! The file is a JSON document shaped like `{"items": [...]}` (or a bare item array). Items are
//! kept as JSON values so an unknown field an external editor adds survives a load/save cycle.
//! Writers replace the file atomically, so a process watching it always sees a complete document.
//!
//! Item shapes this crate produces:
//!
//! * `{"type":"message","role":"system|developer|user|assistant","content":[...]}`
//! * `{"type":"function_call","call_id":"...","name":"shell","arguments":"{...}"}`
//! * `{"type":"function_call_output","call_id":"...","output":"..."}`
//!
//! Text, image and audio parts are `input_text`, `input_image` (the latter carrying a data URI and
//! a `detail` field) and `input_audio` (a data URI, format, name and optional local path). Tool
//! calls use the Responses-style top-level items because they are the
//! smallest shape that keeps tool call and result order explicit when a person reads the file.
//! Calls and results pair by `call_id`. Items are read and written as they are: there is no
//! upgrade or normalization of older transcript shapes. The file is printed with one tab per
//! indentation level.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::error::{Error, Result};
use crate::models::InputType;
use crate::paths::{atomic_write, read_utf8_no_bom};
use crate::prompt::{AUDIO_PART_EXAMPLE, IMAGE_PART_EXAMPLE, expand_prompt_for};

/// One loaded transcript file.
#[derive(Debug, Clone, PartialEq)]
pub struct TranscriptDocument {
    /// Items in send order.
    pub items: Vec<Value>,
    /// Unknown top-level keys of an object-wrapped document, preserved on save.
    pub extra: BTreeMap<String, Value>,
    /// Whether the source was a bare array (preserved on save) rather than an items object.
    pub bare: bool,
}

impl TranscriptDocument {
    /// A new wrapped document.
    pub fn new(items: Vec<Value>) -> Self {
        Self {
            items,
            extra: BTreeMap::new(),
            bare: false,
        }
    }
}

/// Load `path`, accepting `{"items":[...]}` or a bare array. Anything else is an error naming
/// the shape that is expected.
pub fn load(path: &Path) -> Result<TranscriptDocument> {
    let text = read_utf8_no_bom(path)?;
    parse_str(&text).map_err(|error| match error {
        Error::Invalid(message) => Error::invalid(format!("{}: {message}", path.display())),
        Error::Json { source, .. } => Error::json(path, source),
        other => other,
    })
}

/// Parse transcript text. The caller has already read the bytes; this makes unit tests and
/// in-memory merge logic independent of the filesystem.
pub fn parse_str(text: &str) -> Result<TranscriptDocument> {
    if text.as_bytes().starts_with(&[0xEF, 0xBB, 0xBF]) {
        return Err(Error::invalid(
            "the transcript starts with a UTF-8 byte-order mark; rewrite it without a BOM",
        ));
    }
    let value: Value = serde_json::from_str(text).map_err(|source| Error::Json {
        path: PathBuf::from("<transcript>"),
        source,
    })?;
    document_from_value(value).map_err(Error::invalid)
}

fn document_from_value(value: Value) -> std::result::Result<TranscriptDocument, String> {
    match value {
        Value::Array(items) => Ok(TranscriptDocument {
            items,
            extra: BTreeMap::new(),
            bare: true,
        }),
        Value::Object(map) => {
            let mut items = None;
            let mut extra = BTreeMap::new();
            for (key, value) in map {
                if key == "items" {
                    match value {
                        Value::Array(list) => items = Some(list),
                        _ => return Err("`items` must be an array of transcript items".into()),
                    }
                } else {
                    extra.insert(key, value);
                }
            }
            let Some(items) = items else {
                return Err("expected an item list: either a JSON array or an object with an `items` array".into());
            };
            Ok(TranscriptDocument {
                items,
                extra,
                bare: false,
            })
        }
        other => Err(format!(
            "expected an item list: either a JSON array or an object with an `items` array, found {}",
            type_name(&other)
        )),
    }
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

/// Encode a document in the canonical form with tab indentation and one trailing newline.
/// Indentation is file formatting only; provider requests contain structured JSON and never
/// include this whitespace.
pub fn encode(document: &TranscriptDocument) -> String {
    // The file format is fixed: tab indentation, sorted keys, one trailing newline. It is written
    // directly rather than through serde_json's pretty formatter, because the file is re-encoded on
    // every save and the generic path costs about a second per megabyte in Debug: it formats each
    // value into a tabbed buffer and then re-scans that buffer character by character, once per
    // nesting level, to re-indent it. Here every byte is written once, and string escaping goes
    // through serde_json's own escape table, so the emitted bytes are identical.
    let mut text = String::with_capacity(estimate_bytes(document));
    if document.bare {
        write_items(&mut text, &document.items, 1);
        text.push('\n');
        return text;
    }
    // Serde_json::Map writes keys in sorted order; `items` takes its place in that order.
    let mut fields: Vec<(&str, Option<&Value>)> = document
        .extra
        .iter()
        .map(|(key, value)| (key.as_str(), Some(value)))
        .collect();
    fields.push(("items", None));
    fields.sort_unstable_by(|a, b| a.0.cmp(b.0));
    text.push('{');
    for (index, (key, value)) in fields.iter().enumerate() {
        text.push_str(if index == 0 { "\n\t" } else { ",\n\t" });
        write_string(&mut text, key);
        text.push_str(": ");
        match value {
            // A member of the root object starts at depth 1; its own members are one level deeper.
            Some(value) => write_value(&mut text, value, 1),
            None => write_items(&mut text, &document.items, 2),
        }
    }
    text.push_str("\n}\n");
    text
}

/// The `items` array at `depth`, one element per line.
fn write_items(text: &mut String, items: &[Value], depth: usize) {
    if items.is_empty() {
        // serde_json keeps an empty container on one line.
        text.push_str("[]");
        return;
    }
    text.push('[');
    for (index, item) in items.iter().enumerate() {
        text.push_str(if index == 0 { "\n" } else { ",\n" });
        write_indent(text, depth);
        write_value(text, item, depth);
    }
    text.push('\n');
    write_indent(text, depth - 1);
    text.push(']');
}

/// One JSON value at `depth`, laid out as `PrettyFormatter::with_indent(b"\t")` lays it out:
/// objects and arrays open onto their own line, members are indented one level, and scalars are inline.
fn write_value(text: &mut String, value: &Value, depth: usize) {
    match value {
        Value::Object(map) if !map.is_empty() => {
            text.push('{');
            for (index, (key, member)) in map.iter().enumerate() {
                text.push_str(if index == 0 { "\n" } else { ",\n" });
                write_indent(text, depth + 1);
                write_string(text, key);
                text.push_str(": ");
                write_value(text, member, depth + 1);
            }
            text.push('\n');
            write_indent(text, depth);
            text.push('}');
        }
        Value::Array(list) if !list.is_empty() => {
            text.push('[');
            for (index, member) in list.iter().enumerate() {
                text.push_str(if index == 0 { "\n" } else { ",\n" });
                write_indent(text, depth + 1);
                write_value(text, member, depth + 1);
            }
            text.push('\n');
            write_indent(text, depth);
            text.push(']');
        }
        other => write_scalar(text, other),
    }
}

fn write_indent(text: &mut String, depth: usize) {
    for _ in 0..depth {
        text.push('\t');
    }
}

fn write_string(text: &mut String, raw: &str) {
    text.push('"');
    write_escaped(text, raw);
    text.push('"');
}

fn write_scalar(text: &mut String, value: &Value) {
    match value {
        Value::Null => text.push_str("null"),
        // serde_json's own rendering, so numbers keep their exact spelling.
        Value::Bool(_) | Value::Number(_) => text.push_str(&value.to_string()),
        Value::String(raw) => write_string(text, raw),
        // The containers reach here only when they are empty.
        Value::Object(_) => text.push_str("{}"),
        Value::Array(_) => text.push_str("[]"),
    }
}

/// Escape exactly as serde_json's formatter does: the two-character forms for the characters that
/// have them, and `\u00XX` (lower-case hex) for every other control character.
fn write_escaped(text: &mut String, raw: &str) {
    for character in raw.chars() {
        match character {
            '\x08' => text.push_str("\\b"),
            '\t' => text.push_str("\\t"),
            '\n' => text.push_str("\\n"),
            '\x0c' => text.push_str("\\f"),
            '\r' => text.push_str("\\r"),
            '"' => text.push_str("\\\""),
            '\\' => text.push_str("\\\\"),
            control if (control as u32) < 0x20 => {
                let code = control as u32;
                text.push_str("\\u00");
                for nibble in [code >> 4 & 0xF, code & 0xF] {
                    let digit = if nibble < 10 {
                        b'0' + nibble as u8
                    } else {
                        b'a' + (nibble - 10) as u8
                    };
                    text.push(char::from(digit));
                }
            }
            other => text.push(other),
        }
    }
}

/// A rough byte count for the destination, so the common case does not reallocate.
fn estimate_bytes(document: &TranscriptDocument) -> usize {
    let content: usize = document.items.iter().map(value_weight).sum::<usize>()
        + document.extra.values().map(value_weight).sum::<usize>();
    content.saturating_add(document.items.len() * 24)
}

fn value_weight(value: &Value) -> usize {
    match value {
        Value::Object(map) => map.values().map(value_weight).sum::<usize>() + map.len() * 12,
        Value::Array(list) => list.iter().map(value_weight).sum::<usize>() + list.len() * 8,
        Value::String(raw) => raw.len() + 2,
        _ => 8,
    }
}
/// Atomically save a document.
pub fn save(path: &Path, document: &TranscriptDocument) -> Result<()> {
    let text = encode(document);
    atomic_write(path, text.as_bytes()).map_err(|e| Error::io(path, e))
}

/// The text of a message-like item: for an array content, the `text` of every text part joined
/// with a newline; for a string content, the string itself; otherwise empty.
pub fn text_of(item: &Value) -> String {
    message_text(item).into_owned()
}

/// Like [`text_of`], but borrows the common string and single-text-part forms.
pub fn message_text(item: &Value) -> std::borrow::Cow<'_, str> {
    use std::borrow::Cow;
    match item.get("content") {
        Some(Value::String(text)) => Cow::Borrowed(text),
        Some(Value::Array(parts)) => {
            let mut texts = parts.iter().filter_map(text_part);
            let mut joined = Cow::Borrowed(texts.next().unwrap_or_default());
            for text in texts {
                let out = joined.to_mut();
                out.push('\n');
                out.push_str(text);
            }
            joined
        }
        _ => Cow::Borrowed(""),
    }
}

fn text_part(part: &Value) -> Option<&str> {
    let object = part.as_object()?;
    let kind = object.get("type").and_then(Value::as_str);
    if !matches!(kind, Some("text" | "input_text" | "output_text")) {
        return None;
    }
    object.get("text").and_then(Value::as_str)
}

/// True for an object with `"type":"message"` and the given role.
pub fn is_message(item: &Value, role: &str) -> bool {
    item.as_object().is_some_and(|o| {
        o.get("type").and_then(Value::as_str) == Some("message") && o.get("role").and_then(Value::as_str) == Some(role)
    })
}

/// The first system message's index and text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemEntry {
    /// Position in the item list.
    pub index: usize,
    /// Text of the first system message.
    pub text: String,
}

/// Find the first system entry; later ones are never inspected by the inspection rule.
pub fn first_system_entry(items: &[Value]) -> Option<SystemEntry> {
    items.iter().enumerate().find_map(|(index, item)| {
        if is_message(item, "system") {
            Some(SystemEntry {
                index,
                text: text_of(item),
            })
        } else {
            None
        }
    })
}

/// What the injection rule saw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SystemState {
    /// The first system entry has non-empty text; it is used verbatim.
    Present(String),
    /// A first system entry exists but its text is empty.
    Malformed,
    /// No system entry exists.
    Absent,
}

/// Classify the transcript's system prompt.
pub fn system_state(items: &[Value]) -> SystemState {
    match first_system_entry(items) {
        Some(entry) if !entry.text.trim().is_empty() => SystemState::Present(entry.text),
        Some(_) => SystemState::Malformed,
        None => SystemState::Absent,
    }
}

/// The text of every system message, joined with blank lines, in file order. Used as the system
/// prompt on the wire; the first entry's presence alone decides injection.
pub fn all_system_text(items: &[Value]) -> Option<String> {
    let mut parts = Vec::new();
    for item in items {
        if is_message(item, "system") {
            let text = text_of(item);
            if !text.trim().is_empty() {
                parts.push(text);
            }
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n\n"))
    }
}

/// The system prompt to use for a request. Only the first system entry is ever used, so a
/// transcript that somehow carries more than one can still never put two prompts on the wire.
pub fn system_prompt(items: &[Value]) -> Option<String> {
    first_system_entry(items)
        .map(|entry| entry.text)
        .filter(|text| !text.trim().is_empty())
}

/// Make the transcript's one system entry be exactly the prompt this model needs.
///
/// The system prompt is derived state, not editable content: its text depends on the transcript
/// path, the context window and the model's input type, and nothing else in the document may
/// change it. Every case the old marker tried to detect is the same case — *the file's system
/// entry is not what this model needs* — so it is handled by one rule instead of a fingerprint:
///
/// * no system entry (never injected, or deleted) — insert the generated one at the front;
/// * a system entry whose text differs (a different model's modality tier, a different context
///   window, an empty entry, or an accidental third-party rewrite) — replace its text in place;
/// * more than one system entry — keep the first and remove the rest.
///
/// The entry keeps its position, so a transcript that starts with something else still starts
/// with that something else. Nothing is merged: a stale or foreign prompt is discarded, never
/// concatenated with the correct one. Returns whether the document changed.
pub fn sync_system_prompt(
    items: &mut Vec<Value>,
    transcript_path: &Path,
    context_size: &str,
    input_type: InputType,
) -> bool {
    let path = std::path::absolute(transcript_path)
        .unwrap_or_else(|_| transcript_path.to_path_buf())
        .to_string_lossy()
        .into_owned();
    let desired = expand_prompt_for(&path, context_size, input_type);
    // Preserve the first prompt's position. Compact later duplicates in one
    // pass; removing each in turn shifts a long transcript quadratically.
    let mut first = None;
    let original_len = items.len();
    let mut index = 0;
    items.retain(|item| {
        if is_message(item, "system") {
            if first.is_some() {
                return false;
            }
            first = Some(index);
        }
        index += 1;
        true
    });
    let Some(index) = first else {
        items.insert(0, system_message(&desired));
        return true;
    };
    let item = &mut items[index];
    if message_text(item) == desired && item.as_object().is_some_and(|object| object.len() == 3) {
        return items.len() != original_len;
    }
    *item = system_message(&desired);
    true
}

/// A system message item.
pub fn system_message(text: &str) -> Value {
    json!({
        "type": "message",
        "role": "system",
        "content": [{"type": "input_text", "text": text}]
    })
}

/// Prefix for Barehand's own notices, distinct from provider and user content.
pub const NOTE_PREFIX: &str = "[BH]";

/// Present older notes consistently without rewriting the transcript or its wire prefix.
pub fn display_note(text: std::borrow::Cow<'_, str>) -> std::borrow::Cow<'_, str> {
    if let Some(body) = text.strip_prefix("[harness]") {
        format!("{NOTE_PREFIX}{body}").into()
    } else {
        text
    }
}

/// A developer/harness note.
pub fn developer_note(text: &str) -> Value {
    json!({
        "type": "message",
        "role": "developer",
        "content": [{"type": "input_text", "text": text}]
    })
}

/// A user message.
pub fn user_message(text: &str, images: &[(String, String)]) -> Value {
    user_message_with_audio(text, images, &[])
}

/// A user message with native image and audio content parts.
pub fn user_message_with_audio(text: &str, images: &[(String, String)], audios: &[Value]) -> Value {
    let parts = images
        .iter()
        .map(|(url, detail)| image_part(url, detail))
        .chain(audios.iter().cloned());
    user_message_with_parts(text, parts)
}

/// Move owned media values into the document without serializing their
/// (potentially multi-megabyte) data URIs through another JSON value.
pub fn user_message_with_parts(text: &str, parts: impl IntoIterator<Item = Value>) -> Value {
    let mut parts = parts.into_iter().peekable();
    let mut content = Vec::with_capacity(1 + parts.size_hint().0.min(128));
    if !text.is_empty() || parts.peek().is_none() {
        content.push(json!({"type": "input_text", "text": text}));
    }
    content.extend(parts);
    let mut message = json!({"type": "message", "role": "user"});
    message["content"] = Value::Array(content);
    message
}

/// True when the transcript has a first user message and it does not already carry a context block.
/// The caller uses this to avoid building the context at all on later turns.
pub fn first_user_needs_context(items: &[Value]) -> bool {
    items
        .iter()
        .find(|item| is_message(item, "user"))
        .is_some_and(|item| !message_text(item).contains("<context>"))
}

/// Prepend the one-time `<context>` block to the transcript's first user message. Returns false
/// when there is no user message or that message already carries the block, so the caller can
/// leave the document untouched and a resumed session does not receive the context twice.
pub fn prepend_first_user_context(items: &mut [Value], context: &str) -> bool {
    let Some(item) = items.iter_mut().find(|item| is_message(item, "user")) else {
        return false;
    };
    let prefix = format!("{}\n\n", context.trim_end());
    let Some(object) = item.as_object_mut() else {
        return false;
    };
    match object.get_mut("content") {
        Some(Value::Array(parts)) => {
            if let Some(part) = parts
                .iter_mut()
                .find(|part| part.get("type").and_then(Value::as_str) == Some("input_text"))
            {
                let existing = part.get("text").and_then(Value::as_str).unwrap_or("");
                if existing.contains("<context>") {
                    return false;
                }
                part["text"] = Value::String(format!("{prefix}{existing}"));
            } else {
                parts.insert(0, json!({"type": "input_text", "text": prefix}));
            }
            true
        }
        Some(Value::String(text)) => {
            if text.contains("<context>") {
                return false;
            }
            *text = format!("{prefix}{text}");
            true
        }
        _ => false,
    }
}

/// An image content part.
pub fn image_part(image_url: impl Into<String>, detail: &str) -> Value {
    let mut part = json!({"type": "input_image", "detail": detail});
    part["image_url"] = Value::String(image_url.into());
    part
}

/// An audio content part. The data URI is what the wire adapters send; the format, display name
/// and optional local path let an adapter that cannot carry audio degrade it to a file reference.
pub fn audio_part(audio_url: impl Into<String>, format: &str, name: &str, path: Option<&str>) -> Value {
    let mut part = json!({
        "type": "input_audio",
        "format": format,
        "name": name,
        "path": path,
    });
    part["audio_url"] = Value::String(audio_url.into());
    part
}

/// An assistant message.
pub fn assistant_message(text: &str) -> Value {
    json!({
        "type": "message",
        "role": "assistant",
        "content": [{"type": "output_text", "text": text}]
    })
}

/// A top-level function-call item.
pub fn function_call(call_id: &str, name: &str, arguments: &str) -> Value {
    json!({
        "type": "function_call",
        "call_id": call_id,
        "name": name,
        "arguments": arguments
    })
}

/// A top-level function-call output item.
pub fn function_call_output(call_id: &str, output: &str) -> Value {
    json!({
        "type": "function_call_output",
        "call_id": call_id,
        "output": output
    })
}

/// Visit image parts without copying their embedded (often multi-MB) data URLs.
pub fn image_parts(item: &Value) -> impl Iterator<Item = (&str, &str)> {
    item.get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|part| part.get("type").and_then(Value::as_str) == Some("input_image"))
        .filter_map(|part| {
            let url = part.get("image_url")?.as_str()?;
            let detail = part.get("detail").and_then(Value::as_str).unwrap_or("auto");
            Some((url, detail))
        })
}

pub fn images_of(item: &Value) -> Vec<(String, String)> {
    image_parts(item)
        .map(|(url, detail)| (url.into(), detail.into()))
        .collect()
}

/// Output text of a `function_call_output` item.
pub fn function_output_text(item: &Value) -> Option<&str> {
    let object = item.as_object()?;
    if object.get("type").and_then(Value::as_str) != Some("function_call_output") {
        return None;
    }
    match object.get("output") {
        Some(Value::String(text)) => Some(text),
        _ => None,
    }
}

/// Identical retention policy for manual trimming and the context-full retry.
pub fn trim_context(items: &mut Vec<Value>) -> Option<ContextTrim> {
    let tools = summarize_old_tool_calls(items, 3);
    let meters = prune_meter_notes(items);
    match (tools, meters) {
        (true, true) => Some(ContextTrim::Both),
        (true, false) => Some(ContextTrim::Tools),
        (false, true) => Some(ContextTrim::Meters),
        (false, false) => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContextTrim {
    Tools,
    Meters,
    Both,
}

/// Replace older tool-call details in the model transcript, never in the journal or UI. The
/// latest `keep_groups` tool-call groups stay verbatim; earlier calls keep only
/// `[summarized] <description>` as their command and `Exit <code>, see journal.jsonl` as their
/// output. Returns whether the transcript changed.
fn summarize_old_tool_calls(items: &mut [Value], keep_groups: usize) -> bool {
    // Work backwards over runs of calls to find a single cutoff. Outputs follow
    // their batch. Do not group unrelated turns by provider call id:
    // these can be reused, especially after a model switch or history import.
    let end = older_tool_prefix(items, keep_groups);
    let mut changed = false;
    for item in &mut items[..end] {
        let Some(object) = item.as_object_mut() else { continue };
        if !object.get("call_id").is_some_and(Value::is_string) {
            continue;
        }
        match object.get("type").and_then(Value::as_str) {
            Some("function_call") => changed |= summarize_call(object),
            Some("function_call_output") => changed |= summarize_output(object),
            _ => {}
        }
    }
    changed
}

/// The turn number of a developer message that is a per-turn meter note.
///
/// `meter_note` writes `<turn> Context ...`; requiring that shape keeps unrelated developer notes
/// out of the prune even when they happen to start with a bracketed number.
fn meter_note_turn(item: &Value) -> Option<u32> {
    if !is_message(item, "developer") {
        return None;
    }
    // Canonical developer messages contain one text part. Avoid copying the
    // full system prompt (potentially megabytes) just to check its prefix.
    let joined;
    let text = match item.get("content")? {
        Value::String(s) => s.as_str(),
        Value::Array(parts) if parts.len() == 1 => parts[0].get("text")?.as_str()?,
        _ => {
            joined = text_of(item);
            &joined
        }
    };
    let rest = text.trim_start().strip_prefix("[Turn ")?;
    let (number, rest) = rest.split_once(']')?;
    if number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    if !rest.starts_with(" Context ") {
        return None;
    }
    number.parse().ok()
}

/// Keep only the highest turn, breaking ties by position. Most documents have
/// at most one meter; avoid sorting, allocating, or touching the vector then.
fn prune_meter_notes(items: &mut Vec<Value>) -> bool {
    let mut newest = None;
    let mut multiple = false;
    for (index, item) in items.iter().enumerate() {
        if let Some(turn) = meter_note_turn(item) {
            multiple |= newest.is_some();
            newest = newest.max(Some((turn, index)));
        }
    }
    if let Some((_, keep)) = newest.filter(|_| multiple) {
        let mut index = 0;
        items.retain(|item| {
            let retain = index == keep || meter_note_turn(item).is_none();
            index += 1;
            retain
        });
    }
    multiple
}

/// One model turn can interleave tool calls with clock, reasoning and commentary items.
/// Only a batch of client results or a different message separates two such runs.
fn older_tool_prefix(items: &[Value], keep_recent: usize) -> usize {
    if keep_recent == 0 {
        return items.len();
    }
    let mut groups = 0;
    let mut end = items.len();
    let mut in_group = false;
    for (index, item) in items.iter().enumerate().rev() {
        if item.get("type").and_then(Value::as_str) == Some("function_call") {
            if !in_group {
                if groups == keep_recent {
                    return end;
                }
                groups += 1;
                in_group = true;
            }
            end = index;
        } else if in_group
            && !matches!(
                item["type"].as_str(),
                Some("reasoning_deadline" | "current_time_reminder" | "clock_call" | "clock_call_output" | "reasoning")
            )
            && !(item["role"] == "assistant" && item["phase"] == "commentary")
        {
            in_group = false;
        }
    }
    0
}

fn summarize_call(object: &mut serde_json::Map<String, Value>) -> bool {
    let old_arguments = object.get("arguments").and_then(Value::as_str).unwrap_or_default();
    let name = object.get("name").and_then(Value::as_str).unwrap_or("tool").trim();
    let parsed = serde_json::from_str::<Value>(old_arguments).ok();
    let description = parsed
        .as_ref()
        .and_then(|value| value.get("description"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|description| !description.is_empty())
        .unwrap_or(name);
    let summary = if description.starts_with("[summarized]") {
        description.to_owned()
    } else {
        format!("[summarized] {description}")
    };
    let arguments = match parsed {
        Some(Value::Object(mut arguments)) if arguments.contains_key("command") => {
            arguments.insert("command".into(), Value::String(summary));
            Value::Object(arguments)
        }
        _ => {
            let mut arguments = serde_json::Map::new();
            arguments.insert("description".into(), Value::String(summary));
            Value::Object(arguments)
        }
    };
    let text = arguments.to_string();
    if text == old_arguments {
        false
    } else {
        object.insert("arguments".into(), Value::String(text));
        true
    }
}

fn summarize_output(object: &mut serde_json::Map<String, Value>) -> bool {
    let old = object.get("output").and_then(Value::as_str).unwrap_or_default();
    let code = exit_code_of(old).unwrap_or(-1);
    let text = format!("Exit {code}, see journal.jsonl");
    if text == old {
        false
    } else {
        object.insert("output".into(), Value::String(text));
        true
    }
}

/// Only the terminal receipt is authoritative. Shell output may itself begin
/// with 'Exit ...', or contain old receipts copied from another command.
fn exit_code_of(output: &str) -> Option<i32> {
    let output = output.trim_end();
    let last = output.rsplit('\n').next()?;
    if let Some(receipt) = last.strip_prefix("[exit ").and_then(|s| s.strip_suffix(']')) {
        let code = receipt.split_once(',').map_or(receipt, |(code, _)| code);
        return code.trim().parse().ok();
    }
    let rest = output.strip_prefix("Exit ")?.trim();
    rest.strip_suffix(", see journal.jsonl")
        .unwrap_or(rest)
        .trim()
        .parse()
        .ok()
}

/// Unrounded estimate in quarter tokens. Cached prefixes and appended items must be
/// combined before rounding, otherwise every partial token is billed once per chunk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TokenEstimate(u64);

impl TokenEstimate {
    pub fn tokens(self) -> u64 {
        self.0.div_ceil(4)
    }
}

impl std::ops::Add for TokenEstimate {
    type Output = Self;

    fn add(self, other: Self) -> Self {
        Self(self.0.saturating_add(other.0))
    }
}

impl std::ops::AddAssign for TokenEstimate {
    fn add_assign(&mut self, other: Self) {
        *self = *self + other;
    }
}

pub fn estimate_tokens(items: &[Value]) -> u64 {
    token_estimate(items).tokens()
}

/// A rough context-size estimate used when a provider gives no usage numbers.
pub fn token_estimate(items: &[Value]) -> TokenEstimate {
    let mut chars = 0usize;
    for item in items {
        let Some(object) = item.as_object() else {
            continue;
        };
        match object.get("type").and_then(Value::as_str) {
            Some("message") => {
                chars += 16;
                if let Some(content) = object.get("content") {
                    match content {
                        Value::String(text) => chars += text.chars().count(),
                        Value::Array(parts) => {
                            for part in parts {
                                if let Some(text) = text_part(part) {
                                    chars += text.chars().count();
                                } else if matches!(
                                    part.get("type").and_then(Value::as_str),
                                    Some("input_image" | "input_audio")
                                ) {
                                    chars += 4 * 1_200;
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            Some("function_call") => {
                chars += 24;
                chars += object.get("name").and_then(Value::as_str).map(str::len).unwrap_or(0);
                chars += object
                    .get("arguments")
                    .and_then(Value::as_str)
                    .map(|s| s.chars().count())
                    .unwrap_or(0);
            }
            Some("function_call_output") => {
                chars += 24;
                chars += object
                    .get("output")
                    .and_then(Value::as_str)
                    .map(|s| s.chars().count())
                    .unwrap_or(0);
            }
            _ => chars += json_size(item),
        }
    }
    TokenEstimate(chars as u64)
}

// Unknown provider items can contain large opaque strings. Count their JSON bytes
// without allocating an extra copy of the serialized value.
fn json_size(item: &Value) -> usize {
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 += buf.len();
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut bytes = Count(0);
    serde_json::to_writer(&mut bytes, item).map_or(0, |()| bytes.0)
}

/// A short human line for the meter the framework appends after every turn.
pub fn meter_note(
    turn: u32,
    context_tokens: u64,
    context_window: u32,
    uncached_tokens: u64,
    output_tokens: u64,
    elapsed_secs: f64,
) -> String {
    format!(
        "[Turn {turn}] Context {} · Uncached {} · Out {} · Elapsed {}",
        context_percent(context_tokens, context_window),
        compact_tokens(uncached_tokens),
        compact_tokens(output_tokens),
        crate::time::clock(elapsed_secs.max(0.0).round() as u64)
    )
}

/// The share of the model's context window in use, as a whole percentage when possible and
/// otherwise one decimal (`20%`, `45.6%`). The context window is required before a turn runs.
fn context_percent(context_tokens: u64, context_window: u32) -> String {
    let window = u64::from(context_window.max(1));
    let percent = context_tokens as f64 * 100.0 / window as f64;
    let rounded = (percent * 10.0).round() / 10.0;
    if (rounded - rounded.round()).abs() < 1e-9 {
        format!("{rounded:.0}%")
    } else {
        format!("{rounded:.1}%")
    }
}

/// The highest `[Turn N]` meter note already in the transcript. A missing run counter must not
/// make the next turn repeat an earlier turn number in the meter.
pub fn last_meter_turn(items: &[Value]) -> u32 {
    items
        .iter()
        .filter(|item| is_message(item, "developer"))
        .filter_map(|item| {
            let text = text_of(item);
            let rest = text.trim_start().strip_prefix("[Turn ")?;
            let (number, _) = rest.split_once(']')?;
            if number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            number.parse().ok()
        })
        .max()
        .unwrap_or(0)
}

fn compact_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.2}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

/// The exact `{image_part}` expansion, exposed so a help screen can show it.
pub fn image_part_example() -> &'static str {
    IMAGE_PART_EXAMPLE
}

/// The exact `{audio_part}` expansion, exposed so a help screen can show it.
pub fn audio_part_example() -> &'static str {
    AUDIO_PART_EXAMPLE
}

#[cfg(test)]
mod tests {
    use super::*;
    // The reference implementation `encode` must keep matching, byte for byte.
    use serde::Serialize as _;
    use serde_json::ser::{PrettyFormatter, Serializer as JsonSerializer};

    #[test]
    fn twenty_thousand_turn_encoding_matches_tabbed_canonical_bytes() {
        let mut items = Vec::with_capacity(60_000);
        for turn in 0..20_000 {
            items.push(user_message(
                &format!("turn {turn}: \u{6f22}\u{5b57} \u{1f980} \"\n"),
                &[],
            ));
            items.push(assistant_message("a stable prefix"));
            items.push(developer_note("meter"));
        }
        items.push(json!({"type": "unknown", "extra": [true, null, {"z": 1.5}]}));
        let mut doc = TranscriptDocument::new(items);
        doc.extra.insert("aaa".into(), json!({"preserved": "before items"}));
        doc.extra.insert("zzz".into(), json!([1, 2, 3]));
        for bare in [false, true] {
            doc.bare = bare;
            let legacy = if bare {
                Value::Array(doc.items.clone())
            } else {
                let mut map = serde_json::Map::new();
                map.insert("items".into(), Value::Array(doc.items.clone()));
                for (key, value) in &doc.extra {
                    map.insert(key.clone(), value.clone());
                }
                Value::Object(map)
            };
            let mut bytes = Vec::new();
            let formatter = PrettyFormatter::with_indent(b"\t");
            let mut serializer = JsonSerializer::with_formatter(&mut bytes, formatter);
            legacy.serialize(&mut serializer).unwrap();
            let expected = format!("{}\n", String::from_utf8(bytes).unwrap());
            let encoded = encode(&doc);
            assert_eq!(encoded, expected, "canonical bytes must remain cache-stable");
            let decoded = parse_str(&encoded).unwrap();
            assert_eq!(decoded.items, doc.items);
            assert_eq!(decoded.bare, bare);
            if !bare {
                assert_eq!(decoded.extra, doc.extra);
            }
        }
    }

    #[test]
    fn token_estimates_are_independent_of_batch_boundaries() {
        let opaque = serde_json::json!({"type":"reasoning", "content":"\"中\n\t\\"});
        assert_eq!(json_size(&opaque), serde_json::to_vec(&opaque).unwrap().len());
        let items = [
            user_message("a", &[]),
            assistant_message("b"),
            opaque,
            function_call_output("id", "x"),
        ];
        let mut estimate = TokenEstimate::default();
        for (index, item) in items.iter().enumerate() {
            estimate += token_estimate(std::slice::from_ref(item));
            assert_eq!(estimate, token_estimate(&items[..=index]));
        }
        assert_eq!(estimate_tokens(&items[..2]), 9);
        assert!(matches!(message_text(&items[0]), std::borrow::Cow::Borrowed("a")));
    }

    #[test]
    fn token_estimate_preserves_unicode_text_and_image_costs() {
        let items = vec![
            user_message(
                "a\u{6f22}\u{1f980}",
                &[("data:image/png;base64,abc".into(), "auto".into())],
            ),
            function_call("1", "shell", "\u{6f22}\u{1f980}"),
            function_call_output("1", "ok"),
        ];
        assert_eq!(
            estimate_tokens(&items),
            (16u64 + 3 + 24 + 5 + 2 + 24 + 2).div_ceil(4) + 1_200
        );
    }

    #[test]
    fn the_turn_meter_is_a_compact_single_line() {
        assert_eq!(
            meter_note(4, 12_300, 100_000, 800, 120, 3.0),
            "[Turn 4] Context 12.3% · Uncached 800 · Out 120 · Elapsed 00:00:03"
        );
        assert_eq!(
            meter_note(1, 0, 100_000, 0, 0, 0.0),
            "[Turn 1] Context 0% · Uncached 0 · Out 0 · Elapsed 00:00:00"
        );
        assert_eq!(
            meter_note(2, 20_000, 100_000, 0, 0, 1.0),
            "[Turn 2] Context 20% · Uncached 0 · Out 0 · Elapsed 00:00:01"
        );
        assert_eq!(
            meter_note(3, 456, 1_000, 0, 0, 1.0),
            "[Turn 3] Context 45.6% · Uncached 0 · Out 0 · Elapsed 00:00:01"
        );
    }

    #[test]
    fn reused_provider_ids_do_not_protect_unrelated_older_calls() {
        let pair = [
            function_call("0", "shell", r#"{"command":"noop"}"#),
            function_call_output("0", "text\n[exit 1, 0.1s]"),
        ];
        let mut items = [pair.clone(), pair.clone()].concat();
        assert!(summarize_old_tool_calls(&mut items, 1));
        assert_eq!(items[1]["output"], "Exit 1, see journal.jsonl");
        assert_eq!(&items[2..], &pair);
        assert!(!summarize_old_tool_calls(&mut items, 1));
    }

    #[test]
    fn trim_only_trusts_complete_numeric_exit_receipts() {
        assert_eq!(exit_code_of("Exit 0, cited\n[exit -17, 0.1s]\r\n"), Some(-17));
        assert_eq!(exit_code_of("Exit 7, see journal.jsonl"), Some(7));
        assert_eq!(exit_code_of("[exit 0, 0.1s]\nmore text"), None);
        assert_eq!(exit_code_of("Exit success, see journal.jsonl"), None);
        assert_eq!(exit_code_of("[exit unknown, 0.0s]"), None);
    }

    #[test]
    fn trim_keeps_all_calls_in_the_latest_responses_batch() {
        let mut items = vec![
            function_call("early", "shell", "{}"),
            function_call_output("early", "earlier"),
            function_call("a", "sleep", "{}"),
            json!({"type":"clock_call","call_id":"t"}),
            json!({"type":"clock_call_output","call_id":"t"}),
            json!({"type":"current_time_reminder"}),
            json!({"type":"message","role":"assistant","phase":"commentary"}),
            function_call("b", "shell", "{}"),
            function_call_output("a", "first"),
            function_call_output("b", "second"),
        ];
        let last = items[2..].to_vec();
        assert!(summarize_old_tool_calls(&mut items, 1));
        assert_eq!(&items[2..], last);
        assert!(items[1]["output"].as_str().unwrap().contains("journal"));
    }

    #[test]
    fn older_tool_groups_are_summarized_and_the_latest_three_stay_verbatim() {
        let mut items = vec![
            user_message("go", &[]),
            function_call("c1", "shell", r#"{"command":"echo one","description":"First command"}"#),
            function_call("m1", "mcp_echo", r#"{"description":"Remote lookup","query":"x"}"#),
            function_call_output("c1", "one\n[exit 0, 0.1s]"),
            function_call_output("m1", "raw remote result"),
            function_call(
                "c2",
                "shell",
                r#"{"command":"echo two","description":"Second command"}"#,
            ),
            function_call_output("c2", "two\n[exit 2, 0.2s]"),
            function_call(
                "c3",
                "shell",
                r#"{"command":"echo three","description":"Third command"}"#,
            ),
            function_call_output("c3", "three\n[exit 3, 0.3s]"),
            function_call(
                "c4",
                "shell",
                r#"{"command":"echo four","description":"Fourth command"}"#,
            ),
            function_call(
                "c5",
                "shell",
                r#"{"command":"echo five","description":"Fifth command"}"#,
            ),
            function_call_output("c4", "four\n[exit 4, 0.4s]"),
            function_call_output("c5", "five\n[exit 5, 0.5s]"),
        ];
        assert!(summarize_old_tool_calls(&mut items, 3));
        let first: Value = serde_json::from_str(items[1]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(first["command"], "[summarized] First command");
        assert_eq!(first["description"], "First command");
        assert_eq!(items[3]["output"], "Exit 0, see journal.jsonl");
        let remote: Value = serde_json::from_str(items[2]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(remote["description"], "[summarized] Remote lookup");
        assert_eq!(items[4]["output"], "Exit -1, see journal.jsonl");
        // The latest three groups (c2, c3, c4+c5) remain exactly as they were.
        assert!(items[5]["arguments"].as_str().unwrap().contains("echo two"));
        assert_eq!(items[6]["output"], "two\n[exit 2, 0.2s]");
        assert_eq!(items[8]["output"], "three\n[exit 3, 0.3s]");
        assert_eq!(items[11]["output"], "four\n[exit 4, 0.4s]");
        assert_eq!(items[12]["output"], "five\n[exit 5, 0.5s]");
        // A second pass has nothing left to change.
        assert!(!summarize_old_tool_calls(&mut items, 3));
    }

    #[test]
    fn the_first_user_context_is_prepended_only_once() {
        let mut items = vec![
            system_message("prompt"),
            developer_note("note"),
            user_message("first", &[]),
            user_message("second", &[]),
        ];
        assert!(prepend_first_user_context(
            &mut items,
            "<context>\n<environment>\ncwd: C:\\work\n</environment>\n</context>"
        ));
        let first = items.iter().find(|item| is_message(item, "user")).unwrap();
        assert!(text_of(first).starts_with("<context>"));
        assert!(text_of(first).ends_with("first"));
        let all_text = items
            .iter()
            .filter(|item| is_message(item, "user"))
            .map(text_of)
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(all_text.matches("<context>").count(), 1);
        assert!(!prepend_first_user_context(&mut items, "<context>again</context>"));
    }

    #[test]
    fn a_context_without_a_user_message_is_not_injected() {
        let mut items = vec![system_message("prompt")];
        assert!(!prepend_first_user_context(&mut items, "<context />"));
        assert_eq!(items.len(), 1);
    }

    fn sync(items: &mut Vec<Value>, context: &str, input_type: InputType) -> bool {
        sync_system_prompt(items, Path::new(r"C:\x\transcript.json"), context, input_type)
    }

    #[test]
    fn sync_repairs_legacy_wording_and_removes_the_old_suffix_once() {
        let mut items = Vec::new();
        sync(&mut items, "128K", InputType::Text);
        let prompt = system_prompt(&items).unwrap();
        assert!(prompt.contains("executes your tool calls"));
        assert!(prompt.ends_with("To finalize, reply with the deliverable and where, without calling a tool."));
        let legacy = prompt.replace("executes your", "execute your") + "\n\nExtra instructions.";
        let expected = items.clone();
        items[0] = system_message(&legacy);
        assert!(sync(&mut items, "128K", InputType::Text));
        assert_eq!(items, expected);
        assert!(!sync(&mut items, "128K", InputType::Text));
    }

    #[test]
    fn a_missing_prompt_is_injected_and_then_left_alone() {
        let mut items = vec![user_message("hello", &[])];
        assert!(sync(&mut items, "128K", InputType::Text));
        let text = first_system_entry(&items).unwrap().text;
        assert!(text.contains("minimal loop sends you the conversation"));
        assert!(!text.contains("input_image"));
        assert!(!sync(&mut items, "128K", InputType::Text));
    }

    #[test]
    fn the_prompt_follows_the_models_modalities_and_context_window() {
        let mut items = vec![user_message("hi", &[])];
        assert!(sync(&mut items, "128K", InputType::TextImages));
        assert!(first_system_entry(&items).unwrap().text.contains("input_image"));
        assert!(!first_system_entry(&items).unwrap().text.contains("input_audio"));

        assert!(sync(&mut items, "128K", InputType::Full));
        let text = first_system_entry(&items).unwrap().text;
        assert!(text.contains("input_image"));
        assert!(text.contains("input_audio"));
        assert!(!sync(&mut items, "128K", InputType::Full));

        assert!(sync(&mut items, "1M", InputType::Full));
        assert!(first_system_entry(&items).unwrap().text.contains("Context 1M,"));

        assert!(sync(&mut items, "1M", InputType::Text));
        let text = first_system_entry(&items).unwrap().text;
        assert!(!text.contains("input_image"));
        assert!(!text.contains("input_audio"));
    }

    #[test]
    fn a_foreign_or_edited_prompt_is_replaced_not_merged() {
        let mut items = vec![system_message("my edited prompt"), user_message("hi", &[])];
        assert!(sync(&mut items, "128K", InputType::Text));
        assert_eq!(items.len(), 2);
        let text = first_system_entry(&items).unwrap().text;
        assert!(text.starts_with("You are an agent inside Barehand"));
        assert!(!text.contains("my edited prompt"));
    }

    #[test]
    fn a_second_system_entry_is_removed_so_only_one_prompt_remains() {
        let mut items = vec![
            user_message("hello", &[]),
            system_message("stale prompt"),
            user_message("middle", &[]),
            system_message("intruder"),
        ];
        assert!(sync(&mut items, "128K", InputType::Text));
        let systems = items.iter().filter(|item| is_message(item, "system")).count();
        assert_eq!(systems, 1);
        // The surviving entry stays where the first one was.
        assert_eq!(first_system_entry(&items).unwrap().index, 1);
        assert!(text_of(&items[1]).starts_with("You are an agent inside Barehand"));
        assert_eq!(items.len(), 3);
    }

    #[test]
    fn media_values_are_moved_not_reserialized() {
        let uri = "x".repeat(1_048_576);
        let address = uri.as_ptr();
        let media = image_part(uri, "auto");
        let user = user_message_with_parts("", [media]);
        assert_eq!(user["content"][0]["image_url"].as_str().unwrap().as_ptr(), address);
        assert_eq!(user["content"].as_array().unwrap().len(), 1);
        assert_eq!(user_message_with_parts("", []), user_message("", &[]));
    }

    #[test]
    fn duplicate_prompts_do_not_disturb_a_long_edited_transcript() {
        let mut items: Vec<_> = (0..20_001)
            .flat_map(|i| [user_message(&i.to_string(), &[]), system_message("old")])
            .collect();
        assert!(sync(&mut items, "128K", InputType::Text));
        assert_eq!(items.len(), 20_002);
        assert!(is_message(&items[1], "system"));
        assert_eq!(text_of(items.last().unwrap()), "20000");
        assert!(!sync(&mut items, "128K", InputType::Text));
    }

    #[test]
    fn a_stale_marker_field_is_dropped() {
        let mut items = vec![user_message("hi", &[])];
        assert!(sync(&mut items, "128K", InputType::Text));
        items[0]["barehand_prompt"] = json!({"version": 1, "input_type": "text", "hash": "0"});
        assert!(sync(&mut items, "128K", InputType::Text));
        assert!(items[0].get("barehand_prompt").is_none());
    }

    #[test]
    fn developer_notes_are_not_system_prompts() {
        let items = vec![developer_note("not a prompt"), user_message("hi", &[])];
        assert_eq!(system_state(&items), SystemState::Absent);
    }

    #[test]
    fn load_accepts_both_shapes_and_preserves_extra_keys() {
        let wrapped: Value = serde_json::from_str(r#"{"items":[],"model":"x","n":3}"#).unwrap();
        let doc = document_from_value(wrapped).unwrap();
        assert_eq!(doc.extra.len(), 2);
        assert!(!doc.bare);
        let bare: Value = serde_json::from_str(r#"[]"#).unwrap();
        assert!(document_from_value(bare).unwrap().bare);
        assert!(document_from_value(json!({"model":"x"})).is_err());
        assert!(document_from_value(json!({"items":5})).is_err());
    }

    #[test]
    fn text_of_joins_parts_and_handles_strings() {
        let item = user_message("a", &[]);
        assert_eq!(text_of(&item), "a");
        let item = json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"one"},{"type":"input_image","image_url":"data:x"},{"type":"output_text","text":"two"}]});
        assert_eq!(text_of(&item), "one\ntwo");
        let item = json!({"type":"message","role":"user","content":"plain"});
        assert_eq!(text_of(&item), "plain");
    }

    #[test]
    fn images_are_extracted() {
        let item = user_message("see", &[("data:image/png;base64,AAAA".into(), "auto".into())]);
        assert_eq!(images_of(&item).len(), 1);
        assert_eq!(images_of(&item)[0].0, "data:image/png;base64,AAAA");
    }

    #[test]
    fn token_estimate_is_positive_and_monotonic() {
        let a = estimate_tokens(&[user_message("hello", &[])]);
        let b = estimate_tokens(&[user_message("hello", &[]), assistant_message(&"x".repeat(400))]);
        assert!(a > 0);
        assert!(b > a);
    }

    #[test]
    fn the_last_meter_turn_is_recovered_from_developer_notes_only() {
        let items = vec![
            developer_note("[Turn 3] Context 20% · Uncached 1.0k · Out 5 · Elapsed 0:01"),
            developer_note("[Turn 7] Context 40% · Uncached 2.0k · Out 8 · Elapsed 0:02"),
            user_message("[Turn 99] not a meter note", &[]),
            developer_note("[Turn later] malformed"),
        ];
        assert_eq!(last_meter_turn(&items), 7);
        assert_eq!(last_meter_turn(&[user_message("hello", &[])]), 0);
    }

    #[test]
    fn pruning_meter_notes_keeps_only_the_latest_turn() {
        let mut items = vec![
            user_message("hello", &[]),
            developer_note("[Turn 1] Context 10% · Uncached 100 · Out 5 · Elapsed 0:01"),
            developer_note("[Turn 3] Context 30% · Uncached 100 · Out 5 · Elapsed 0:01"),
            developer_note("ordinary developer note"),
            developer_note("[Turn 2] Context 20% · Uncached 100 · Out 5 · Elapsed 0:01"),
            developer_note("[Turn 4] Context 40% · Uncached 100 · Out 5 · Elapsed 0:01"),
            developer_note("[Turn 99] unrelated bracketed note"),
            user_message("still here", &[]),
        ];
        assert!(prune_meter_notes(&mut items));
        assert!(!prune_meter_notes(&mut items));
        let meters: Vec<_> = items
            .iter()
            .filter(|item| meter_note_turn(item).is_some())
            .map(text_of)
            .collect();
        assert_eq!(meters.len(), 1);
        assert!(meters[0].starts_with("[Turn 4] "));
        assert!(items.iter().any(|item| text_of(item) == "ordinary developer note"));
        assert!(
            items
                .iter()
                .any(|item| text_of(item) == "[Turn 99] unrelated bracketed note")
        );
        assert_eq!(items.iter().filter(|item| is_message(item, "user")).count(), 2);
        let mut no_meters = vec![user_message("hi", &[])];
        assert!(!prune_meter_notes(&mut no_meters));
    }

    #[test]
    fn tool_outputs_keep_their_call_id() {
        let doc = TranscriptDocument::new(vec![
            user_message("hi", &[]),
            function_call("server-call-1", "shell", "{}"),
            function_call_output("server-call-1", "ok"),
        ]);
        assert_eq!(doc.items[0]["type"], "message");
        assert_eq!(doc.items[0]["content"][0]["type"], "input_text");
        assert_eq!(doc.items[1]["call_id"], "server-call-1");
        assert_eq!(doc.items[2]["call_id"], "server-call-1");
        assert_eq!(doc.items[2]["type"], "function_call_output");

        let parsed = parse_str(
            r#"{"items":[
                {"type":"function_call","call_id":"old","name":"shell","arguments":"{}"},
                {"type":"function_call_output","call_id":"old","output":"kept"}
            ]}"#,
        )
        .unwrap();
        assert_eq!(parsed.items[0]["call_id"], "old");
        assert_eq!(parsed.items[1]["call_id"], "old");
        assert_eq!(parsed.items[1]["output"], "kept");
    }

    #[test]
    fn older_or_compact_items_are_not_normalized_on_load() {
        let parsed = parse_str(
            r#"{"items":[
                {"role":"user","content":"hi"},
                {"arguments":"{}"},
                {"name":"mcp_echo","arguments":"{}"},
                {"output":"ok"},
                {"output":"second"}
            ]}"#,
        )
        .unwrap();
        assert_eq!(parsed.items.len(), 5);
        assert_eq!(
            parsed.items,
            vec![
                json!({"role": "user", "content": "hi"}),
                json!({"arguments": "{}"}),
                json!({"name": "mcp_echo", "arguments": "{}"}),
                json!({"output": "ok"}),
                json!({"output": "second"}),
            ]
        );
        assert!(parsed.items.iter().all(|item| item.get("type").is_none()));
    }

    #[test]
    fn summarize_protects_outputs_by_call_id_not_by_position() {
        let mut items = vec![
            function_call("c1", "shell", r#"{"command":"echo one","description":"First"}"#),
            function_call("c2", "shell", r#"{"command":"echo two","description":"Second"}"#),
            function_call_output("c2", "two\n[exit 2, 0.2s]"),
            function_call_output("c1", "one\n[exit 0, 0.1s]"),
            function_call("c3", "shell", r#"{"command":"echo three","description":"Third"}"#),
            function_call_output("c3", "three\n[exit 3, 0.3s]"),
            function_call("c4", "shell", r#"{"command":"echo four","description":"Fourth"}"#),
            function_call_output("c4", "four\n[exit 4, 0.4s]"),
        ];
        assert!(summarize_old_tool_calls(&mut items, 2));
        // c1 and c2 are older; their outputs are matched by id even though they are out of order.
        assert_eq!(items[2]["call_id"], "c2");
        assert_eq!(items[2]["output"], "Exit 2, see journal.jsonl");
        assert_eq!(items[3]["call_id"], "c1");
        assert_eq!(items[3]["output"], "Exit 0, see journal.jsonl");
        // c3 and c4 are the latest two groups and stay verbatim.
        assert_eq!(items[5]["output"], "three\n[exit 3, 0.3s]");
        assert_eq!(items[7]["output"], "four\n[exit 4, 0.4s]");
    }

    #[test]
    fn encode_uses_tabs() {
        let doc = TranscriptDocument::new(vec![user_message("hi", &[])]);
        let encoded = encode(&doc);
        assert!(encoded.starts_with("{\n\t\"items\": [\n\t\t{\n"));
        assert!(!encoded.lines().any(|line| line.starts_with("  ")));
    }
}
