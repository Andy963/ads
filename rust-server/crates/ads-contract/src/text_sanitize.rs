use std::borrow::Cow;

use serde_json::{Map, Value};

const DATA_IMAGE_PREFIX: &[u8] = b"data:image/";
const BASE64_MARKER: &[u8] = b";base64,";
const MAX_MIME_SUBTYPE_BYTES: usize = 64;
const MAX_MIME_PARAMS_BYTES: usize = 128;
/// Require at least 8 base64 characters (~6 decoded bytes) so prose references such as
/// `data:image/png;base64,...` or `data:image/png;base64,iVBOR...` remain intact while
/// real inline images and compact base64 fixtures (e.g. `iVBORw0KGgo=`) are stripped.
const MIN_INLINE_IMAGE_BASE64_LEN: usize = 8;
const MAX_JSON_SANITIZE_DEPTH: usize = 16;

/// Replaces inline `data:image/<subtype>[;<params>];base64,<payload>` URLs with a compact,
/// deterministic byte-size placeholder such as `[omitted data:image/png base64, ~12345 bytes]`.
///
/// Returns `Cow::Borrowed` with zero allocations when no inline base64 image URL is found.
pub fn strip_inline_image_data_urls(text: &str) -> Cow<'_, str> {
    let bytes = text.as_bytes();
    let Some(first_pos) = find_ascii_case_insensitive(bytes, DATA_IMAGE_PREFIX, 0) else {
        return Cow::Borrowed(text);
    };

    let mut out: Option<String> = None;
    let mut copied_until = 0usize;
    let mut scan = first_pos;

    while let Some(match_start) = find_ascii_case_insensitive(bytes, DATA_IMAGE_PREFIX, scan) {
        if let Some((end_idx, subtype, decoded_bytes)) =
            parse_inline_image_data_url(bytes, match_start)
        {
            let buf = out.get_or_insert_with(|| String::with_capacity(text.len().min(4096)));
            buf.push_str(&text[copied_until..match_start]);
            buf.push_str(&format_omitted_image_placeholder(&subtype, decoded_bytes));
            copied_until = end_idx;
            scan = end_idx;
        } else {
            scan = match_start + DATA_IMAGE_PREFIX.len();
        }
    }

    match out {
        Some(mut buf) => {
            buf.push_str(&text[copied_until..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(text),
    }
}

/// Recursively strips inline `data:image/...;base64,...` strings and structured ACP image
/// content blocks (`{"type": "image", "mimeType": "image/...", "data": "<base64>"}`) from a
/// JSON payload without mutating non-image fields.
pub fn strip_inline_image_data_urls_in_json(value: Value) -> Value {
    strip_inline_image_data_urls_in_json_depth(value, 0)
}

fn strip_inline_image_data_urls_in_json_depth(value: Value, depth: usize) -> Value {
    if depth >= MAX_JSON_SANITIZE_DEPTH {
        return value;
    }
    match value {
        Value::String(text) => match strip_inline_image_data_urls(&text) {
            Cow::Borrowed(_) => Value::String(text),
            Cow::Owned(replaced) => Value::String(replaced),
        },
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|item| strip_inline_image_data_urls_in_json_depth(item, depth + 1))
                .collect(),
        ),
        Value::Object(mut map) => {
            sanitize_structured_image_block(&mut map);
            let mut next = Map::with_capacity(map.len());
            for (k, v) in map {
                next.insert(k, strip_inline_image_data_urls_in_json_depth(v, depth + 1));
            }
            Value::Object(next)
        }
        other => other,
    }
}

