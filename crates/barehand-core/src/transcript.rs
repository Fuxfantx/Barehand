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

mod alignment;
pub use alignment::MessagePairs;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::CancelToken;
use crate::config::TokenEstimation;
use crate::error::{Error, Result};
use crate::models::InputType;
use crate::paths::{atomic_write, read_utf8_no_bom};
use crate::prompt::expand_prompt_for;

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
    let mut text = String::with_capacity(estimate_bytes(document));
    if document.bare {
        write_items(&mut text, &document.items, 1);
        text.push('\n');
        return text;
    }
    // Merge the reserved key into the already sorted extension fields without a scratch Vec.
    use std::ops::Bound::{Excluded, Unbounded};
    let before = document.extra.range::<str, _>((Unbounded, Excluded("items")));
    let after = document.extra.range::<str, _>((Excluded("items"), Unbounded));
    let fields = before
        .map(|(k, v)| (k.as_str(), Some(v)))
        .chain([("items", None)])
        .chain(after.map(|(k, v)| (k.as_str(), Some(v))));
    text.push('{');
    for (index, (key, value)) in fields.enumerate() {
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
        Value::Array(list) => write_items(text, list, depth + 1),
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
        Value::Bool(value) => text.push_str(if *value { "true" } else { "false" }),
        Value::Number(number) => write!(text, "{number}").unwrap(),
        Value::String(raw) => write_string(text, raw),
        // The containers reach here only when they are empty.
        Value::Object(_) => text.push_str("{}"),
        Value::Array(_) => text.push_str("[]"),
    }
}

