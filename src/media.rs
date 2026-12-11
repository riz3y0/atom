//! Images and PDFs: detection, base64 content blocks, prompt attachments.

use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// Prefix of a tool output that stands for "attach this file", followed by
/// `media_type\npath`. The agent turns it into content blocks.
pub const MARK: &str = "\u{0}media\u{0}";
const MAX_IMAGE: usize = 5 << 20;
const MAX_PDF: usize = 32 << 20;

/// Media type from magic bytes; None for anything else.
pub fn sniff(b: &[u8]) -> Option<&'static str> {
    match b {
        [0x89, b'P', b'N', b'G', ..] => Some("image/png"),
        [0xFF, 0xD8, 0xFF, ..] => Some("image/jpeg"),
        [b'G', b'I', b'F', b'8', ..] => Some("image/gif"),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some("image/webp"),
        [b'%', b'P', b'D', b'F', ..] => Some("application/pdf"),
        _ => None,
    }
}

/// Tool output for a media file, or an error when it is too large.
pub fn tool_output(path: &Path, data: &[u8], kind: &str) -> Result<String, String> {
    let max = if kind == "application/pdf" { MAX_PDF } else { MAX_IMAGE };
    if data.len() > max {
        return Err(format!("{} is {} KB, over the {} MB limit for {kind}", path.display(), data.len() >> 10, max >> 20));
    }
    Ok(format!("{MARK}{kind}\n{}", path.display()))
}

/// Short human description of a marked output (for the UI and transcript).
pub fn describe(out: &str) -> Option<String> {
    if !out.starts_with(MARK) {
        return None;
    }
    let mut items = Vec::new();
    let mut rest = out;
    while let Some(after) = rest.strip_prefix(MARK) {
        let (kind, next) = after.split_once('\n')?;
        let (path, tail) = next.split_once('\n').unwrap_or((next, ""));
        items.push((kind, path));
        rest = tail;
    }
    if items.is_empty() {
        return None;
    }
    if items.len() == 1 {
        let (kind, path) = items[0];
        let kb = std::fs::metadata(path).map_or(0, |m| m.len() >> 10);
        Some(format!("attached {kind} {path} ({kb} KB)"))
    } else {
        let paths: Vec<&str> = items.iter().map(|(_, p)| *p).collect();
        Some(format!("attached {} media files ({})", items.len(), paths.join(", ")))
    }
}

/// Content block (`image` or `document`) for a file.
pub fn block(kind: &str, path: &str) -> Option<Value> {
    let max = if kind == "application/pdf" { MAX_PDF } else { MAX_IMAGE };
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() as usize > max {
        return None;
    }
    let data = std::fs::read(path).ok()?;
    let source = json!({"type": "base64", "media_type": kind, "data": base64(&data)});
    Some(if kind == "application/pdf" {
        json!({"type": "document", "source": source})
    } else {
        json!({"type": "image", "source": source})
    })
}

/// tool_result content: a marked output becomes [text, image/document, ...].
pub fn tool_content(out: String) -> Value {
    if !out.starts_with(MARK) {
        return out.into();
    }
    let mut items = Vec::new();
    let mut rest = out.as_str();
    while let Some(after) = rest.strip_prefix(MARK) {
        let Some((kind, next)) = after.split_once('\n') else { break };
        let (path, tail) = next.split_once('\n').unwrap_or((next, ""));
        items.push((kind.to_string(), path.to_string()));
        rest = tail;
    }
    if items.is_empty() {
        return out.into();
    }
    let extra = rest;
    let mut header = Vec::new();
    let mut blocks = Vec::new();
    for (kind, path) in &items {
        if let Some(b) = block(kind, path) {
            header.push(format!("{kind} {path}"));
            blocks.push(b);
        }
    }
    if blocks.is_empty() {
        return format!("could not read {}", items[0].1).into();
    }
    let text = if extra.is_empty() {
        header.join("\n")
    } else {
        format!("{}\n{extra}", header.join("\n")).trim_end().to_string()
    };
    let mut parts = vec![json!({"type": "text", "text": text})];
    parts.extend(blocks);
    Value::Array(parts)
}