/// Strips raw base64 `data` fields on structured ACP/MCP tool image blocks such as
/// `{"type": "image", "mimeType": "image/png", "data": "<base64>"}`.
pub fn sanitize_structured_image_block(map: &mut Map<String, Value>) {
    let is_image_type = map
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("image"));
    if !is_image_type {
        return;
    }
    let subtype = map
        .get("mimeType")
        .or_else(|| map.get("mime_type"))
        .and_then(Value::as_str)
        .and_then(extract_image_mime_subtype)
        .unwrap_or_else(|| "unknown".to_string());

    let Some(data) = map.get("data").and_then(Value::as_str) else {
        return;
    };
    let trimmed = data.trim();
    if trimmed.is_empty() || trimmed.starts_with("[omitted data:image/") {
        return;
    }
    // If `data` itself is a `data:image/...;base64,...` URI, let `strip_inline_image_data_urls`
    // handle it cleanly so the embedded subtype is preserved.
    if trimmed.len() >= DATA_IMAGE_PREFIX.len()
        && trimmed.as_bytes()[..DATA_IMAGE_PREFIX.len()].eq_ignore_ascii_case(DATA_IMAGE_PREFIX)
    {
        return;
    }
    if let Some(decoded_bytes) = estimate_raw_base64_decoded_bytes(trimmed) {
        map.insert(
            "data".to_string(),
            Value::String(format_omitted_image_placeholder(&subtype, decoded_bytes)),
        );
    }
}

fn format_omitted_image_placeholder(subtype: &str, decoded_bytes: usize) -> String {
    format!("[omitted data:image/{subtype} base64, ~{decoded_bytes} bytes]")
}

fn extract_image_mime_subtype(mime: &str) -> Option<String> {
    let trimmed = mime.trim();
    let prefix = b"image/";
    if trimmed.len() <= prefix.len()
        || !trimmed.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix)
    {
        return None;
    }
    let rest = &trimmed[prefix.len()..];
    let subtype = rest.split(';').next()?.trim();
    if subtype.is_empty()
        || subtype.len() > MAX_MIME_SUBTYPE_BYTES
        || !subtype.bytes().all(is_mime_subtype_byte)
    {
        return None;
    }
    Some(subtype.to_ascii_lowercase())
}

fn estimate_raw_base64_decoded_bytes(trimmed: &str) -> Option<usize> {
    let mut b64_len = 0usize;
    let mut trailing_padding = 0usize;
    for byte in trimmed.bytes() {
        if byte.is_ascii_whitespace() {
            continue;
        }
        if !is_base64_byte(byte) {
            return None;
        }
        b64_len += 1;
        if byte == b'=' {
            trailing_padding += 1;
        } else {
            trailing_padding = 0;
        }
    }
    if b64_len < MIN_INLINE_IMAGE_BASE64_LEN {
        return None;
    }
    let padding = trailing_padding.min(2);
    Some((b64_len * 3 / 4).saturating_sub(padding))
}

fn parse_inline_image_data_url(bytes: &[u8], start: usize) -> Option<(usize, String, usize)> {
    let subtype_start = start + DATA_IMAGE_PREFIX.len();
    let mut idx = subtype_start;
    let subtype_limit = (subtype_start + MAX_MIME_SUBTYPE_BYTES).min(bytes.len());
    while idx < subtype_limit && is_mime_subtype_byte(bytes[idx]) {
        idx += 1;
    }
    if idx == subtype_start || idx >= bytes.len() || bytes[idx] != b';' {
        return None;
    }
    let subtype = std::str::from_utf8(&bytes[subtype_start..idx])
        .ok()?
        .to_ascii_lowercase();

    let params_limit = (idx + MAX_MIME_PARAMS_BYTES + BASE64_MARKER.len()).min(bytes.len());
    let payload_start = loop {
        if idx + BASE64_MARKER.len() <= bytes.len()
            && bytes[idx..idx + BASE64_MARKER.len()].eq_ignore_ascii_case(BASE64_MARKER)
        {
            break idx + BASE64_MARKER.len();
        }
        if idx >= params_limit || bytes[idx] != b';' {
            return None;
        }
        idx += 1;
        while idx < params_limit && bytes[idx] != b';' {
            if !is_mime_param_byte(bytes[idx]) {
                return None;
            }
            idx += 1;
        }
        if idx >= bytes.len() || bytes[idx] != b';' {
            return None;
        }
    };

    let mut payload_end = payload_start;
    while payload_end < bytes.len() && is_base64_byte(bytes[payload_end]) {
        payload_end += 1;
    }
    let payload_len = payload_end - payload_start;
    if payload_len < MIN_INLINE_IMAGE_BASE64_LEN {
        return None;
    }
    let padding = bytes[payload_start..payload_end]
        .iter()
        .rev()
        .take(2)
        .filter(|b| **b == b'=')
        .count();
    let decoded_bytes = (payload_len * 3 / 4).saturating_sub(padding);
    Some((payload_end, subtype, decoded_bytes))
}