/// Escape exactly as serde_json's formatter does: the two-character forms for the characters that
/// have them, and `\u00XX` (lower-case hex) for every other control character.
fn write_escaped(text: &mut String, raw: &str) {
    // Only ASCII bytes need escaping. Copy the UTF-8 runs between them in bulk.
    let mut start = 0;
    for (i, byte) in raw.bytes().enumerate() {
        if byte >= b' ' && byte != b'"' && byte != b'\\' {
            continue;
        }
        text.push_str(&raw[start..i]);
        match byte {
            8 => text.push_str("\\b"),
            b'\t' => text.push_str("\\t"),
            b'\n' => text.push_str("\\n"),
            12 => text.push_str("\\f"),
            b'\r' => text.push_str("\\r"),
            b'"' => text.push_str("\\\""),
            b'\\' => text.push_str("\\\\"),
            _ => write!(text, "\\u00{byte:02x}").unwrap(),
        }
        start = i + 1;
    }
    text.push_str(&raw[start..]);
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

/// Non-empty system messages in wire order, separated by blank lines.
pub fn all_system_text(items: &[Value]) -> Option<String> {
    let mut parts = items
        .iter()
        .filter(|item| is_message(item, "system"))
        .map(message_text)
        .filter(|text| !text.trim().is_empty());
    let mut text = parts.next()?.into_owned();
    for part in parts {
        text.push_str("\n\n");
        text.push_str(&part);
    }
    Some(text)
}

/// Replace the first system message in place, or insert one at the front.
/// Remove duplicate prompts and report whether the transcript changed.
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
    if item.as_object().is_some_and(|object| object.len() == 3)
        && let Some([part]) = item["content"].as_array().map(Vec::as_slice)
        && part.as_object().is_some_and(|obj| obj.len() == 2)
        && part["type"] == "input_text"
        && part["text"] == desired
    {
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

/// Keep the latest `keep_groups` batches verbatim. Older calls retain their description
/// and terminal receipt in the model transcript; the journal and UI are unchanged.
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

/// Only generated meter lines participate in turn recovery and destructive pruning.
fn meter_note_turn(item: &Value) -> Option<u32> {
    if !is_message(item, "developer") {
        return None;
    }
    let text = message_text(item);
    let (number, fields) = text.trim().strip_prefix("[Turn ")?.split_once("] Context ")?;
    // Old sessions also used a bare compact count and mm:ss clocks.
    if !digits(number) || !(meter_fields(fields, true) || token_count(fields, true)) {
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

const JOURNAL_HINT: &str = " see journal.jsonl";

fn summarize_output(object: &mut serde_json::Map<String, Value>) -> bool {
    let old = object.get("output").and_then(Value::as_str).unwrap_or_default();
    let output = old.trim_end();
    let body = output.strip_suffix(JOURNAL_HINT).unwrap_or(output);
    let text = if let Some(receipt) = exit_receipt(body) {
        if old.strip_suffix(JOURNAL_HINT) == Some(receipt) {
            return false;
        }
        let mut text = format!("{receipt}{JOURNAL_HINT}");
        if let Some(space) = receipt.find(" tok,") {
            text.remove(space);
        }
        text
    } else {
        let legacy = body.strip_suffix(',').unwrap_or(body);
        match legacy.strip_prefix("Exit ").and_then(|code| code.parse::<i32>().ok()) {
            Some(code) => format!("[exit {code}]{JOURNAL_HINT}"),
            None => format!("[exit unknown]{JOURNAL_HINT}"),
        }
    };
    object.insert("output".into(), Value::String(text));
    true
}

/// Only keep a terminal receipt, never arbitrary command output between brackets.
/// Older shells omitted the count or separated it from `tok`.
fn exit_receipt(output: &str) -> Option<&str> {
    // Bound even a malformed, zero-padded number in an edited transcript.
    let line = output.rsplit('\n').next().filter(|line| line.len() <= 80)?;
    let fields = line.strip_prefix("[exit ")?.strip_suffix(']')?;
    let mut parts = fields.split(", ");
    let code = parts.next()?;
    if code != "unknown" {
        code.parse::<i32>().ok()?;
    }
    let Some(field) = parts.next() else { return Some(line) };
    let time = if let Some(time) = parts.next() {
        let count = field.strip_suffix("tok")?;
        count.strip_suffix(' ').unwrap_or(count).parse::<u64>().ok()?;
        time
    } else {
        field
    };
    let (seconds, tenth) = time.strip_suffix('s')?.split_once('.')?;
    seconds.parse::<u64>().ok()?;
    (matches!(tenth.as_bytes(), [b'0'..=b'9']) && parts.next().is_none()).then_some(line)
}

/// Unrounded estimate in quarter tokens. Cached prefixes and appended items must be
/// combined before rounding, otherwise each chunk rounds its own partial token up.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct TokenEstimate(u64);

impl TokenEstimate {
    pub const fn whole(tokens: u64) -> Self {
        Self(tokens.saturating_mul(4))
    }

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

const TOOL_FRAME: TokenEstimate = TokenEstimate::whole(6);

impl TokenEstimation {
    /// Overlap the first index build with transcript I/O. Counting also works without this hint.
    pub fn prewarm(self) {
        if self == Self::Typical {
            crate::o200k::prewarm();
        }
    }

    pub fn text(self, text: &str) -> TokenEstimate {
        match self {
            Self::Fast => TokenEstimate(text.chars().count() as u64),
            Self::Typical => TokenEstimate::whole(crate::o200k::count(text)),
        }
    }

    /// Report the complete output item (framing, text and receipt) in one encoding pass.
    pub fn append_exit(self, text: &mut String, code: Option<i32>, elapsed: std::time::Duration) {
        text.reserve(40);
        text.push_str("[exit ");
        if let Some(code) = code {
            write!(text, "{code}").unwrap();
        } else {
            text.push_str("unknown");
        }
        text.push_str(", ");
        let at = text.len();
        let seconds = elapsed.as_secs_f64();
        write!(text, "0tok, {seconds:.1}s]").unwrap();
        let base = TOOL_FRAME
            + match self {
                Self::Fast => self.text(text),
                Self::Typical => TokenEstimate::whole(crate::o200k::encode_len(text)),
            };
        let mut total = base.tokens();
        loop {
            let extra_digits = u64::from(total.ilog10());
            let extra = match self {
                Self::Fast => TokenEstimate(extra_digits),
                // Each group of up to three ASCII digits is a single o200k token.
                Self::Typical => TokenEstimate::whole(extra_digits / 3),
            };
            let next = (base + extra).tokens();
            if total == next {
                break;
            }
            total = next;
        }
        text.replace_range(at..=at, &total.to_string());
        if self == Self::Typical {
            crate::o200k::remember(text, total - TOOL_FRAME.tokens());
        }
    }

    /// Approximate bytes to encode, not bytes on disk. A large data URI has a
    /// fixed media allowance and should not spin up an entire pool of counters.
    pub fn encoding_bytes(self, items: &[Value]) -> usize {
        if self == Self::Fast {
            return 0;
        }
        items
            .iter()
            .map(|item| match item["type"].as_str() {
                Some("message") => match &item["content"] {
                    Value::String(text) => text.len(),
                    Value::Array(parts) => parts.iter().filter_map(text_part).map(str::len).sum(),
                    _ => 0,
                },
                Some("function_call") => ["name", "arguments"]
                    .into_iter()
                    .filter_map(|key| item[key].as_str())
                    .map(str::len)
                    .sum(),
                Some("function_call_output") => item["output"].as_str().map_or(0, str::len),
                _ => value_weight(item),
            })
            .sum()
    }

    fn lanes(self, items: &[Value]) -> usize {
        if items.len() < 4 {
            1
        } else {
            self.encoding_bytes(items) / crate::o200k::LANE_BYTES
        }
    }

    pub fn items(self, items: &[Value]) -> TokenEstimate {
        let count = |slice: &[Value]| {
            slice
                .iter()
                .fold(TokenEstimate::default(), |sum, item| sum + self.item(item))
        };
        let lanes = self.lanes(items);
        if lanes < 2 {
            return count(items);
        }
        // The runtime needs one subtotal per lane, not an estimate vector per item.
        crate::o200k::partition(items.len(), lanes, Some, |range| count(&items[range]))
            .into_iter()
            .fold(TokenEstimate::default(), std::ops::Add::add)
    }

    /// Preserve transcript order and fractional charges. Small appends and Fast stay lazy.
    pub fn item_estimates<'a>(
        self,
        items: &'a [Value],
        cancel: Option<&'a CancelToken>,
    ) -> impl Iterator<Item = TokenEstimate> + 'a {
        let running = move || !cancel.is_some_and(CancelToken::is_cancelled);
        let lanes = if running() { self.lanes(items) } else { 0 };
        let batches = if lanes >= 2 {
            crate::o200k::partition(items.len(), lanes, Some, |range| {
                items[range]
                    .iter()
                    .take_while(|_| running())
                    .map(|item| self.item(item))
                    .collect::<Vec<_>>()
            })
        } else {
            Vec::new()
        };
        let mut ready = batches.into_iter().flatten();
        items
            .iter()
            .take_while(move |_| running())
            .map(move |item| ready.next().unwrap_or_else(|| self.item(item)))
    }

    /// Count text with the selected method. Framing and media allowances are
    /// independent of the text encoder and stay comparable across providers.
    pub fn item(self, item: &Value) -> TokenEstimate {
        let Some(object) = item.as_object() else {
            return TokenEstimate::default();
        };
        let field = |key: &str| object.get(key).and_then(Value::as_str).unwrap_or_default();
        match field("type") {
            "message" => {
                let mut cost = TokenEstimate::whole(4);
                match object.get("content") {
                    Some(Value::String(text)) => cost += self.text(text),
                    Some(Value::Array(parts)) => {
                        for part in parts {
                            if let Some(text) = text_part(part) {
                                cost += self.text(text);
                            } else if matches!(
                                part.get("type").and_then(Value::as_str),
                                Some("input_image" | "input_audio")
                            ) {
                                cost += TokenEstimate::whole(1_200);
                            }
                        }
                    }
                    _ => {}
                }
                cost
            }
            "function_call" => {
                let name = field("name");
                let name_cost = match self {
                    Self::Fast => TokenEstimate(name.len() as u64),
                    Self::Typical => self.text(name),
                };
                TOOL_FRAME + name_cost + self.text(field("arguments"))
            }
            "function_call_output" => TOOL_FRAME + self.text(field("output")),
            _ => match self {
                Self::Fast => TokenEstimate(json_size(item) as u64),
                Self::Typical => self.text(&item.to_string()),
            },
        }
    }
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

pub enum MeterKind {
    Turn(u32),
    Reminder,
}

pub const PROGRESS_REMINDER: &str =
    "If work remains, briefly update the user on your findings and next steps; give the final answer otherwise.";

/// Uncached input spans the last reminder interval or the entire turn; output and time are turn totals.
pub fn meter_note(
    kind: MeterKind,
    context_tokens: u64,
    context_window: u32,
    uncached_tokens: u64,
    output_tokens: u64,
    elapsed_secs: f64,
) -> String {
    let mut note = String::with_capacity(
        80 + match kind {
            MeterKind::Turn(_) => 0,
            MeterKind::Reminder => PROGRESS_REMINDER.len() + 1,
        },
    );
    match kind {
        MeterKind::Turn(turn) => write!(note, "[Turn {turn}]").unwrap(),
        MeterKind::Reminder => note.push_str("[Reminder]"),
    }
    let percent = context_tokens as f64 * 100.0 / f64::from(context_window.max(1));
    let rounded = (percent * 10.0).round() / 10.0;
    write!(
        note,
        " Context {rounded}% · Uncached {} · Out {} · Elapsed {}",
        compact_tokens(uncached_tokens),
        compact_tokens(output_tokens),
        crate::time::clock(elapsed_secs.max(0.0).round() as u64)
    )
    .unwrap();
    if matches!(kind, MeterKind::Reminder) {
        note.push('\n');
        note.push_str(PROGRESS_REMINDER);
    }
    note
}

/// Retain the exact snapshot, including its original rounding and elapsed time.
pub fn strip_progress_instruction(text: &mut String) -> bool {
    if !is_progress_reminder(text) {
        return false;
    }
    text.truncate(text.len() - 1 - PROGRESS_REMINDER.len());
    true
}

/// An edited instruction is not ours to remove, even if it kept the heading.
pub fn is_progress_reminder(text: &str) -> bool {
    let Some((fields, PROGRESS_REMINDER)) = text
        .strip_prefix("[Reminder] Context ")
        .and_then(|line| line.split_once('\n'))
    else {
        return false;
    };
    meter_fields(fields, false)
}

fn digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

fn decimal(text: &str, places: usize) -> bool {
    text.split_once('.')
        .is_some_and(|(n, f)| digits(n) && f.len() == places && digits(f))
}

fn token_count(text: &str, legacy: bool) -> bool {
    digits(text)
        || [('k', 1), ('M', 2)].into_iter().any(|(unit, places)| {
            text.strip_suffix(unit)
                .is_some_and(|n| decimal(n, places) || (legacy && digits(n)))
        })
}

fn meter_fields(fields: &str, legacy: bool) -> bool {
    let Some((percent, fields)) = fields.split_once("% · Uncached ") else {
        return false;
    };
    let Some((input, fields)) = fields.split_once(" · Out ") else {
        return false;
    };
    let Some((output, time)) = fields.split_once(" · Elapsed ") else {
        return false;
    };
    let minute_or_second = |s: &str| s.len() == 2 && digits(s) && s < "60";
    let Some((first, rest)) = time.split_once(':') else {
        return false;
    };
    (digits(percent) || decimal(percent, 1))
        && token_count(input, legacy)
        && token_count(output, legacy)
        && digits(first)
        && match rest.split_once(':') {
            Some((minutes, seconds)) => first.len() >= 2 && minute_or_second(minutes) && minute_or_second(seconds),
            None => legacy && minute_or_second(rest),
        }
}

/// A missing run counter must not cause an earlier turn number to be reused.
pub fn last_meter_turn(items: &[Value]) -> u32 {
    items.iter().filter_map(meter_note_turn).max().unwrap_or(0)
}

fn compact_tokens(tokens: u64) -> impl std::fmt::Display {
    std::fmt::from_fn(move |f| match tokens {
        0..1_000 => write!(f, "{tokens}"),
        1_000..1_000_000 => write!(f, "{:.1}k", tokens as f64 / 1_000.0),
        _ => write!(f, "{:.2}M", tokens as f64 / 1_000_000.0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    // The reference implementation `encode` must keep matching, byte for byte.
    use serde::Serialize as _;
    use serde_json::ser::{PrettyFormatter, Serializer as JsonSerializer};

    #[test]
    fn escape_all_controls_next_to_utf8_and_delimiters() {
        let text: String = (0..32).map(char::from).chain("中\\\"🦀".chars()).collect();
        let mut encoded = String::new();
        write_string(&mut encoded, &text);
        assert_eq!(encoded, serde_json::to_string(&text).unwrap());
    }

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
        for method in [TokenEstimation::Fast, TokenEstimation::Typical] {
            let mut estimate = TokenEstimate::default();
            for (index, item) in items.iter().enumerate() {
                estimate += method.item(item);
                assert_eq!(estimate, method.items(&items[..=index]));
            }
        }
        assert_eq!(TokenEstimation::Fast.items(&items[..2]).tokens(), 9);
        assert_eq!(TokenEstimation::Typical.items(&items[..2]).tokens(), 10);
        assert!(matches!(message_text(&items[0]), std::borrow::Cow::Borrowed("a")));
    }

    #[test]
    fn media_payloads_do_not_schedule_text_encoders() {
        let items: Vec<_> = (0..4)
            .map(|_| {
                user_message_with_parts(
                    "abc",
                    [
                        image_part("a".repeat(128 * 1024), "auto"),
                        audio_part("b".repeat(128 * 1024), "wav", "voice", None),
                    ],
                )
            })
            .collect();
        assert_eq!(TokenEstimation::Typical.encoding_bytes(&items), 12);
        assert_eq!(TokenEstimation::Fast.encoding_bytes(&items), 0);
        assert_eq!(TokenEstimation::Typical.items(&items).tokens(), 4 * (4 + 1 + 2 * 1200));
    }

    #[test]
    fn batched_estimates_preserve_order_and_stop_when_cancelled() {
        let items: Vec<_> = (1..=25)
            .map(|i| function_call_output("id", &"abc 中 ".repeat(i * 200)))
            .collect();
        let method = TokenEstimation::Typical;
        let expected: Vec<_> = items.iter().map(|item| method.item(item)).collect();
        let cancel = CancelToken::new();
        assert!(
            method
                .item_estimates(&items, Some(&cancel))
                .eq(expected.iter().copied())
        );
        assert_eq!(
            method.items(&items),
            expected
                .iter()
                .copied()
                .fold(TokenEstimate::default(), std::ops::Add::add)
        );
        let mut rows = method.item_estimates(&items, Some(&cancel));
        assert_eq!(rows.next(), Some(expected[0]));
        cancel.cancel();
        assert_eq!(rows.next(), None);
        assert_eq!(method.item_estimates(&items, Some(&cancel)).count(), 0);
    }

    #[test]
    fn typical_uses_the_same_encoder_for_each_content_shape() {
        let typical = TokenEstimation::Typical;
        let text = "你好，世界！";
        let opaque = json!({"type":"reasoning", "summary":text});
        assert_eq!(typical.item(&opaque), typical.text(&opaque.to_string()));
        let items = [
            user_message(text, &[("photo".into(), "auto".into())]),
            json!({"type":"message","content":text}),
            function_call("1", "shell", text),
            function_call_output("1", text),
        ];
        assert_eq!(typical.items(&items).tokens(), 4 + 4 + 6 + 6 + 1200 + 1 + 4 * 4);
    }

    #[test]
    fn exit_receipt_counts_the_output_item_including_its_own_digit_groups() {
        for (body, code, duration, expected) in [
            ("", Some(0), 0, "[exit 0, 21tok, 0.0s]"),
            ("abc\n", Some(0), 0, "[exit 0, 23tok, 0.0s]"),
            ("中文\n", None, 37100, "[exit unknown, 22tok, 37.1s]"),
            ("🦀\n", Some(-1), 123200, "[exit -1, 25tok, 123.2s]"),
        ] {
            let mut text = body.to_owned();
            TokenEstimation::Typical.append_exit(&mut text, code, std::time::Duration::from_millis(duration));
            assert_eq!(text, format!("{body}{expected}"));
        }
        for method in [TokenEstimation::Fast, TokenEstimation::Typical] {
            for n in (0..50)
                .chain(345..356)
                .chain(2925..2940)
                .chain(3945..3956)
                .chain([40000])
            {
                let mut text = "1".repeat(n);
                text.push('\n');
                method.append_exit(&mut text, Some(0), std::time::Duration::ZERO);
                let visible = match method {
                    TokenEstimation::Fast => text.chars().count().div_ceil(4) as u64,
                    TokenEstimation::Typical => crate::o200k::encode_len(&text),
                };
                assert_eq!(method.text(&text).tokens(), visible);
                let total = method.item(&function_call_output("id", &text)).tokens();
                assert_eq!(total, visible + 6);
                assert!(text.ends_with(&format!("[exit 0, {total}tok, 0.0s]")));
            }
        }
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
            TokenEstimation::Fast.items(&items).tokens(),
            (16u64 + 3 + 24 + 5 + 2 + 24 + 2).div_ceil(4) + 1_200
        );
    }

    #[test]
    fn reminder_reuses_the_turn_meter_with_exactly_one_line_break() {
        let note = |kind| meter_note(kind, 12345, 100_000, 1_200, 2_340_000, 3599.7);
        let reminder = note(MeterKind::Reminder);
        assert_eq!(
            reminder,
            "[Reminder] Context 12.3% · Uncached 1.2k · Out 2.34M · Elapsed 01:00:00\nIf work remains, briefly update the user on your findings and next steps; give the final answer otherwise."
        );
        let turn = note(MeterKind::Turn(42));
        assert_eq!(
            reminder.lines().next().unwrap().strip_prefix("[Reminder]"),
            turn.strip_prefix("[Turn 42]")
        );
        assert!(is_progress_reminder(&reminder));
    }

    #[test]
    fn the_turn_meter_is_a_compact_single_line() {
        assert_eq!(
            meter_note(MeterKind::Turn(4), 12_300, 100_000, 800, 120, 3.0),
            "[Turn 4] Context 12.3% · Uncached 800 · Out 120 · Elapsed 00:00:03"
        );
        assert_eq!(
            meter_note(MeterKind::Turn(1), 0, 100_000, 0, 0, 0.0),
            "[Turn 1] Context 0% · Uncached 0 · Out 0 · Elapsed 00:00:00"
        );
        assert_eq!(
            meter_note(MeterKind::Turn(2), 20_000, 100_000, 0, 0, 1.0),
            "[Turn 2] Context 20% · Uncached 0 · Out 0 · Elapsed 00:00:01"
        );
        assert_eq!(
            meter_note(MeterKind::Turn(3), 456, 1_000, 0, 0, 1.0),
            "[Turn 3] Context 45.6% · Uncached 0 · Out 0 · Elapsed 00:00:01"
        );
    }

    #[test]
    fn reused_provider_ids_do_not_protect_unrelated_older_calls() {
        let pair = [
            function_call("0", "shell", r#"{"command":"noop"}"#),
            function_call_output("0", "text\n[exit 1, 23tok, 0.1s]"),
        ];
        let mut items = [pair.clone(), pair.clone()].concat();
        assert!(summarize_old_tool_calls(&mut items, 1));
        assert_eq!(items[1]["output"], "[exit 1, 23tok, 0.1s] see journal.jsonl");
        assert_eq!(&items[2..], &pair);
        assert!(!summarize_old_tool_calls(&mut items, 1));
    }

    #[test]
    fn trim_keeps_only_terminal_receipts_and_preserves_historical_fields() {
        for (output, expected) in [
            (
                "Exit 0, cited\n[exit -17, 1234 tok, 0.1s]\r\n",
                "[exit -17, 1234tok, 0.1s]",
            ),
            (
                "[exit 0, 0.1s]\n[exit unknown, 52tok, 3.4s]",
                "[exit unknown, 52tok, 3.4s]",
            ),
            ("Exit 7, see journal.jsonl", "[exit 7]"),
            ("[exit 0, 0.1s]\nmore text", "[exit unknown]"),
            ("[exit 0, raw data, 0.1s]", "[exit unknown]"),
            ("[exit unknown, 0.0s]", "[exit unknown, 0.0s]"),
        ] {
            let mut item = function_call_output("1", output);
            let obj = item.as_object_mut().unwrap();
            assert!(summarize_output(obj));
            assert_eq!(obj["output"], format!("{expected} see journal.jsonl"));
            assert!(!summarize_output(obj));
        }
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
        assert_eq!(items[3]["output"], "[exit 0, 0.1s] see journal.jsonl");
        let remote: Value = serde_json::from_str(items[2]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(remote["description"], "[summarized] Remote lookup");
        assert_eq!(items[4]["output"], "[exit unknown] see journal.jsonl");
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
    fn matching_text_cannot_hide_a_noncanonical_system_message() {
        let mut items = Vec::new();
        sync(&mut items, "128K", InputType::Text);
        let expected = items.clone();
        items[0]["content"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type":"input_image","image_url":"data:"}));
        assert!(sync(&mut items, "128K", InputType::Text));
        assert_eq!(items, expected);
        assert!(!sync(&mut items, "128K", InputType::Text));
    }

    #[test]
    fn sync_repairs_legacy_wording_and_removes_the_old_suffix_once() {
        let mut items = Vec::new();
        sync(&mut items, "128K", InputType::Text);
        let prompt = all_system_text(&items).unwrap();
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
        let text = all_system_text(&items).unwrap();
        assert!(text.contains("minimal loop sends you the conversation"));
        assert!(!text.contains("input_image"));
        assert!(!sync(&mut items, "128K", InputType::Text));
    }

    #[test]
    fn the_prompt_follows_the_models_modalities_and_context_window() {
        let mut items = vec![user_message("hi", &[])];
        assert!(sync(&mut items, "128K", InputType::TextImages));
        assert!(all_system_text(&items).unwrap().contains("input_image"));
        assert!(!all_system_text(&items).unwrap().contains("input_audio"));

        assert!(sync(&mut items, "128K", InputType::Full));
        let text = all_system_text(&items).unwrap();
        assert!(text.contains("input_image"));
        assert!(text.contains("input_audio"));
        assert!(!sync(&mut items, "128K", InputType::Full));

        assert!(sync(&mut items, "1M", InputType::Full));
        assert!(all_system_text(&items).unwrap().contains("Context 1M,"));

        assert!(sync(&mut items, "1M", InputType::Text));
        let text = all_system_text(&items).unwrap();
        assert!(!text.contains("input_image"));
        assert!(!text.contains("input_audio"));
    }

    #[test]
    fn a_foreign_or_edited_prompt_is_replaced_not_merged() {
        let mut items = vec![system_message("my edited prompt"), user_message("hi", &[])];
        assert!(sync(&mut items, "128K", InputType::Text));
        assert_eq!(items.len(), 2);
        let text = all_system_text(&items).unwrap();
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
        assert!(is_message(&items[1], "system"));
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
        assert!(all_system_text(&items).is_none());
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
        assert!(image_parts(&item).eq([("data:image/png;base64,AAAA", "auto")]));
    }

    #[test]
    fn token_estimate_is_positive_and_monotonic() {
        let a = TokenEstimation::Typical.items(&[user_message("hello", &[])]).tokens();
        let b = TokenEstimation::Typical
            .items(&[user_message("hello", &[]), assistant_message(&"x".repeat(400))])
            .tokens();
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
            developer_note("[Turn 99] unrelated bracketed note"),
        ];
        assert_eq!(last_meter_turn(&items), 7);
        assert_eq!(last_meter_turn(&[user_message("hello", &[])]), 0);
    }

    #[test]
    fn edited_notes_cannot_advance_the_turn_or_be_pruned() {
        let mut items = vec![
            developer_note("[Turn 99] Context for the next maintainer"),
            developer_note("[Turn 88] Context 40% · Uncached 2.0k · Out 8 · Elapsed 00:00:02\nkeep this"),
            developer_note("[Turn 1] Context 20k"),
            developer_note(&meter_note(MeterKind::Turn(2), 20, 100, 1234, 2_000_000, 65.0)),
        ];
        assert_eq!(last_meter_turn(&items), 2);
        let original = items.clone();
        assert!(prune_meter_notes(&mut items));
        assert_eq!(items[..2], original[..2]);
        assert_eq!(items[2], original[3]);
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
    fn summarize_preserves_the_order_of_parallel_outputs() {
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
        assert_eq!(items[2]["call_id"], "c2");
        assert_eq!(items[2]["output"], "[exit 2, 0.2s] see journal.jsonl");
        assert_eq!(items[3]["call_id"], "c1");
        assert_eq!(items[3]["output"], "[exit 0, 0.1s] see journal.jsonl");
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