/// Image and PDF paths mentioned in a prompt (plain, quoted or with escaped
/// spaces, as terminals paste dropped files), resolved against `cwd`.
pub fn mentioned(prompt: &str, cwd: &Path) -> Vec<(PathBuf, &'static str)> {
    let mut out = vec![];
    let mut push = |raw: &str| {
        let raw = raw
            .trim_start_matches(|c| matches!(c, '\'' | '"' | '(' | '[' | '<'))
            .trim_end_matches(|c| matches!(c, '\'' | '"' | '.' | ',' | ';' | ')' | ']' | '>' | ':' | '?' | '!'))
            .replace("\\ ", " ");
        if raw.is_empty() {
            return;
        }
        let raw = raw.strip_prefix("file://").unwrap_or(&raw).to_string();
        let p = match raw.strip_prefix("~/") {
            Some(r) => crate::config::home().join(r),
            None => cwd.join(&raw),
        };
        let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
        if !matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp" | "pdf") || out.iter().any(|(q, _)| q == &p) {
            return;
        }
        let Ok(mut f) = std::fs::File::open(&p) else { return };
        let Ok(meta) = f.metadata() else { return };
        let mut head = [0u8; 16];
        let Ok(n) = std::io::Read::read(&mut f, &mut head) else { return };
        if let Some(kind) = sniff(&head[..n]) {
            let max = if kind == "application/pdf" { MAX_PDF } else { MAX_IMAGE };
            if meta.len() as usize <= max {
                out.push((p, kind));
            }
        }
    };
    // Quoted paths first (may contain spaces), ignoring mid-word apostrophes like `can't`.
    let chars: Vec<(usize, char)> = prompt.char_indices().collect();
    let mut idx = 0;
    while idx < chars.len() {
        let (byte_i, c) = chars[idx];
        if (c == '\'' || c == '"') && (idx == 0 || !chars[idx - 1].1.is_alphanumeric()) {
            let mut j = idx + 1;
            let mut found = None;
            while j < chars.len() {
                if chars[j].1 == c && (c == '"' || j + 1 == chars.len() || !chars[j + 1].1.is_alphanumeric()) {
                    found = Some(j);
                    break;
                }
                j += 1;
            }
            if let Some(end_idx) = found {
                let start = byte_i + c.len_utf8();
                let end = chars[end_idx].0;
                push(&prompt[start..end]);
                idx = end_idx + 1;
                continue;
            }
        }
        idx += 1;
    }
    let mut word = String::new();
    let mut it = prompt.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\\' && it.peek() == Some(&' ') {
            word.push_str("\\ ");
            it.next();
        } else if c.is_whitespace() {
            push(&std::mem::take(&mut word));
        } else {
            word.push(c);
        }
    }
    push(&word);
    out
}

pub fn unbase64(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    let (mut acc, mut bits) = (0u32, 0);
    for c in s.bytes().filter(|c| !c.is_ascii_whitespace() && *c != b'=') {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        };
        acc = acc << 6 | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

pub fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                s.push(T[(n >> (18 - 6 * i)) as usize & 63] as char);
            } else {
                s.push('=');
            }
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn finds_dropped_paths() {
        let d = std::env::temp_dir().join(format!("atom-media-{}", std::process::id()));
        std::fs::create_dir_all(d.join("my dir")).unwrap();
        std::fs::write(d.join("a.png"), [0x89, b'P', b'N', b'G', 0, 0, 0, 0]).unwrap();
        std::fs::write(d.join("my dir/b.jpg"), [0xFF, 0xD8, 0xFF, 0]).unwrap();
        std::fs::write(d.join("fake.png"), b"not an image").unwrap();
        let m = mentioned("look at a.png and 'my dir/b.jpg' and my\\ dir/b.jpg and fake.png", &d);
        assert_eq!(m.iter().map(|(_, k)| *k).collect::<Vec<_>>(), ["image/jpeg", "image/png"]);
    }

    #[test]
    fn mentioned_handles_apostrophes_punctuation_and_size_cap() {
        let d = std::env::temp_dir().join(format!("atom-media-edge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("sub dir")).unwrap();
        std::fs::write(d.join("shot.png"), [0x89, b'P', b'N', b'G', 0, 0, 0, 0]).unwrap();
        std::fs::write(d.join("sub dir/pic.jpg"), [0xFF, 0xD8, 0xFF, 0]).unwrap();
        // Oversized image (> MAX_IMAGE = 5 MB) must be skipped cleanly.
        let mut huge = vec![0x89, b'P', b'N', b'G'];
        huge.resize(MAX_IMAGE + 1024, 0);
        std::fs::write(d.join("huge.png"), &huge).unwrap();

        // Mid-word apostrophe `can't` must not break quoted path parsing, and trailing punctuation must strip cleanly.
        let m = mentioned("I can't see 'sub dir/pic.jpg'! Check ./shot.png? Also huge.png.", &d);
        let names: Vec<String> = m.iter().map(|(p, _)| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["pic.jpg", "shot.png"]);
        assert!(!names.contains(&"huge.png".to_string()));

        // Trailing colon and period.
        let m2 = mentioned("Look at shot.png:", &d);
        assert_eq!(m2.len(), 1);
        assert_eq!(m2[0].1, "image/png");

        // Multi-media tool_content and describe.
        let m1 = tool_output(&d.join("shot.png"), &[0x89, b'P', b'N', b'G'], "image/png").unwrap();
        let m2 = tool_output(&d.join("sub dir/pic.jpg"), &[0xFF, 0xD8, 0xFF], "image/jpeg").unwrap();
        let combined = format!("{m1}\n{m2}\nextra text");
        assert!(describe(&combined).unwrap().contains("2 media files"));
        let content = tool_content(combined);
        let arr = content.as_array().unwrap();
        assert_eq!(arr.len(), 3);
        assert!(arr[0]["text"].as_str().unwrap().contains("extra text"));
        assert_eq!(arr[1]["type"], "image");
        assert_eq!(arr[2]["type"], "image");

        let _ = std::fs::remove_dir_all(&d);
    }
}