fn find_ascii_case_insensitive(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || from + needle.len() > haystack.len() {
        return None;
    }
    let first_lower = needle[0].to_ascii_lowercase();
    let first_upper = needle[0].to_ascii_uppercase();
    let last_start = haystack.len() - needle.len();
    let mut i = from;
    while i <= last_start {
        let b = haystack[i];
        if (b == first_lower || b == first_upper)
            && haystack[i..i + needle.len()].eq_ignore_ascii_case(needle)
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn is_mime_subtype_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.' | b'_')
}

fn is_mime_param_byte(byte: u8) -> bool {
    byte.is_ascii_graphic()
        && !matches!(
            byte,
            b',' | b'"' | b'\'' | b'<' | b'>' | b'(' | b')' | b'\\'
        )
}

fn is_base64_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'-' | b'_' | b'=')
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn strips_inline_image_data_urls_and_preserves_surrounding_and_non_image_text() {
        let png_payload = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
        let mixed = format!(
            "Before ![shot](data:image/png;base64,{png_payload}) middle /api/attachments/abc.png \
             and data:text/plain;base64,SGVsbG8gd29ybGQh and DATA:IMAGE/SVG+XML;charset=utf-8;BASE64,PHN2Zz48L3N2Zz4= after."
        );
        let stripped = strip_inline_image_data_urls(&mixed);
        assert!(
            stripped.contains("[omitted data:image/png base64, ~68 bytes]"),
            "expected png placeholder, got: {stripped}"
        );
        assert!(
            stripped.contains("[omitted data:image/svg+xml base64, ~11 bytes]"),
            "expected svg+xml placeholder, got: {stripped}"
        );
        assert!(stripped.contains("Before ![shot]("));
        assert!(stripped.contains("/api/attachments/abc.png"));
        assert!(stripped.contains("data:text/plain;base64,SGVsbG8gd29ybGQh"));
        assert!(stripped.ends_with(" after."));
        assert!(!stripped.contains("iVBORw0KGgo"));
        assert!(!stripped.contains("PHN2Zz48L3N2Zz4="));
    }

    #[test]
    fn preserves_plain_text_and_short_prose_examples_without_allocation() {
        let plain = "No images here, just /api/attachments/123 and https://example.com/pic.png";
        assert!(matches!(
            strip_inline_image_data_urls(plain),
            Cow::Borrowed(_)
        ));

        let prose = "Strip data:image/png;base64,... and data:image/png;base64,iVBOR... in docs.";
        assert_eq!(strip_inline_image_data_urls(prose), prose);
    }

    #[test]
    fn strips_nested_json_data_urls_and_structured_image_blocks_preserving_valid_json() {
        let payload = "A".repeat(400);
        let input = json!({
            "text": format!("Captured screenshot: data:image/webp;base64,{payload}"),
            "nested": [
                {
                    "type": "image",
                    "mimeType": "image/jpeg",
                    "data": payload
                },
                {
                    "type": "text",
                    "text": "/api/attachments/keep-me.png"
                }
            ]
        });
        let sanitized = strip_inline_image_data_urls_in_json(input);
        assert_eq!(
            sanitized["text"],
            json!("Captured screenshot: [omitted data:image/webp base64, ~300 bytes]")
        );
        assert_eq!(
            sanitized["nested"][0]["data"],
            json!("[omitted data:image/jpeg base64, ~300 bytes]")
        );
        assert_eq!(
            sanitized["nested"][1]["text"],
            json!("/api/attachments/keep-me.png")
        );

        // Stripping serialized JSON strings directly (as in HistoryStore) preserves valid JSON.
        let serialized = json!({
            "output": format!("result: data:image/png;base64,{payload}\nnext line")
        })
        .to_string();
        let stripped_serialized = strip_inline_image_data_urls(&serialized);
        let reparsed: Value =
            serde_json::from_str(&stripped_serialized).expect("stripped json remains valid");
        assert_eq!(
            reparsed["output"],
            json!("result: [omitted data:image/png base64, ~300 bytes]\nnext line")
        );
    }
}
