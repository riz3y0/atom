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
    let (kind, rest) = out.strip_prefix(MARK)?.split_once('\n')?;
    let path = rest.lines().next().unwrap_or("");
    let kb = std::fs::metadata(path).map_or(0, |m| m.len() >> 10);
    Some(format!("attached {kind} {path} ({kb} KB)"))
}

/// Content block (`image` or `document`) for a file.
pub fn block(kind: &str, path: &str) -> Option<Value> {
    let data = std::fs::read(path).ok()?;
    let source = json!({"type": "base64", "media_type": kind, "data": base64(&data)});
    Some(if kind == "application/pdf" {
        json!({"type": "document", "source": source})
    } else {
        json!({"type": "image", "source": source})
    })
}

/// tool_result content: a marked output becomes [text, image/document].
pub fn tool_content(out: String) -> Value {
    let Some((kind, rest)) = out.strip_prefix(MARK).and_then(|r| r.split_once('\n')) else {
        return out.into();
    };
    // The path, then optionally text that came with the media.
    let (path, extra) = rest.split_once('\n').unwrap_or((rest, ""));
    match block(kind, path) {
        Some(b) => json!([{"type": "text", "text": format!("{kind} {path}\n{extra}").trim_end()}, b]),
        None => format!("could not read {path}").into(),
    }
}

/// Image and PDF paths mentioned in a prompt (plain, quoted or with escaped
/// spaces, as terminals paste dropped files), resolved against `cwd`.
pub fn mentioned(prompt: &str, cwd: &Path) -> Vec<(PathBuf, &'static str)> {
    let mut out = vec![];
    let mut push = |raw: &str| {
        let raw = raw.trim_matches(|c| matches!(c, '\'' | '"' | ',' | ')' | '(' | ';')).replace("\\ ", " ");
        let raw = raw.strip_prefix("file://").unwrap_or(&raw).to_string();
        let p = match raw.strip_prefix("~/") {
            Some(r) => crate::config::home().join(r),
            None => cwd.join(&raw),
        };
        let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
        if !matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp" | "pdf") || out.iter().any(|(q, _)| q == &p) {
            return;
        }
        let head = std::fs::File::open(&p).ok().and_then(|mut f| {
            let mut b = [0u8; 16];
            std::io::Read::read(&mut f, &mut b).ok().map(|_| b)
        });
        if let Some(kind) = head.as_ref().and_then(|b| sniff(b)) {
            out.push((p, kind));
        }
    };
    // Quoted paths first (may contain spaces), then whitespace-separated words.
    for q in ['\'', '"'] {
        for (i, part) in prompt.split(q).enumerate() {
            if i % 2 == 1 {
                push(part);
            }
        }
    }
    let mut word = String::new();
    let mut chars = prompt.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && chars.peek() == Some(&' ') {
            word.push_str("\\ ");
            chars.next();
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
}
