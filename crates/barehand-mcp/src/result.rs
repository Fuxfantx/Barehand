//! Turning a `tools/call` result into the text the model reads.

use std::path::PathBuf;

use serde_json::Value;

/// A tool result's text, with images and audio saved under the temp folder.
pub fn result_text(result: &Value) -> String {
    let mut out: Vec<String> = Vec::new();
    if let Some(parts) = result.get("content").and_then(Value::as_array) {
        for part in parts {
            let Some(kind) = part.get("type").and_then(Value::as_str) else {
                continue;
            };
            match kind {
                "text" => out.push(part.get("text").and_then(Value::as_str).unwrap_or("").to_owned()),
                "image" | "audio" => {
                    let index = out.len() + 1;
                    let text = save_media(kind, part, index);
                    out.push(text);
                }
                "resource" => {
                    let resource = part.get("resource");
                    if let Some(text) = resource.and_then(|r| r.get("text")).and_then(Value::as_str) {
                        out.push(text.to_owned());
                    } else {
                        let uri = resource
                            .and_then(|r| r.get("uri"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        out.push(format!("[resource {uri}]"));
                    }
                }
                "resource_link" => {
                    let uri = part.get("uri").and_then(Value::as_str).unwrap_or("");
                    out.push(format!("[resource {uri}]"));
                }
                _ => out.push(part.to_string()),
            }
        }
    }
    if out.is_empty()
        && let Some(structured) = result.get("structuredContent")
        && !structured.is_null()
    {
        out.push(serde_json::to_string_pretty(structured).unwrap_or_default());
    }
    out.join("\n")
}

fn save_media(kind: &str, part: &Value, index: usize) -> String {
    let Some(data) = part.get("data").and_then(Value::as_str) else {
        return format!("[{kind} has no data]");
    };
    let mime = part
        .get("mimeType")
        .and_then(Value::as_str)
        .unwrap_or("application/octet-stream");
    let extension = safe_extension(mime);
    let folder = media_folder();
    let path = folder.join(format!("{kind}-{index}.{extension}"));
    match decode_base64(data) {
        Some(bytes) => match std::fs::write(&path, bytes) {
            Ok(()) => format!("[{kind} ({mime}) saved to {}]", path.display()),
            Err(error) => format!("[{kind} ({mime}) could not be saved: {error}]"),
        },
        None => format!("[{kind} ({mime}) has invalid base64]"),
    }
}

fn media_folder() -> PathBuf {
    let root = std::env::temp_dir().join("barehand-mcp");
    let _ = std::fs::create_dir_all(&root);
    root
}

fn safe_extension(mime: &str) -> String {
    let subtype = mime.split('/').nth(1).unwrap_or(mime);
    let raw = subtype
        .split('+')
        .next()
        .unwrap_or(subtype)
        .split(';')
        .next()
        .unwrap_or(subtype)
        .trim()
        .to_ascii_lowercase();
    if !raw.is_empty() && raw.len() <= 10 && raw.chars().all(|ch| ch.is_ascii_alphanumeric()) {
        raw
    } else {
        "bin".to_owned()
    }
}

fn decode_base64(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let mut buffer = 0u32;
    let mut bits = 0u32;
    for byte in text.bytes() {
        if byte.is_ascii_whitespace() {
            continue;
        }
        let value = match byte {
            b'A'..=b'Z' => u32::from(byte - b'A'),
            b'a'..=b'z' => u32::from(byte - b'a') + 26,
            b'0'..=b'9' => u32::from(byte - b'0') + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            _ => return None,
        };
        buffer = (buffer << 6) | value;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buffer >> bits) & 0xFF) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn text_parts_join_with_newlines_and_structured_content_is_the_fallback() {
        let result = json!({"content":[{"type":"text","text":"one"},{"type":"text","text":"two"}]});
        assert_eq!(result_text(&result), "one\ntwo");
        let structured = json!({"structuredContent":{"a":1}});
        assert!(result_text(&structured).contains("\"a\": 1"));
    }

    #[test]
    fn base64_images_are_saved_with_a_safe_extension() {
        let result = json!({"content":[{"type":"image","mimeType":"image/png","data":"aGVsbG8="}]});
        let text = result_text(&result);
        assert!(text.contains("saved to"), "{text}");
        assert!(text.contains(".png"), "{text}");
    }
}
