//! Built-in zero-dependency Language Server Protocol (LSP) client.
//!
//! Lazily starts detected language servers per `(workspace_root, server_id)`,
//! tracks open document versions, caches `textDocument/publishDiagnostics` with
//! immediate `Condvar` wakeups after edits, and serves IDE queries (`definition`,
//! `references`, `hover`, `diagnostics`, `symbols`, `outline`).

use crate::Res;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

const INIT_TIMEOUT: Duration = Duration::from_secs(4);
const QUERY_TIMEOUT: Duration = Duration::from_secs(4);
const POST_EDIT_DIAG_WAIT: Duration = Duration::from_millis(750);
const FAIL_COOLDOWN: Duration = Duration::from_secs(60);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(300);
const EXIT_GRACE: Duration = Duration::from_millis(150);
const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;
const MAX_HEADER_LINE_BYTES: usize = 16 * 1024;
const MAX_HEADER_LINES: usize = 64;
const MAX_POST_EDIT_DIAGS: usize = 12;
const MAX_POST_EDIT_WARNINGS: usize = 3;
const MAX_QUERY_DIAGS: usize = 30;
const MAX_WORKSPACE_DIAGS: usize = 40;
const MAX_HOVER_CHARS: usize = 1500;

static ENABLED: AtomicBool = AtomicBool::new(true);

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Global toggle (default true; can be turned off via config `lsp: false` or tests).
#[allow(dead_code)]
pub fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, Ordering::SeqCst);
}

/// Whether LSP integration is currently enabled.
#[allow(dead_code)]
pub fn is_enabled() -> bool {
    ENABLED.load(Ordering::SeqCst)
}

/// Whether a supported language server binary is installed on PATH for `path`'s extension.
#[allow(dead_code)]
pub fn has_server_for(path: &Path) -> bool {
    detect_server_for_path(path).is_some()
}

/// Notify the warm (or lazily-started) LSP for `path` after a file edit/write/patch,
/// wait briefly (bounded, never hangs!) for fresh `publishDiagnostics`, and return a concise
/// formatted diagnostics block ONLY if there are errors (plus up to 3 warnings alongside
/// errors); returns `None` if LSP is disabled/unavailable, still cold-indexing, or there
/// are 0 errors.
#[allow(dead_code)]
pub fn after_file_change(cwd: &Path, path: &Path) -> Option<String> {
    if !is_enabled() {
        return None;
    }
    let abs_path = resolve_abs_path(cwd, path);
    let (lang, spec) = detect_server_for_path(&abs_path)?;
    let root = find_workspace_root(&abs_path, cwd, lang.root_markers);
    let client = get_or_start_client(&root, &spec).ok()?;

    let uri = path_to_uri(&abs_path);
    let uri_key = normalize_uri(&uri);
    let prev_gen = client.diag_gen_for(&uri_key);

    let doc_ver = client.sync_document(&abs_path, &uri, &uri_key, true).ok()?;
    let diags = client.wait_for_diagnostics(&uri_key, prev_gen, doc_ver, POST_EDIT_DIAG_WAIT)?;

    format_post_edit_diagnostics(cwd, &abs_path, &diags)
}

/// Query an active/lazy LSP server.
/// `action`: "definition" | "references" | "hover" | "diagnostics" | "symbols" | "outline"
/// `line` and `col` are 1-based (converted to 0-based UTF-16 LSP coordinates internally).
/// Returns `Ok(Some(text))` if handled by LSP, `Ok(None)` if no LSP server is available for
/// this language/workspace (so caller can fall back to `repomap` cleanly!), or `Err(msg)` on
/// invalid arguments.
#[allow(dead_code)]
pub fn query(
    cwd: &Path,
    action: &str,
    path: Option<&Path>,
    line: Option<usize>,
    col: Option<usize>,
    query_str: Option<&str>,
) -> Res<Option<String>> {
    match action {
        "definition" | "references" | "hover" | "diagnostics" | "symbols" | "outline" => {}
        _ => {
            return Err(format!(
                "unknown LSP action `{action}`; expected one of: definition, references, hover, diagnostics, symbols, outline"
            ));
        }
    }

    if matches!(line, Some(0)) || matches!(col, Some(0)) {
        return Err("LSP `line` and `col` are 1-based (must be >= 1)".into());
    }

    match action {
        "definition" | "references" | "hover" => {
            if path.is_none() {
                return Err(format!("LSP `{action}` requires `path`"));
            }
            if line.is_none() {
                return Err(format!("LSP `{action}` requires `line` (1-based)"));
            }
        }
        "outline" => {
            if path.is_none() {
                return Err("LSP `outline` requires `path`".into());
            }
        }
        _ => {}
    }

    if !is_enabled() {
        return Ok(None);
    }

    match action {
        "definition" | "references" | "hover" => {
            let abs_path = resolve_abs_path(cwd, path.unwrap());
            let Some((lang, spec)) = detect_server_for_path(&abs_path) else {
                return Ok(None);
            };
            let root = find_workspace_root(&abs_path, cwd, lang.root_markers);
            let Ok(client) = get_or_start_client(&root, &spec) else {
                return Ok(None);
            };

            let uri = path_to_uri(&abs_path);
            let uri_key = normalize_uri(&uri);
            if client.sync_document(&abs_path, &uri, &uri_key, false).is_err() {
                return Ok(None);
            }

            let line1 = line.unwrap();
            let col1 = col.unwrap_or(1);
            let line0 = (line1 - 1) as u32;
            let src_line = read_line_at(&abs_path, line0).unwrap_or_default();
            let utf16_col = utf8_to_utf16_col(&src_line, col1);

            match action {
                "definition" => {
                    let params = json!({
                        "textDocument": {"uri": uri},
                        "position": {"line": line0, "character": utf16_col},
                    });
                    let Ok(res) = client.request("textDocument/definition", params, QUERY_TIMEOUT) else {
                        return Ok(None);
                    };
                    let locs = parse_locations(&res);
                    Ok(Some(format_locations(cwd, &locs, "no definition found", 20)))
                }
                "references" => {
                    let params = json!({
                        "textDocument": {"uri": uri},
                        "position": {"line": line0, "character": utf16_col},
                        "context": {"includeDeclaration": true},
                    });
                    let Ok(res) = client.request("textDocument/references", params, QUERY_TIMEOUT) else {
                        return Ok(None);
                    };
                    let locs = parse_locations(&res);
                    Ok(Some(format_locations(cwd, &locs, "no references found", 50)))
                }
                "hover" => {
                    let params = json!({
                        "textDocument": {"uri": uri},
                        "position": {"line": line0, "character": utf16_col},
                    });
                    let Ok(res) = client.request("textDocument/hover", params, QUERY_TIMEOUT) else {
                        return Ok(None);
                    };
                    Ok(Some(format_hover(&res)))
                }
                _ => unreachable!(),
            }
        }
        "outline" => {
            let abs_path = resolve_abs_path(cwd, path.unwrap());
            let Some((lang, spec)) = detect_server_for_path(&abs_path) else {
                return Ok(None);
            };
            let root = find_workspace_root(&abs_path, cwd, lang.root_markers);
            let Ok(client) = get_or_start_client(&root, &spec) else {
                return Ok(None);
            };

            let uri = path_to_uri(&abs_path);
            let uri_key = normalize_uri(&uri);
            if client.sync_document(&abs_path, &uri, &uri_key, false).is_err() {
                return Ok(None);
            }

            let params = json!({"textDocument": {"uri": uri}});
            let Ok(res) = client.request("textDocument/documentSymbol", params, QUERY_TIMEOUT) else {
                return Ok(None);
            };
            Ok(Some(format_document_symbols(cwd, &abs_path, &res)))
        }
        "diagnostics" => {
            if let Some(p) = path {
                let abs_path = resolve_abs_path(cwd, p);
                let Some((lang, spec)) = detect_server_for_path(&abs_path) else {
                    return Ok(None);
                };
                let root = find_workspace_root(&abs_path, cwd, lang.root_markers);
                let Ok(client) = get_or_start_client(&root, &spec) else {
                    return Ok(None);
                };

                let uri = path_to_uri(&abs_path);
                let uri_key = normalize_uri(&uri);
                let prev_gen = client.diag_gen_for(&uri_key);
                let prev_ver = client.doc_version(&uri_key);
                let Ok(doc_ver) = client.sync_document(&abs_path, &uri, &uri_key, false) else {
                    return Ok(None);
                };
                if prev_ver != Some(doc_ver) || prev_gen == 0 {
                    let _ = client.wait_for_diagnostics(&uri_key, prev_gen, doc_ver, POST_EDIT_DIAG_WAIT);
                }

                let mut diags = client.cached_diags_for(&uri_key);
                if diags.is_empty() && client.supports_pull_diagnostics() {
                    if let Ok(res) = client.request(
                        "textDocument/diagnostic",
                        json!({"textDocument": {"uri": uri}}),
                        QUERY_TIMEOUT,
                    ) {
                        if let Some(arr) = res["items"].as_array() {
                            diags = arr.iter().filter_map(parse_diagnostic).collect();
                        }
                    }
                }
                Ok(Some(format_query_file_diagnostics(cwd, &abs_path, &diags)))
            } else {
                let clients = clients_for_workspace(cwd);
                if clients.is_empty() {
                    return Ok(None);
                }
                Ok(Some(format_workspace_diagnostics(cwd, &clients)))
            }
        }
        "symbols" => {
            let client = if let Some(p) = path {
                let abs_path = resolve_abs_path(cwd, p);
                let Some((lang, spec)) = detect_server_for_path(&abs_path) else {
                    return Ok(None);
                };
                let root = find_workspace_root(&abs_path, cwd, lang.root_markers);
                match get_or_start_client(&root, &spec) {
                    Ok(c) => c,
                    Err(_) => return Ok(None),
                }
            } else {
                let clients = clients_for_workspace(cwd);
                let Some(c) = clients.into_iter().next() else {
                    return Ok(None);
                };
                c
            };

            let q = query_str.unwrap_or("");
            let Ok(res) = client.request("workspace/symbol", json!({"query": q}), QUERY_TIMEOUT) else {
                return Ok(None);
            };
            Ok(Some(format_workspace_symbols(cwd, &res)))
        }
        _ => unreachable!(),
    }
}

/// Human-readable status of active & detected LSP servers and current diagnostic counts (for `/lsp`).
#[allow(dead_code)]
pub fn status(cwd: &Path) -> String {
    let mut out = String::new();
    let enabled = is_enabled();
    out.push_str(if enabled { "LSP: enabled\n" } else { "LSP: disabled\n" });

    let (active, failed) = {
        let reg = registry().lock().unwrap_or_else(|e| e.into_inner());
        let mut active: Vec<(ClientKey, Arc<LspClient>)> = reg
            .clients
            .iter()
            .filter(|(_, c)| c.is_alive())
            .map(|(k, c)| (k.clone(), c.clone()))
            .collect();
        active.sort_by(|a, b| a.0.server_id.cmp(&b.0.server_id).then_with(|| a.0.root.cmp(&b.0.root)));

        let mut failed: Vec<(ClientKey, String)> = reg
            .failed
            .iter()
            .filter(|(_, (t, _))| t.elapsed() < FAIL_COOLDOWN)
            .map(|(k, (_, msg))| (k.clone(), msg.clone()))
            .collect();
        failed.sort_by(|a, b| a.0.server_id.cmp(&b.0.server_id));
        (active, failed)
    };

    if active.is_empty() {
        out.push_str("active: none (starts lazily on first edit or query)\n");
    } else {
        out.push_str("active:\n");
        for (key, client) in &active {
            let open_docs = client.open_doc_count();
            let (errs, warns, indexing) = client.diag_summary();
            let root_disp = rel_or_abs(cwd, &key.root);
            let idx_note = if indexing { ", indexing…" } else { "" };
            out.push_str(&format!(
                "  {} ({}) — {} open, {} {}, {} {}{}\n",
                key.server_id,
                root_disp,
                open_docs,
                errs,
                plural(errs, "error", "errors"),
                warns,
                plural(warns, "warning", "warnings"),
                idx_note,
            ));
        }
    }

    if !failed.is_empty() {
        out.push_str("failed (cooldown):\n");
        for (key, msg) in &failed {
            out.push_str(&format!("  {} ({}): {}\n", key.server_id, rel_or_abs(cwd, &key.root), msg));
        }
    }

    let abs_cwd = resolve_abs_path(cwd, Path::new("."));
    let mut detected = Vec::new();
    for lang in LANGS {
        if let Some(spec) = detect_server_for_lang(lang) {
            let in_project = has_marker_in_ancestors(&abs_cwd, lang.root_markers);
            if in_project {
                detected.push(format!("{} ({}*)", spec.id, lang.family));
            } else {
                detected.push(format!("{} ({})", spec.id, lang.family));
            }
        }
    }
    if detected.is_empty() {
        out.push_str("available on PATH: none detected");
    } else {
        out.push_str(&format!("available on PATH: {}", detected.join(", ")));
    }

    out
}

/// Compact names of currently running LSP servers (e.g. `["rust-analyzer"]`) for the TUI header/welcome card.
#[allow(dead_code)]
pub fn active_servers() -> Vec<String> {
    let reg = registry().lock().unwrap_or_else(|e| e.into_inner());
    let mut names: Vec<String> = reg
        .clients
        .iter()
        .filter(|(_, c)| c.is_alive())
        .map(|(k, _)| k.server_id.clone())
        .collect();
    names.sort();
    names.dedup();
    names
}

/// Gracefully shut down and clean up all spawned LSP child processes (called on `atom` exit).
#[allow(dead_code)]
pub fn stop_all() {
    let clients: Vec<Arc<LspClient>> = {
        let mut reg = registry().lock().unwrap_or_else(|e| e.into_inner());
        reg.failed.clear();
        reg.clients.drain().map(|(_, c)| c).collect()
    };
    for c in clients {
        c.shutdown();
    }
}

// ---------------------------------------------------------------------------
// Language Detection, PATH Cache, Workspace Root Discovery
// ---------------------------------------------------------------------------

struct LangConfig {
    family: &'static str,
    exts: &'static [&'static str],
    root_markers: &'static [&'static str],
    candidates: &'static [(&'static str, &'static str, &'static [&'static str])],
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ServerSpec {
    id: String,
    cmd: String,
    args: Vec<String>,
}

const LANGS: &[LangConfig] = &[
    LangConfig {
        family: "rust",
        exts: &["rs"],
        root_markers: &["Cargo.toml"],
        candidates: &[("rust-analyzer", "rust-analyzer", &[])],
    },
    LangConfig {
        family: "typescript",
        exts: &["ts", "tsx", "js", "jsx", "mjs", "cjs"],
        root_markers: &["tsconfig.json", "package.json"],
        candidates: &[(
            "typescript-language-server",
            "typescript-language-server",
            &["--stdio"],
        )],
    },
    LangConfig {
        family: "python",
        exts: &["py"],
        root_markers: &["pyproject.toml", "setup.py", "pyrightconfig.json"],
        candidates: &[
            ("basedpyright-langserver", "basedpyright-langserver", &["--stdio"]),
            ("pyright-langserver", "pyright-langserver", &["--stdio"]),
            ("ruff", "ruff", &["server"]),
            ("pylsp", "pylsp", &[]),
        ],
    },
    LangConfig {
        family: "go",
        exts: &["go"],
        root_markers: &["go.mod"],
        candidates: &[("gopls", "gopls", &[])],
    },
    LangConfig {
        family: "c/cpp",
        exts: &["c", "h", "cc", "cpp", "cxx", "hpp"],
        root_markers: &["compile_commands.json", "CMakeLists.txt", ".git"],
        candidates: &[("clangd", "clangd", &[])],
    },
    LangConfig {
        family: "zig",
        exts: &["zig"],
        root_markers: &["build.zig"],
        candidates: &[("zls", "zls", &[])],
    },
];

fn language_id_for_path(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    match ext.as_deref() {
        Some("rs") => "rust",
        Some("ts") => "typescript",
        Some("tsx") => "typescriptreact",
        Some("js" | "mjs" | "cjs") => "javascript",
        Some("jsx") => "javascriptreact",
        Some("py") => "python",
        Some("go") => "go",
        Some("c" | "h") => "c",
        Some("cc" | "cpp" | "cxx" | "hpp") => "cpp",
        Some("zig") => "zig",
        _ => "plaintext",
    }
}

fn lang_for_path(path: &Path) -> Option<&'static LangConfig> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    LANGS.iter().find(|l| l.exts.iter().any(|e| *e == ext))
}

#[cfg(test)]
fn test_spec_override() -> &'static Mutex<Option<ServerSpec>> {
    static OVERRIDE: OnceLock<Mutex<Option<ServerSpec>>> = OnceLock::new();
    OVERRIDE.get_or_init(|| Mutex::new(None))
}

fn detect_server_for_lang(lang: &'static LangConfig) -> Option<ServerSpec> {
    #[cfg(test)]
    if let Some(spec) = test_spec_override().lock().unwrap_or_else(|e| e.into_inner()).clone() {
        return Some(spec);
    }

    for &(id, bin, args) in lang.candidates {
        if let Some(resolved) = find_in_path(bin) {
            return Some(ServerSpec {
                id: id.into(),
                cmd: resolved.to_string_lossy().into_owned(),
                args: args.iter().map(|s| (*s).to_string()).collect(),
            });
        }
    }
    None
}

fn detect_server_for_path(path: &Path) -> Option<(&'static LangConfig, ServerSpec)> {
    let lang = lang_for_path(path)?;
    let spec = detect_server_for_lang(lang)?;
    Some((lang, spec))
}

struct BinCache {
    path_env: OsString,
    bins: HashMap<String, Option<PathBuf>>,
}

fn bin_cache() -> &'static Mutex<BinCache> {
    static CACHE: OnceLock<Mutex<BinCache>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(BinCache {
            path_env: OsString::new(),
            bins: HashMap::new(),
        })
    })
}

fn find_in_path(bin: &str) -> Option<PathBuf> {
    let p = Path::new(bin);
    if p.components().count() > 1 {
        return is_executable_file(p).then(|| p.to_path_buf());
    }

    let path_env = std::env::var_os("PATH").unwrap_or_default();
    let mut cache = bin_cache().lock().unwrap_or_else(|e| e.into_inner());
    if cache.path_env != path_env {
        cache.path_env = path_env.clone();
        cache.bins.clear();
    }
    if let Some(cached) = cache.bins.get(bin) {
        return cached.clone();
    }

    let found = search_path_dirs(&path_env, bin);
    cache.bins.insert(bin.to_string(), found.clone());
    found
}

fn search_path_dirs(path_env: &OsString, bin: &str) -> Option<PathBuf> {
    for dir in std::env::split_paths(path_env) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        #[cfg(windows)]
        {
            if Path::new(bin).extension().is_some() {
                let direct = dir.join(bin);
                if is_executable_file(&direct) {
                    return Some(direct);
                }
            } else {
                // On Windows, prefer executable extensions (.exe/.cmd/.bat/.com) so we
                // never pick up extensionless POSIX shell shims created by npm.
                for ext in ["exe", "cmd", "bat", "com"] {
                    let cand = dir.join(format!("{bin}.{ext}"));
                    if is_executable_file(&cand) {
                        return Some(cand);
                    }
                }
            }
        }
        #[cfg(not(windows))]
        {
            let direct = dir.join(bin);
            if is_executable_file(&direct) {
                return Some(direct);
            }
        }
    }
    None
}

fn is_executable_file(p: &Path) -> bool {
    #[cfg(unix)]
    {
        fs::metadata(p).is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
    }
    #[cfg(not(unix))]
    {
        fs::metadata(p).is_ok_and(|m| m.is_file())
    }
}

fn has_marker_in_ancestors(start_dir: &Path, markers: &[&str]) -> bool {
    start_dir
        .ancestors()
        .any(|dir| markers.iter().any(|m| dir.join(m).exists()))
}

fn find_workspace_root(file_path: &Path, cwd: &Path, markers: &[&str]) -> PathBuf {
    let start_dir = if file_path.is_dir() {
        file_path
    } else {
        file_path.parent().unwrap_or(cwd)
    };
    for dir in start_dir.ancestors() {
        if markers.iter().any(|m| dir.join(m).exists()) {
            return canonical_or_lexical(dir);
        }
    }
    canonical_or_lexical(cwd)
}

/// Find active clients relevant to `cwd`, or lazily start one if `cwd` matches a known project root.
fn clients_for_workspace(cwd: &Path) -> Vec<Arc<LspClient>> {
    let abs_cwd = canonical_or_lexical(cwd);
    let existing: Vec<Arc<LspClient>> = {
        let reg = registry().lock().unwrap_or_else(|e| e.into_inner());
        reg.clients
            .iter()
            .filter(|(k, c)| c.is_alive() && (abs_cwd.starts_with(&k.root) || k.root.starts_with(&abs_cwd)))
            .map(|(_, c)| c.clone())
            .collect()
    };
    if !existing.is_empty() {
        return existing;
    }

    for lang in LANGS {
        // Avoid matching `.git` alone for C/C++ unless C/C++ specific markers exist.
        let primary_markers: Vec<&str> = lang
            .root_markers
            .iter()
            .copied()
            .filter(|m| *m != ".git")
            .collect();
        if primary_markers.is_empty() {
            continue;
        }
        if has_marker_in_ancestors(&abs_cwd, &primary_markers) {
            if let Some(spec) = detect_server_for_lang(lang) {
                let root = find_workspace_root(&abs_cwd, &abs_cwd, &primary_markers);
                if let Ok(client) = get_or_start_client(&root, &spec) {
                    return vec![client];
                }
            }
        }
    }
    Vec::new()
}

// ---------------------------------------------------------------------------
// URI & UTF-16 Coordinate Utilities
// ---------------------------------------------------------------------------

fn strip_win_verbatim(s: &str) -> &str {
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        // Keep indicator via caller if needed; fallback handled in path_to_uri
        return rest;
    }
    s.strip_prefix(r"\\?\").unwrap_or(s)
}

fn is_windows_drive_path(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 2
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && (b.len() == 2 || b[2] == b'/' || b[2] == b'\\')
}

fn is_uri_pchar_unencoded(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'-' | b'.' | b'_' | b'~' | b'!' | b'$' | b'&' | b'\'' | b'(' | b')' | b'*' | b'+' | b',' | b';' | b'=' | b':' | b'@'
        )
}

fn percent_encode_segment(seg: &str, out: &mut String) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for &b in seg.as_bytes() {
        if is_uri_pchar_unencoded(b) {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
}

fn percent_decode_bytes(s: &str) -> Vec<u8> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Convert a filesystem path to a `file://` URI (supports Unix, Windows drive paths, UNC, and percent-encoding).
fn path_to_uri(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let mut out = String::with_capacity(raw.len() + 16);

    let unc = raw.strip_prefix(r"\\?\UNC\").or_else(|| {
        if !raw.starts_with(r"\\?\") && !raw.starts_with(r"\\.\") {
            raw.strip_prefix(r"\\")
        } else {
            None
        }
    });
    if let Some(unc) = unc {
        let normalized = unc.replace('\\', "/");
        out.push_str("file://");
        for (i, seg) in normalized.split('/').enumerate() {
            if i > 0 {
                out.push('/');
            }
            percent_encode_segment(seg, &mut out);
        }
        return out;
    }

    let clean = strip_win_verbatim(&raw);
    if is_windows_drive_path(clean) {
        let normalized = clean.replace('\\', "/");
        out.push_str("file:///");
        // Drive letter + colon (e.g. `C:`)
        out.push_str(&normalized[..2]);
        let rest = &normalized[2..];
        if !rest.is_empty() {
            for seg in rest.split('/') {
                if seg.is_empty() {
                    continue;
                }
                out.push('/');
                percent_encode_segment(seg, &mut out);
            }
            if normalized.ends_with('/') {
                out.push('/');
            }
        }
        return out;
    }

    let normalized = clean.replace('\\', "/");
    out.push_str("file://");
    if !normalized.starts_with('/') {
        out.push('/');
    }
    for (i, seg) in normalized.split('/').enumerate() {
        if i > 0 {
            out.push('/');
        }
        percent_encode_segment(seg, &mut out);
    }
    out
}

/// Convert a `file://` URI back to a filesystem `PathBuf`.
fn uri_to_path(uri: &str) -> Option<PathBuf> {
    if !uri
        .as_bytes()
        .get(..7)
        .is_some_and(|b| b.eq_ignore_ascii_case(b"file://"))
    {
        return None;
    }
    let mut rest = &uri[7..];
    if let Some(i) = rest.find(['?', '#']) {
        rest = &rest[..i];
    }

    let mut is_unc = false;
    if rest.starts_with("localhost/") {
        rest = &rest["localhost".len()..];
    } else if !rest.starts_with('/') {
        if rest.is_empty() {
            return None;
        }
        is_unc = true;
    }

    let decoded_bytes = percent_decode_bytes(rest);
    let decoded = String::from_utf8(decoded_bytes).ok()?;

    if is_unc {
        #[cfg(windows)]
        return Some(PathBuf::from(format!(r"\\{}", decoded.replace('/', "\\"))));
        #[cfg(not(windows))]
        return Some(PathBuf::from(format!("//{decoded}")));
    }

    // Windows drive URI: `/C:/foo/bar` or `/c:/foo/bar`
    if let Some(after_slash) = decoded.strip_prefix('/') {
        if is_windows_drive_path(after_slash) {
            #[cfg(windows)]
            return Some(PathBuf::from(after_slash.replace('/', "\\")));
            #[cfg(not(windows))]
            return Some(PathBuf::from(after_slash));
        }
    }

    Some(PathBuf::from(decoded))
}

/// Canonicalize URI keys so equivalent representations (e.g. `%3A` vs `:`, symlinks) collide cleanly.
fn normalize_uri(uri: &str) -> String {
    let Some(path) = uri_to_path(uri) else {
        return uri.to_string();
    };
    let canon = canonical_or_lexical(&path);
    let mut out = path_to_uri(&canon);
    // Normalize drive letter casing in Windows URIs (`file:///c:/...` -> `file:///C:/...`).
    if out.len() >= 10
        && out.starts_with("file:///")
        && out.as_bytes()[8].is_ascii_alphabetic()
        && out.as_bytes()[9] == b':'
    {
        let drive = (out.as_bytes()[8] as char).to_ascii_uppercase();
        out.replace_range(8..9, &drive.to_string());
    }
    out
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn canonical_or_lexical(path: &Path) -> PathBuf {
    let resolved = fs::canonicalize(path)
        .or_else(|_| {
            let parent = path.parent().ok_or_else(|| io::Error::other("no parent"))?;
            let name = path.file_name().ok_or_else(|| io::Error::other("no file name"))?;
            Ok::<PathBuf, io::Error>(fs::canonicalize(parent)?.join(name))
        })
        .unwrap_or_else(|_| normalize_lexical(path));

    let raw = resolved.to_string_lossy();
    if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        if !stripped.starts_with("UNC\\") {
            return PathBuf::from(stripped);
        }
    }
    resolved
}

fn resolve_abs_path(cwd: &Path, path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    canonical_or_lexical(&joined)
}

/// Convert a 1-based UTF-8 character column on `line_text` to a 0-based UTF-16 LSP column offset.
fn utf8_to_utf16_col(line_text: &str, col_1based: usize) -> u32 {
    if col_1based <= 1 {
        return 0;
    }
    let mut utf16 = 0u32;
    for ch in line_text.chars().take(col_1based - 1) {
        utf16 = utf16.saturating_add(ch.len_utf16() as u32);
    }
    utf16
}

/// Convert a 0-based UTF-16 LSP column offset on `line_text` to a 1-based UTF-8 character column.
fn utf16_to_utf8_col(line_text: &str, utf16_col: u32) -> usize {
    let mut utf16_acc = 0u32;
    let mut char_idx = 0usize;
    for ch in line_text.chars() {
        let len = ch.len_utf16() as u32;
        if utf16_acc.saturating_add(len) > utf16_col {
            break;
        }
        utf16_acc = utf16_acc.saturating_add(len);
        char_idx += 1;
    }
    char_idx + 1
}

// ---------------------------------------------------------------------------
// JSON-RPC 2.0 Framing over Stdio
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
enum RpcReadError {
    Io,
    Framing,
    Json,
}

fn encode_rpc_message(msg: &Value) -> io::Result<Vec<u8>> {
    let body = serde_json::to_vec(msg).map_err(io::Error::other)?;
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    let mut frame = Vec::with_capacity(header.len() + body.len());
    frame.extend_from_slice(header.as_bytes());
    frame.extend_from_slice(&body);
    Ok(frame)
}

#[cfg(test)]
fn write_rpc_message<W: Write>(w: &mut W, msg: &Value) -> io::Result<()> {
    let frame = encode_rpc_message(msg)?;
    w.write_all(&frame)?;
    w.flush()
}

/// Bounded `\n`-terminated header line read (capped at `MAX_HEADER_LINE_BYTES`).
fn read_header_line<R: BufRead>(r: &mut R, buf: &mut Vec<u8>) -> Result<usize, RpcReadError> {
    buf.clear();
    let mut total = 0usize;
    loop {
        let avail = match r.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(RpcReadError::Io),
        };
        if avail.is_empty() {
            return Ok(total);
        }
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if total + take > MAX_HEADER_LINE_BYTES {
                return Err(RpcReadError::Framing);
            }
            buf.extend_from_slice(&avail[..take]);
            r.consume(take);
            return Ok(total + take);
        }
        let avail_len = avail.len();
        if total + avail_len > MAX_HEADER_LINE_BYTES {
            return Err(RpcReadError::Framing);
        }
        buf.extend_from_slice(avail);
        r.consume(avail_len);
        total += avail_len;
    }
}

fn read_rpc_message<R: BufRead>(r: &mut R) -> Result<Option<Value>, RpcReadError> {
    let mut content_length: Option<usize> = None;
    let mut header_buf = Vec::with_capacity(64);
    let mut header_lines = 0usize;

    loop {
        let n = read_header_line(r, &mut header_buf)?;
        if n == 0 {
            return Ok(None);
        }
        let line = String::from_utf8_lossy(&header_buf);
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            if content_length.is_some() {
                break;
            }
            if header_lines > 0 {
                return Err(RpcReadError::Framing);
            }
            continue;
        }
        header_lines += 1;
        if header_lines > MAX_HEADER_LINES {
            return Err(RpcReadError::Framing);
        }
        if let Some((name, val)) = trimmed.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                let len = val.trim().parse::<usize>().map_err(|_| RpcReadError::Framing)?;
                content_length = Some(len);
            }
        }
    }

    let len = content_length.ok_or(RpcReadError::Framing)?;
    if len > MAX_FRAME_BYTES {
        return Err(RpcReadError::Framing);
    }

    let mut body = vec![0u8; len];
    r.read_exact(&mut body).map_err(|_| RpcReadError::Io)?;
    let val = serde_json::from_slice::<Value>(&body).map_err(|_| RpcReadError::Json)?;
    Ok(Some(val))
}

// ---------------------------------------------------------------------------
// LSP Client & Diagnostics Cache
// ---------------------------------------------------------------------------

type PendingMap = Arc<Mutex<HashMap<u64, mpsc::Sender<Value>>>>;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Diagnostic {
    line: u32,
    col: u32,
    severity: u8,
    code: Option<String>,
    message: String,
}

#[derive(Debug, Clone)]
struct UriDiags {
    diag_gen: u64,
    version: Option<i32>,
    items: Vec<Diagnostic>,
}

#[derive(Default)]
struct DiagStore {
    by_uri: HashMap<String, UriDiags>,
    active_progress: HashSet<String>,
    dead: bool,
}

struct DiagState {
    store: Mutex<DiagStore>,
    cond: Condvar,
}

impl DiagState {
    fn new() -> Self {
        Self {
            store: Mutex::new(DiagStore::default()),
            cond: Condvar::new(),
        }
    }
}

struct OpenDoc {
    version: i32,
    len: usize,
    hash: u64,
}

struct LspClient {
    server_id: String,
    writer: Mutex<mpsc::Sender<Vec<u8>>>,
    pending: PendingMap,
    diags: Arc<DiagState>,
    docs: Mutex<HashMap<String, OpenDoc>>,
    child: Mutex<Child>,
    next_id: AtomicU64,
    alive: Arc<AtomicBool>,
    pull_diagnostics: AtomicBool,
    save_include_text: AtomicBool,
}

impl LspClient {
    fn start(root: &Path, spec: &ServerSpec) -> Res<Arc<Self>> {
        let mut command = Command::new(&spec.cmd);
        command
            .args(&spec.args)
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        #[cfg(unix)]
        {
            unsafe extern "C" {
                fn setpgid(pid: i32, pgid: i32) -> i32;
            }
            // SAFETY: setpgid is async-signal-safe and isolates the LSP server
            // into its own process group for clean tree termination.
            unsafe {
                command.pre_exec(|| {
                    setpgid(0, 0);
                    Ok(())
                });
            }
        }
        #[cfg(windows)]
        command.creation_flags(0x0800_0000 | 0x0000_0200);

        let mut child = command
            .spawn()
            .map_err(|e| format!("failed to spawn {}: {e}", spec.cmd))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| format!("{}: missing stdin pipe", spec.id))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| format!("{}: missing stdout pipe", spec.id))?;

        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let diags = Arc::new(DiagState::new());
        let alive = Arc::new(AtomicBool::new(true));

        let root_uri = path_to_uri(root);
        let root_name = root
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("workspace")
            .to_string();

        let (writer_tx, writer_rx) = mpsc::channel::<Vec<u8>>();
        spawn_writer_thread(stdin, writer_rx, alive.clone());
        spawn_reader_thread(
            stdout,
            writer_tx.clone(),
            pending.clone(),
            diags.clone(),
            alive.clone(),
            root_uri.clone(),
            root_name.clone(),
        );

        let client = Arc::new(Self {
            server_id: spec.id.clone(),
            writer: Mutex::new(writer_tx),
            pending,
            diags,
            docs: Mutex::new(HashMap::new()),
            child: Mutex::new(child),
            next_id: AtomicU64::new(1),
            alive,
            pull_diagnostics: AtomicBool::new(false),
            save_include_text: AtomicBool::new(false),
        });

        let init_params = json!({
            "processId": std::process::id(),
            "clientInfo": {
                "name": "atom",
                "version": env!("CARGO_PKG_VERSION"),
            },
            "rootPath": root.to_string_lossy(),
            "rootUri": root_uri,
            "workspaceFolders": [{
                "uri": root_uri,
                "name": root_name,
            }],
            "capabilities": {
                "general": {
                    "positionEncodings": ["utf-16"],
                },
                "textDocument": {
                    "synchronization": {
                        "dynamicRegistration": false,
                        "willSave": false,
                        "willSaveWaitUntil": false,
                        "didSave": true,
                    },
                    "publishDiagnostics": {
                        "relatedInformation": false,
                        "versionSupport": true,
                    },
                    "hover": {
                        "contentFormat": ["plaintext", "markdown"],
                    },
                    "definition": {
                        "linkSupport": true,
                    },
                    "references": {},
                    "documentSymbol": {
                        "hierarchicalDocumentSymbolSupport": true,
                    },
                },
                "workspace": {
                    "workspaceFolders": true,
                    "symbol": {},
                    "configuration": true,
                },
                "window": {
                    "workDoneProgress": true,
                },
            },
        });

        let init_res = client.request("initialize", init_params, INIT_TIMEOUT)?;
        if !init_res["capabilities"]["diagnosticProvider"].is_null() {
            client.pull_diagnostics.store(true, Ordering::Relaxed);
        }
        if init_res["capabilities"]["textDocumentSync"]["save"]["includeText"]
            .as_bool()
            .unwrap_or(false)
        {
            client.save_include_text.store(true, Ordering::Relaxed);
        }
        client.notify("initialized", json!({}))?;
        Ok(client)
    }

    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    fn supports_pull_diagnostics(&self) -> bool {
        self.pull_diagnostics.load(Ordering::Relaxed)
    }

    fn enqueue_message(&self, method: &str, msg: &Value) -> Res<()> {
        let frame = encode_rpc_message(msg)
            .map_err(|e| format!("{}: encode failed for {method}: {e}", self.server_id))?;
        let tx = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        tx.send(frame)
            .map_err(|_| format!("{}: write failed for {method}: writer closed", self.server_id))
    }

    fn request(&self, method: &str, params: Value, timeout: Duration) -> Res<Value> {
        if !self.is_alive() {
            return Err(format!("LSP server {} is not running", self.server_id));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let (tx, rx) = mpsc::channel();
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, tx);

        if let Err(e) = self.enqueue_message(method, &msg) {
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            return Err(e);
        }

        match rx.recv_timeout(timeout) {
            Ok(resp) => match resp.get("error") {
                Some(err) if !err.is_null() => {
                    let message = err["message"]
                        .as_str()
                        .map(String::from)
                        .unwrap_or_else(|| err.to_string());
                    Err(format!("{}: {method}: {message}", self.server_id))
                }
                _ => Ok(resp.get("result").cloned().unwrap_or(Value::Null)),
            },
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(format!("LSP server {} stopped during {method}", self.server_id))
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
                let _ = self.notify("$/cancelRequest", json!({"id": id}));
                Err(format!("LSP server {} timed out on {method}", self.server_id))
            }
        }
    }

    fn notify(&self, method: &str, params: Value) -> Res<()> {
        if !self.is_alive() {
            return Err(format!("LSP server {} is not running", self.server_id));
        }
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        self.enqueue_message(method, &msg)
    }

    fn doc_version(&self, uri_key: &str) -> Option<i32> {
        self.docs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(uri_key)
            .map(|d| d.version)
    }

    fn open_doc_count(&self) -> usize {
        self.docs.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Synchronize a file on disk with the server.
    /// First touch sends `textDocument/didOpen` (version 1).
    /// Subsequent edits (when `force_change` or content changed) send `textDocument/didChange` + `textDocument/didSave`.
    fn sync_document(&self, path: &Path, uri: &str, uri_key: &str, force_change: bool) -> Res<i32> {
        // Hold `self.docs` while enqueuing notifications (strict lock order: `docs` -> `writer`)
        // so concurrent callers cannot send out-of-order document versions, and commit state
        // only after enqueue succeeds.
        let mut docs = self.docs.lock().unwrap_or_else(|e| e.into_inner());
        let text = fs::read_to_string(path).map_err(|e| format!("failed to read {}: {e}", path.display()))?;
        let hash = fnv1a64(text.as_bytes());
        let len = text.len();

        if let Some(doc) = docs.get_mut(uri_key) {
            if !force_change && doc.len == len && doc.hash == hash {
                return Ok(doc.version);
            }
            let next_ver = doc.version.saturating_add(1);
            self.notify(
                "textDocument/didChange",
                json!({
                    "textDocument": {
                        "uri": uri,
                        "version": next_ver,
                    },
                    "contentChanges": [{
                        "text": text,
                    }],
                }),
            )?;
            let save_params = if self.save_include_text.load(Ordering::Relaxed) {
                json!({
                    "textDocument": {"uri": uri},
                    "text": text,
                })
            } else {
                json!({
                    "textDocument": {"uri": uri},
                })
            };
            self.notify("textDocument/didSave", save_params)?;
            doc.version = next_ver;
            doc.len = len;
            doc.hash = hash;
            Ok(next_ver)
        } else {
            let lang_id = language_id_for_path(path);
            self.notify(
                "textDocument/didOpen",
                json!({
                    "textDocument": {
                        "uri": uri,
                        "languageId": lang_id,
                        "version": 1,
                        "text": text,
                    },
                }),
            )?;
            docs.insert(
                uri_key.to_string(),
                OpenDoc {
                    version: 1,
                    len,
                    hash,
                },
            );
            Ok(1)
        }
    }

    fn diag_gen_for(&self, uri_key: &str) -> u64 {
        let store = self.diags.store.lock().unwrap_or_else(|e| e.into_inner());
        store.by_uri.get(uri_key).map_or(0, |u| u.diag_gen)
    }

    fn cached_diags_for(&self, uri_key: &str) -> Vec<Diagnostic> {
        let store = self.diags.store.lock().unwrap_or_else(|e| e.into_inner());
        store
            .by_uri
            .get(uri_key)
            .map(|u| u.items.clone())
            .unwrap_or_default()
    }

    fn all_cached_diags(&self) -> Vec<(String, Vec<Diagnostic>)> {
        let store = self.diags.store.lock().unwrap_or_else(|e| e.into_inner());
        store
            .by_uri
            .iter()
            .filter(|(_, u)| !u.items.is_empty())
            .map(|(k, u)| (k.clone(), u.items.clone()))
            .collect()
    }

    fn diag_summary(&self) -> (usize, usize, bool) {
        let store = self.diags.store.lock().unwrap_or_else(|e| e.into_inner());
        let mut errs = 0;
        let mut warns = 0;
        for u in store.by_uri.values() {
            for d in &u.items {
                match d.severity {
                    1 => errs += 1,
                    2 => warns += 1,
                    _ => {}
                }
            }
        }
        (errs, warns, !store.active_progress.is_empty())
    }

    fn wait_for_diagnostics(
        &self,
        uri_key: &str,
        prev_gen: u64,
        expected_version: i32,
        timeout: Duration,
    ) -> Option<Vec<Diagnostic>> {
        let deadline = Instant::now() + timeout;
        let mut store = self.diags.store.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(entry) = store.by_uri.get(uri_key) {
                let version_ok = entry.version.is_none_or(|v| v >= expected_version);
                if entry.diag_gen > prev_gen && version_ok {
                    return Some(entry.items.clone());
                }
            }
            if store.dead {
                return None;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let (next_store, res) = self
                .diags
                .cond
                .wait_timeout(store, remaining)
                .unwrap_or_else(|e| e.into_inner());
            store = next_store;
            if res.timed_out() {
                if let Some(entry) = store.by_uri.get(uri_key) {
                    let version_ok = entry.version.is_none_or(|v| v >= expected_version);
                    if entry.diag_gen > prev_gen && version_ok {
                        return Some(entry.items.clone());
                    }
                }
                return None;
            }
        }
    }

    fn shutdown(&self) {
        let was_alive = self.alive.swap(false, Ordering::SeqCst);
        if was_alive {
            // Best-effort LSP shutdown handshake before forcefully killing the process group.
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            let (tx, rx) = mpsc::channel();
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id, tx);
            let shutdown_msg = json!({"jsonrpc": "2.0", "id": id, "method": "shutdown", "params": null});
            let wrote = self.enqueue_message("shutdown", &shutdown_msg).is_ok();
            if wrote {
                let _ = rx.recv_timeout(SHUTDOWN_TIMEOUT);
                self.pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
                let exit_msg = json!({"jsonrpc": "2.0", "method": "exit", "params": null});
                let _ = self.enqueue_message("exit", &exit_msg);
            } else {
                self.pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
            }

            let deadline = Instant::now() + EXIT_GRACE;
            loop {
                {
                    let mut ch = self.child.lock().unwrap_or_else(|e| e.into_inner());
                    if !matches!(ch.try_wait(), Ok(None)) {
                        return;
                    }
                }
                if Instant::now() >= deadline {
                    break;
                }
                thread::sleep(Duration::from_millis(15));
            }
        }

        self.terminate_process();
    }

    fn terminate_process(&self) {
        let mut ch = self.child.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(ch.try_wait(), Ok(None)) {
            let pid = ch.id();
            #[cfg(unix)]
            {
                unsafe extern "C" {
                    fn killpg(pgrp: i32, sig: i32) -> i32;
                }
                // SAFETY: sending SIGKILL to the child's own process group created via setpgid(0, 0)
                // while the child is still alive and unreaped (PID cannot be recycled).
                unsafe {
                    killpg(pid as i32, 9);
                }
            }
            #[cfg(windows)]
            {
                let _ = Command::new("taskkill")
                    .args(["/T", "/F", "/PID", &pid.to_string()])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            let _ = ch.kill();
            let _ = ch.wait();
        }
    }
}

impl Drop for LspClient {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn spawn_writer_thread(
    mut stdin: ChildStdin,
    rx: mpsc::Receiver<Vec<u8>>,
    alive: Arc<AtomicBool>,
) {
    thread::spawn(move || {
        while let Ok(frame) = rx.recv() {
            if stdin.write_all(&frame).is_err() || stdin.flush().is_err() {
                alive.store(false, Ordering::SeqCst);
                break;
            }
        }
    });
}

fn spawn_reader_thread(
    stdout: ChildStdout,
    writer: mpsc::Sender<Vec<u8>>,
    pending: PendingMap,
    diags: Arc<DiagState>,
    alive: Arc<AtomicBool>,
    root_uri: String,
    root_name: String,
) {
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        loop {
            match read_rpc_message(&mut reader) {
                Ok(Some(msg)) => {
                    handle_incoming_message(&msg, &writer, &pending, &diags, &root_uri, &root_name);
                }
                Ok(None) => break,
                // Body was fully consumed, so stream framing stays synchronized; skip malformed JSON.
                Err(RpcReadError::Json) => continue,
                // I/O or framing/oversize error leaves the stream desynchronized; stop and mark dead.
                Err(RpcReadError::Io | RpcReadError::Framing) => break,
            }
        }

        alive.store(false, Ordering::SeqCst);
        pending.lock().unwrap_or_else(|e| e.into_inner()).clear();
        {
            let mut store = diags.store.lock().unwrap_or_else(|e| e.into_inner());
            store.dead = true;
            store.active_progress.clear();
        }
        diags.cond.notify_all();
    });
}

fn handle_incoming_message(
    msg: &Value,
    writer: &mpsc::Sender<Vec<u8>>,
    pending: &PendingMap,
    diags: &Arc<DiagState>,
    root_uri: &str,
    root_name: &str,
) {
    let has_method = msg.get("method").and_then(Value::as_str).is_some();
    let has_id = msg.get("id").is_some_and(|v| !v.is_null());

    if has_method && has_id {
        // Server-to-client request: enqueue reply on non-blocking writer channel so the
        // reader thread never blocks on stdin pipe backpressure.
        let reply = build_server_request_reply(msg, root_uri, root_name);
        if let Ok(frame) = encode_rpc_message(&reply) {
            let _ = writer.send(frame);
        }
        return;
    }

    if has_method {
        // Server-to-client notification.
        match msg["method"].as_str() {
            Some("textDocument/publishDiagnostics") => {
                if let Some(params) = msg.get("params") {
                    if let Some(uri) = params["uri"].as_str() {
                        let version = params["version"].as_i64().map(|v| v as i32);
                        let items: Vec<Diagnostic> = params["diagnostics"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(parse_diagnostic)
                            .collect();
                        let key = normalize_uri(uri);
                        {
                            let mut store = diags.store.lock().unwrap_or_else(|e| e.into_inner());
                            let next_gen = store.by_uri.get(&key).map_or(1, |u| u.diag_gen + 1);
                            store.by_uri.insert(
                                key,
                                UriDiags {
                                    diag_gen: next_gen,
                                    version,
                                    items,
                                },
                            );
                        }
                        diags.cond.notify_all();
                    }
                }
            }
            Some("$/progress") => {
                if let Some(params) = msg.get("params") {
                    let token = match &params["token"] {
                        Value::String(s) => Some(s.clone()),
                        Value::Number(n) => Some(n.to_string()),
                        _ => None,
                    };
                    if let Some(tok) = token {
                        let kind = params["value"]["kind"].as_str();
                        let mut store = diags.store.lock().unwrap_or_else(|e| e.into_inner());
                        match kind {
                            Some("begin") => {
                                store.active_progress.insert(tok);
                            }
                            Some("end") => {
                                store.active_progress.remove(&tok);
                            }
                            _ => {}
                        }
                    }
                }
            }
            _ => {}
        }
        return;
    }

    // Response to a client request.
    if let Some(id) = msg["id"]
        .as_u64()
        .or_else(|| msg["id"].as_str().and_then(|s| s.parse::<u64>().ok()))
    {
        if let Some(tx) = pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id)
        {
            let _ = tx.send(msg.clone());
        }
    }
}

fn build_server_request_reply(msg: &Value, root_uri: &str, root_name: &str) -> Value {
    let id = &msg["id"];
    let result = match msg["method"].as_str() {
        Some("workspace/configuration") => match msg["params"]["items"].as_array() {
            Some(items) => Value::Array(vec![Value::Null; items.len()]),
            None => Value::Null,
        },
        Some("workspace/workspaceFolders") => json!([{"uri": root_uri, "name": root_name}]),
        _ => Value::Null,
    };
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

// ---------------------------------------------------------------------------
// Global Client Registry (with Coalesced Lazy Start & Failure Cooldown)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ClientKey {
    root: PathBuf,
    server_id: String,
}

#[derive(Default)]
struct Registry {
    clients: HashMap<ClientKey, Arc<LspClient>>,
    starting: HashMap<ClientKey, Arc<(Mutex<bool>, Condvar)>>,
    failed: HashMap<ClientKey, (Instant, String)>,
}

fn registry() -> &'static Mutex<Registry> {
    static REG: OnceLock<Mutex<Registry>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(Registry::default()))
}

fn get_or_start_client(root: &Path, spec: &ServerSpec) -> Res<Arc<LspClient>> {
    let key = ClientKey {
        root: canonical_or_lexical(root),
        server_id: spec.id.clone(),
    };

    loop {
        let wait_gate = {
            let mut reg = registry().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(client) = reg.clients.get(&key) {
                if client.is_alive() {
                    return Ok(client.clone());
                }
                reg.clients.remove(&key);
            }
            if let Some((failed_at, reason)) = reg.failed.get(&key) {
                if failed_at.elapsed() < FAIL_COOLDOWN {
                    return Err(reason.clone());
                }
                reg.failed.remove(&key);
            }
            if let Some(gate) = reg.starting.get(&key) {
                Some(gate.clone())
            } else {
                let gate = Arc::new((Mutex::new(false), Condvar::new()));
                reg.starting.insert(key.clone(), gate);
                None
            }
        };

        if let Some(gate) = wait_gate {
            let (lock, cond) = &*gate;
            let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
            let deadline = Instant::now() + INIT_TIMEOUT + Duration::from_secs(1);
            while !*done {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(format!("timed out waiting for {} startup", spec.id));
                }
                done = cond
                    .wait_timeout(done, left)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
            continue;
        }

        // We own the startup slot for `key` (outside the registry lock!).
        let start_res = LspClient::start(&key.root, spec);

        let gate = {
            let mut reg = registry().lock().unwrap_or_else(|e| e.into_inner());
            let gate = reg.starting.remove(&key);
            match &start_res {
                Ok(client) => {
                    reg.failed.remove(&key);
                    reg.clients.insert(key.clone(), client.clone());
                }
                Err(err) => {
                    reg.failed.insert(key.clone(), (Instant::now(), err.clone()));
                }
            }
            gate
        };

        if let Some(gate) = gate {
            let (lock, cond) = &*gate;
            *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
            cond.notify_all();
        }

        return start_res;
    }
}

// ---------------------------------------------------------------------------
// Response Parsing & Crisp, Token-Efficient Formatting
// ---------------------------------------------------------------------------

fn parse_diagnostic(v: &Value) -> Option<Diagnostic> {
    let start = &v["range"]["start"];
    let line = start["line"].as_u64()? as u32;
    let col = start["character"].as_u64().unwrap_or(0) as u32;
    let severity = v["severity"].as_u64().unwrap_or(1).clamp(1, 4) as u8;
    let code = match &v["code"] {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    };
    let message = match &v["message"] {
        Value::String(s) => s.clone(),
        Value::Object(obj) => obj.get("value").and_then(Value::as_str)?.to_string(),
        _ => return None,
    };
    Some(Diagnostic {
        line,
        col,
        severity,
        code,
        message,
    })
}

fn severity_name(sev: u8) -> &'static str {
    match sev {
        1 => "error",
        2 => "warning",
        3 => "info",
        _ => "hint",
    }
}

fn plural<'a>(n: usize, singular: &'a str, plural_word: &'a str) -> &'a str {
    if n == 1 { singular } else { plural_word }
}

fn flatten_diag_message(msg: &str) -> String {
    let mut parts = Vec::new();
    for line in msg.lines() {
        let t = line.trim();
        if !t.is_empty() {
            parts.push(t);
        }
    }
    let joined = parts.join("; ");
    truncate_chars(&joined, 240)
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => format!("{}…", &s[..idx]),
        None => s.to_string(),
    }
}

fn format_diag_lines(path: &Path, items: &[&Diagnostic]) -> Vec<String> {
    let file_lines = fs::read_to_string(path)
        .ok()
        .map(|s| s.lines().map(String::from).collect::<Vec<_>>());

    let mut rows: Vec<(String, &Diagnostic)> = Vec::with_capacity(items.len());
    let mut max_loc_len = 0usize;
    for d in items {
        let col1 = file_lines
            .as_ref()
            .and_then(|ls| ls.get(d.line as usize))
            .map_or((d.col as usize) + 1, |l| utf16_to_utf8_col(l, d.col));
        let loc = format!("{}:{}", d.line + 1, col1);
        max_loc_len = max_loc_len.max(loc.len());
        rows.push((loc, *d));
    }

    rows.into_iter()
        .map(|(loc, d)| {
            let sev = severity_name(d.severity);
            let msg = flatten_diag_message(&d.message);
            let tag = match &d.code {
                Some(code) => format!("{sev}[{code}]"),
                None => sev.to_string(),
            };
            format!("  {loc:<max_loc_len$} {tag}: {msg}")
        })
        .collect()
}

fn format_post_edit_diagnostics(cwd: &Path, path: &Path, diags: &[Diagnostic]) -> Option<String> {
    let mut errors: Vec<&Diagnostic> = diags.iter().filter(|d| d.severity == 1).collect();
    if errors.is_empty() {
        return None;
    }
    errors.sort_by_key(|d| (d.line, d.col));
    let total_errors = errors.len();

    let mut warnings: Vec<&Diagnostic> = diags.iter().filter(|d| d.severity == 2).collect();
    warnings.sort_by_key(|d| (d.line, d.col));

    let mut selected: Vec<&Diagnostic> = errors.into_iter().take(MAX_POST_EDIT_DIAGS).collect();
    let remaining_slots = MAX_POST_EDIT_DIAGS.saturating_sub(selected.len());
    let warn_take = remaining_slots.min(MAX_POST_EDIT_WARNINGS).min(warnings.len());
    selected.extend(warnings.iter().take(warn_take).copied());
    selected.sort_by_key(|d| (d.severity, d.line, d.col));

    let rel = rel_or_abs(cwd, path);
    let header = if warn_take > 0 {
        format!(
            "[lsp diagnostics for {rel}: {total_errors} {}, {} {}]",
            plural(total_errors, "error", "errors"),
            warnings.len(),
            plural(warnings.len(), "warning", "warnings"),
        )
    } else {
        format!(
            "[lsp diagnostics for {rel}: {total_errors} {}]",
            plural(total_errors, "error", "errors"),
        )
    };

    let mut lines = Vec::with_capacity(selected.len() + 2);
    lines.push(header);
    lines.extend(format_diag_lines(path, &selected));

    let omitted_errors = total_errors.saturating_sub(MAX_POST_EDIT_DIAGS);
    if omitted_errors > 0 {
        lines.push(format!(
            "  … and {omitted_errors} more {}",
            plural(omitted_errors, "error", "errors")
        ));
    }

    Some(lines.join("\n"))
}

fn format_query_file_diagnostics(cwd: &Path, path: &Path, diags: &[Diagnostic]) -> String {
    let rel = rel_or_abs(cwd, path);
    if diags.is_empty() {
        return format!("[lsp diagnostics for {rel}: 0 issues]");
    }

    let mut sorted: Vec<&Diagnostic> = diags.iter().collect();
    sorted.sort_by_key(|d| (d.severity, d.line, d.col));

    let errs = sorted.iter().filter(|d| d.severity == 1).count();
    let warns = sorted.iter().filter(|d| d.severity == 2).count();
    let others = sorted.len() - errs - warns;

    let mut counts = Vec::new();
    if errs > 0 {
        counts.push(format!("{errs} {}", plural(errs, "error", "errors")));
    }
    if warns > 0 {
        counts.push(format!("{warns} {}", plural(warns, "warning", "warnings")));
    }
    if others > 0 {
        counts.push(format!("{others} {}", plural(others, "note", "notes")));
    }

    let shown: Vec<&Diagnostic> = sorted.iter().take(MAX_QUERY_DIAGS).copied().collect();
    let mut lines = Vec::with_capacity(shown.len() + 2);
    lines.push(format!("[lsp diagnostics for {rel}: {}]", counts.join(", ")));
    lines.extend(format_diag_lines(path, &shown));
    if sorted.len() > MAX_QUERY_DIAGS {
        lines.push(format!("  … and {} more", sorted.len() - MAX_QUERY_DIAGS));
    }
    lines.join("\n")
}

fn format_workspace_diagnostics(cwd: &Path, clients: &[Arc<LspClient>]) -> String {
    let mut by_file: HashMap<PathBuf, Vec<Diagnostic>> = HashMap::new();
    for client in clients {
        for (uri, items) in client.all_cached_diags() {
            if let Some(path) = uri_to_path(&uri) {
                by_file.entry(path).or_default().extend(items);
            }
        }
    }

    let mut files: Vec<(String, PathBuf, Vec<Diagnostic>)> = by_file
        .into_iter()
        .map(|(p, mut ds)| {
            ds.sort_by_key(|d| (d.severity, d.line, d.col));
            (rel_or_abs(cwd, &p), p, ds)
        })
        .collect();
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let total: usize = files.iter().map(|(_, _, ds)| ds.len()).sum();
    if total == 0 {
        return "[lsp diagnostics: 0 issues]".into();
    }

    let errs: usize = files
        .iter()
        .flat_map(|(_, _, ds)| ds)
        .filter(|d| d.severity == 1)
        .count();
    let warns: usize = files
        .iter()
        .flat_map(|(_, _, ds)| ds)
        .filter(|d| d.severity == 2)
        .count();

    let mut out = vec![format!(
        "[lsp diagnostics: {} {}, {} {} across {} {}]",
        errs,
        plural(errs, "error", "errors"),
        warns,
        plural(warns, "warning", "warnings"),
        files.len(),
        plural(files.len(), "file", "files"),
    )];

    let mut shown = 0usize;
    for (rel, path, ds) in &files {
        if shown >= MAX_WORKSPACE_DIAGS {
            break;
        }
        let budget = MAX_WORKSPACE_DIAGS - shown;
        let slice: Vec<&Diagnostic> = ds.iter().take(budget).collect();
        out.push(format!("{rel}:"));
        out.extend(format_diag_lines(path, &slice));
        shown += slice.len();
    }
    if total > shown {
        out.push(format!("  … and {} more", total - shown));
    }
    out.join("\n")
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ParsedLocation {
    path: PathBuf,
    line0: u32,
    utf16_col: u32,
}

fn parse_one_location(v: &Value) -> Option<ParsedLocation> {
    // LocationLink: { targetUri, targetSelectionRange, targetRange }
    if let Some(uri) = v["targetUri"].as_str() {
        let range = if v["targetSelectionRange"].is_object() {
            &v["targetSelectionRange"]
        } else {
            &v["targetRange"]
        };
        let path = uri_to_path(uri)?;
        let line0 = range["start"]["line"].as_u64()? as u32;
        let utf16_col = range["start"]["character"].as_u64().unwrap_or(0) as u32;
        return Some(ParsedLocation {
            path,
            line0,
            utf16_col,
        });
    }
    // Standard Location: { uri, range }
    if let Some(uri) = v["uri"].as_str() {
        let path = uri_to_path(uri)?;
        let line0 = v["range"]["start"]["line"].as_u64()? as u32;
        let utf16_col = v["range"]["start"]["character"].as_u64().unwrap_or(0) as u32;
        return Some(ParsedLocation {
            path,
            line0,
            utf16_col,
        });
    }
    None
}

fn parse_locations(v: &Value) -> Vec<ParsedLocation> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let push = |loc: ParsedLocation, out: &mut Vec<ParsedLocation>, seen: &mut HashSet<ParsedLocation>| {
        if seen.insert(loc.clone()) {
            out.push(loc);
        }
    };
    match v {
        Value::Array(arr) => {
            for item in arr {
                if let Some(loc) = parse_one_location(item) {
                    push(loc, &mut out, &mut seen);
                }
            }
        }
        Value::Object(_) => {
            if let Some(loc) = parse_one_location(v) {
                push(loc, &mut out, &mut seen);
            }
        }
        _ => {}
    }
    out
}

fn format_locations(cwd: &Path, locs: &[ParsedLocation], empty_msg: &str, cap: usize) -> String {
    if locs.is_empty() {
        return empty_msg.into();
    }

    let mut file_cache: HashMap<PathBuf, Option<Vec<String>>> = HashMap::new();
    let mut out = Vec::with_capacity(locs.len().min(cap) + 1);

    for loc in locs.iter().take(cap) {
        let lines = file_cache
            .entry(loc.path.clone())
            .or_insert_with(|| {
                fs::read_to_string(&loc.path)
                    .ok()
                    .map(|s| s.lines().map(String::from).collect())
            });
        let raw_line = lines.as_ref().and_then(|ls| ls.get(loc.line0 as usize));
        let col1 = raw_line.map_or((loc.utf16_col as usize) + 1, |l| utf16_to_utf8_col(l, loc.utf16_col));
        let rel = rel_or_abs(cwd, &loc.path);
        match raw_line.map(|s| s.trim()).filter(|s| !s.is_empty()) {
            Some(snippet) => out.push(format!("{rel}:{}:{col1}  {}", loc.line0 + 1, truncate_chars(snippet, 160))),
            None => out.push(format!("{rel}:{}:{col1}", loc.line0 + 1)),
        }
    }

    if locs.len() > cap {
        out.push(format!("… and {} more", locs.len() - cap));
    }
    out.join("\n")
}

fn strip_markdown_fences(s: &str) -> String {
    let mut lines = Vec::new();
    let mut prev_blank = false;
    for raw in s.lines() {
        let trimmed = raw.trim();
        if trimmed.starts_with("```") {
            continue;
        }
        if trimmed.is_empty() {
            if !prev_blank && !lines.is_empty() {
                lines.push("");
                prev_blank = true;
            }
        } else {
            lines.push(raw.trim_end());
            prev_blank = false;
        }
    }
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

fn extract_hover_part(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => {
            let cleaned = strip_markdown_fences(s);
            (!cleaned.is_empty()).then_some(cleaned)
        }
        Value::Object(obj) => {
            let val = obj.get("value").and_then(Value::as_str)?;
            let cleaned = strip_markdown_fences(val);
            (!cleaned.is_empty()).then_some(cleaned)
        }
        _ => None,
    }
}

fn format_hover(v: &Value) -> String {
    let contents = match v.get("contents") {
        Some(c) if !c.is_null() => c,
        _ => return "no hover info".into(),
    };

    let text = match contents {
        Value::Array(arr) => arr
            .iter()
            .filter_map(extract_hover_part)
            .collect::<Vec<_>>()
            .join("\n\n"),
        other => extract_hover_part(other).unwrap_or_default(),
    };

    let trimmed = text.trim();
    if trimmed.is_empty() {
        return "no hover info".into();
    }
    truncate_chars(trimmed, MAX_HOVER_CHARS)
}

fn symbol_kind_name(kind: u64) -> &'static str {
    match kind {
        1 => "file",
        2 => "module",
        3 => "namespace",
        4 => "package",
        5 => "class",
        6 => "method",
        7 => "property",
        8 => "field",
        9 => "constructor",
        10 => "enum",
        11 => "interface",
        12 => "fn",
        13 => "var",
        14 => "const",
        15 => "string",
        16 => "number",
        17 => "bool",
        18 => "array",
        19 => "object",
        20 => "key",
        21 => "null",
        22 => "enum_member",
        23 => "struct",
        24 => "event",
        25 => "operator",
        26 => "type_param",
        _ => "symbol",
    }
}

fn collect_doc_symbols(rel: &str, arr: &[Value], depth: usize, out: &mut Vec<String>) {
    let indent = "  ".repeat(depth);
    for item in arr {
        let Some(name) = item["name"].as_str() else {
            continue;
        };
        let kind = symbol_kind_name(item["kind"].as_u64().unwrap_or(0));
        let line0 = item["selectionRange"]["start"]["line"]
            .as_u64()
            .or_else(|| item["range"]["start"]["line"].as_u64())
            .or_else(|| item["location"]["range"]["start"]["line"].as_u64())
            .unwrap_or(0);
        out.push(format!("{indent}{rel}:{} {kind} {name}", line0 + 1));
        if let Some(children) = item["children"].as_array() {
            collect_doc_symbols(rel, children, depth + 1, out);
        }
    }
}

fn format_document_symbols(cwd: &Path, path: &Path, v: &Value) -> String {
    let Some(arr) = v.as_array() else {
        return "no symbols found".into();
    };
    let rel = rel_or_abs(cwd, path);
    let mut rows = Vec::new();
    collect_doc_symbols(&rel, arr, 0, &mut rows);
    if rows.is_empty() {
        return "no symbols found".into();
    }
    const CAP: usize = 120;
    if rows.len() > CAP {
        let extra = rows.len() - CAP;
        rows.truncate(CAP);
        rows.push(format!("… and {extra} more"));
    }
    rows.join("\n")
}

fn format_workspace_symbols(cwd: &Path, v: &Value) -> String {
    let Some(arr) = v.as_array() else {
        return "no symbols found".into();
    };
    let mut rows = Vec::new();
    for item in arr {
        let Some(name) = item["name"].as_str() else {
            continue;
        };
        let kind = symbol_kind_name(item["kind"].as_u64().unwrap_or(0));
        let loc = &item["location"];
        let rel = loc["uri"]
            .as_str()
            .and_then(uri_to_path)
            .map(|p| rel_or_abs(cwd, &p))
            .unwrap_or_else(|| "<unknown>".into());
        let line1 = loc["range"]["start"]["line"].as_u64().unwrap_or(0) + 1;
        rows.push(format!("{rel}:{line1} {kind} {name}"));
    }
    if rows.is_empty() {
        return "no symbols found".into();
    }
    const CAP: usize = 60;
    if rows.len() > CAP {
        let extra = rows.len() - CAP;
        rows.truncate(CAP);
        rows.push(format!("… and {extra} more"));
    }
    rows.join("\n")
}

fn rel_or_abs(cwd: &Path, path: &Path) -> String {
    if let Ok(rel) = path.strip_prefix(cwd) {
        let s = rel.to_string_lossy();
        if s.is_empty() {
            return ".".into();
        }
        return s.into_owned();
    }
    let cwd_c = canonical_or_lexical(cwd);
    let path_c = canonical_or_lexical(path);
    if let Ok(rel) = path_c.strip_prefix(&cwd_c) {
        let s = rel.to_string_lossy();
        if s.is_empty() {
            return ".".into();
        }
        return s.into_owned();
    }
    path.to_string_lossy().into_owned()
}

fn read_line_at(path: &Path, line0: u32) -> Option<String> {
    let content = fs::read_to_string(path).ok()?;
    content.lines().nth(line0 as usize).map(String::from)
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    static GLOBAL_TEST_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

    fn lock_global_tests() -> std::sync::MutexGuard<'static, ()> {
        GLOBAL_TEST_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    struct OverrideGuard;
    impl Drop for OverrideGuard {
        fn drop(&mut self) {
            *test_spec_override().lock().unwrap_or_else(|e| e.into_inner()) = None;
            stop_all();
            set_enabled(true);
        }
    }

    fn set_mock_override(spec: ServerSpec) -> OverrideGuard {
        stop_all();
        set_enabled(true);
        *test_spec_override().lock().unwrap_or_else(|e| e.into_inner()) = Some(spec);
        OverrideGuard
    }

    fn make_temp_dir(label: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "atom-lsp-test-{}-{}-{}",
            label,
            std::process::id(),
            n
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn find_python() -> Option<String> {
        for bin in ["python3", "python"] {
            if let Some(p) = find_in_path(bin) {
                return Some(p.to_string_lossy().into_owned());
            }
        }
        None
    }

    #[test]
    fn uri_roundtrip_unix_spaces_and_unicode() {
        let p = Path::new("/tmp/my project/café #1/foo bar.rs");
        let uri = path_to_uri(p);
        assert_eq!(uri, "file:///tmp/my%20project/caf%C3%A9%20%231/foo%20bar.rs");
        assert_eq!(uri_to_path(&uri), Some(p.to_path_buf()));

        let scoped = Path::new("/app/node_modules/@types/node/index.d.ts");
        let scoped_uri = path_to_uri(scoped);
        assert_eq!(scoped_uri, "file:///app/node_modules/@types/node/index.d.ts");
        assert_eq!(uri_to_path(&scoped_uri), Some(scoped.to_path_buf()));

        assert_eq!(uri_to_path("https://example.com/foo.rs"), None);
    }

    #[test]
    fn uri_roundtrip_windows_drive_paths() {
        let win_backslash = Path::new(r"C:\Users\dev\my project\main.rs");
        let uri = path_to_uri(win_backslash);
        assert_eq!(uri, "file:///C:/Users/dev/my%20project/main.rs");

        let back = uri_to_path(&uri).expect("should parse Windows file URI");
        let back_str = back.to_string_lossy();
        #[cfg(windows)]
        assert_eq!(back_str, r"C:\Users\dev\my project\main.rs");
        #[cfg(not(windows))]
        assert_eq!(back_str, "C:/Users/dev/my project/main.rs");

        // Re-encoding the decoded path reproduces the exact URI.
        assert_eq!(path_to_uri(&back), uri);

        // Percent-encoded drive colon (as emitted by VS Code / tsserver) also decodes cleanly.
        let encoded_colon = uri_to_path("file:///c%3A/Work/file%201.ts").unwrap();
        let s = encoded_colon.to_string_lossy();
        assert!(s == "c:/Work/file 1.ts" || s == r"c:\Work\file 1.ts");
    }

    #[test]
    fn utf8_utf16_column_conversions() {
        // ASCII
        assert_eq!(utf8_to_utf16_col("let x = 1;", 1), 0);
        assert_eq!(utf8_to_utf16_col("let x = 1;", 5), 4);
        assert_eq!(utf16_to_utf8_col("let x = 1;", 0), 1);
        assert_eq!(utf16_to_utf8_col("let x = 1;", 4), 5);

        // Accented BMP characters (2-byte UTF-8, 1 UTF-16 code unit)
        let accented = "café = 42";
        assert_eq!(utf8_to_utf16_col(accented, 4), 3); // 'é'
        assert_eq!(utf8_to_utf16_col(accented, 5), 4); // ' '
        assert_eq!(utf16_to_utf8_col(accented, 3), 4);
        assert_eq!(utf16_to_utf8_col(accented, 4), 5);

        // 4-byte emoji surrogate pairs (4-byte UTF-8, 2 UTF-16 code units)
        let emoji = "a😀🚀b";
        assert_eq!(utf8_to_utf16_col(emoji, 1), 0); // 'a'
        assert_eq!(utf8_to_utf16_col(emoji, 2), 1); // '😀'
        assert_eq!(utf8_to_utf16_col(emoji, 3), 3); // '🚀' (after 1 + 2)
        assert_eq!(utf8_to_utf16_col(emoji, 4), 5); // 'b' (after 1 + 2 + 2)
        assert_eq!(utf8_to_utf16_col(emoji, 5), 6); // EOL

        assert_eq!(utf16_to_utf8_col(emoji, 0), 1);
        assert_eq!(utf16_to_utf8_col(emoji, 1), 2);
        assert_eq!(utf16_to_utf8_col(emoji, 2), 2); // middle of '😀' surrogate pair snaps to '😀'
        assert_eq!(utf16_to_utf8_col(emoji, 3), 3);
        assert_eq!(utf16_to_utf8_col(emoji, 5), 4);
        assert_eq!(utf16_to_utf8_col(emoji, 6), 5);

        // Full bijection across all char positions
        for c in 1..=emoji.chars().count() + 1 {
            let u16_pos = utf8_to_utf16_col(emoji, c);
            assert_eq!(utf16_to_utf8_col(emoji, u16_pos), c);
        }
    }

    #[test]
    fn jsonrpc_content_length_framing() {
        let mut buf = Vec::new();
        let m1 = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"});
        let m2 = json!({"jsonrpc": "2.0", "method": "notify", "params": {"text": "héllo 🚀"}});
        write_rpc_message(&mut buf, &m1).unwrap();
        write_rpc_message(&mut buf, &m2).unwrap();

        let mut cursor = Cursor::new(buf);
        assert_eq!(read_rpc_message(&mut cursor).unwrap(), Some(m1));
        assert_eq!(read_rpc_message(&mut cursor).unwrap(), Some(m2));
        assert_eq!(read_rpc_message(&mut cursor).unwrap(), None);

        // Also handles LF-only headers and extra headers (e.g. Content-Type)
        let body = r#"{"jsonrpc":"2.0","id":7,"result":null}"#;
        let lf_frame = format!(
            "Content-Type: application/vscode-jsonrpc; charset=utf-8\ncontent-length: {}\n\n{}",
            body.len(),
            body
        );
        let mut lf_cursor = Cursor::new(lf_frame.into_bytes());
        let parsed = read_rpc_message(&mut lf_cursor).unwrap().unwrap();
        assert_eq!(parsed["id"], 7);
    }

    #[test]
    fn toggle_validation_and_has_server_for() {
        let _lock = lock_global_tests();
        let cwd = std::env::current_dir().unwrap();

        assert!(!has_server_for(Path::new("README.unknown_xyz_ext")));
        // Calling has_server_for on known extension exercises cached PATH lookup without panicking.
        let _ = has_server_for(Path::new("src/main.rs"));

        assert_eq!(is_enabled(), true);
        set_enabled(false);
        assert_eq!(is_enabled(), false);
        assert_eq!(after_file_change(&cwd, Path::new("src/main.rs")), None);
        assert_eq!(query(&cwd, "symbols", None, None, None, Some("foo")).unwrap(), None);
        assert!(status(&cwd).contains("LSP: disabled"));
        set_enabled(true);

        // Argument validation
        assert!(query(&cwd, "bogus", None, None, None, None).is_err());
        assert!(query(&cwd, "definition", None, Some(1), Some(1), None).is_err());
        assert!(query(&cwd, "definition", Some(Path::new("a.rs")), None, Some(1), None).is_err());
        assert!(query(&cwd, "definition", Some(Path::new("a.rs")), Some(0), Some(1), None).is_err());
        assert!(query(&cwd, "hover", Some(Path::new("a.rs")), Some(1), Some(0), None).is_err());
        assert!(query(&cwd, "outline", None, None, None, None).is_err());

        // Unsupported file extension cleanly falls back with Ok(None)
        assert_eq!(
            query(&cwd, "definition", Some(Path::new("foo.unknown_xyz")), Some(1), Some(1), None).unwrap(),
            None
        );
    }

    #[test]
    fn broken_server_enters_cooldown_without_hanging() {
        let _lock = lock_global_tests();
        let tmp = make_temp_dir("broken");
        fs::write(tmp.join("Cargo.toml"), "[package]\nname=\"t\"\n").unwrap();
        let src = tmp.join("main.rs");
        fs::write(&src, "fn main() {}\n").unwrap();

        let _guard = set_mock_override(ServerSpec {
            id: "broken-mock-lsp".into(),
            cmd: "/nonexistent/path/to/broken-lsp-binary".into(),
            args: vec![],
        });

        assert_eq!(after_file_change(&tmp, &src), None);
        let st = status(&tmp);
        assert!(st.contains("failed (cooldown)"), "expected cooldown in status:\n{st}");
        assert!(st.contains("broken-mock-lsp"));
        assert!(active_servers().is_empty());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn end_to_end_mock_stdio_lsp_lifecycle() {
        let _lock = lock_global_tests();
        let Some(python) = find_python() else {
            return;
        };

        let tmp = make_temp_dir("e2e");
        fs::write(tmp.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        let src_dir = tmp.join("src");
        fs::create_dir_all(&src_dir).unwrap();
        let file = src_dir.join("foo.rs");
        fs::write(
            &file,
            "fn helper() -> usize { 42 }\nfn caller() { let x = \"😀\"; helper(); }\n",
        )
        .unwrap();

        let server_script = tmp.join("mock_lsp.py");
        let trace_file = tmp.join("trace.txt");
        let py_code = r#"
import json, sys

trace_path = sys.argv[1]
def log(line):
    with open(trace_path, "a", encoding="utf-8") as f:
        f.write(line + "\n")

def send(obj):
    body = json.dumps(obj).encode("utf-8")
    sys.stdout.buffer.write(f"Content-Length: {len(body)}\r\n\r\n".encode("ascii") + body)
    sys.stdout.buffer.flush()

def read_msg():
    content_len = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        s = line.decode("utf-8", errors="replace").strip()
        if s == "":
            if content_len is not None:
                break
            continue
        if ":" in s:
            k, v = s.split(":", 1)
            if k.strip().lower() == "content-length":
                content_len = int(v.strip())
    data = sys.stdin.buffer.read(content_len)
    if len(data) < content_len:
        return None
    return json.loads(data.decode("utf-8"))

opened_uri = None
while True:
    msg = read_msg()
    if msg is None:
        break
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}

    if method == "initialize":
        # Send server-to-client requests and verify the client acknowledges both!
        send({"jsonrpc": "2.0", "id": 9001, "method": "window/workDoneProgress/create", "params": {"token": "idx-1"}})
        ack1 = read_msg()
        log(f"ack_progress:{ack1.get('id')}:{ack1.get('result')}")

        send({"jsonrpc": "2.0", "id": 9002, "method": "workspace/configuration", "params": {"items": [{"section": "demo"}, {"section": "extra"}]}})
        ack2 = read_msg()
        log(f"ack_config:{ack2.get('id')}:{json.dumps(ack2.get('result'))}")

        send({"jsonrpc": "2.0", "id": req_id, "result": {"capabilities": {"textDocumentSync": 1}}})
    elif method == "initialized":
        log("initialized")
    elif method == "textDocument/didOpen":
        td = params["textDocument"]
        opened_uri = td["uri"]
        text = td["text"]
        ver = td["version"]
        log(f"didOpen:{td['languageId']}:v{ver}")
        diags = []
        if "BAD_TYPE" in text:
            diags = [
                {
                    "range": {"start": {"line": 1, "character": 10}, "end": {"line": 1, "character": 18}},
                    "severity": 1,
                    "code": "E0308",
                    "message": "mismatched types: expected `usize`, found `u64`",
                },
                {
                    "range": {"start": {"line": 0, "character": 3}, "end": {"line": 0, "character": 9}},
                    "severity": 2,
                    "code": "unused",
                    "message": "unused variable",
                },
            ]
        send({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {"uri": opened_uri, "version": ver, "diagnostics": diags},
        })
    elif method == "textDocument/didChange":
        td = params["textDocument"]
        uri = td["uri"]
        ver = td["version"]
        text = params["contentChanges"][0]["text"]
        log(f"didChange:v{ver}")
        diags = []
        if "BAD_TYPE" in text:
            diags = [{
                "range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 8}},
                "severity": 1,
                "code": "E0308",
                "message": "still bad type",
            }]
        send({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {"uri": uri, "version": ver, "diagnostics": diags},
        })
    elif method == "textDocument/didSave":
        log("didSave")
    elif method == "textDocument/definition":
        pos = params["position"]
        log(f"definition:{pos['line']}:{pos['character']}")
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": [{
                "targetUri": params["textDocument"]["uri"],
                "targetRange": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 27}},
                "targetSelectionRange": {"start": {"line": 0, "character": 3}, "end": {"line": 0, "character": 9}},
            }],
        })
    elif method == "textDocument/references":
        uri = params["textDocument"]["uri"]
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": [
                {"uri": uri, "range": {"start": {"line": 0, "character": 3}, "end": {"line": 0, "character": 9}}},
                {"uri": uri, "range": {"start": {"line": 1, "character": 29}, "end": {"line": 1, "character": 35}}},
            ],
        })
    elif method == "textDocument/hover":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "contents": {
                    "kind": "markdown",
                    "value": "```rust\nfn helper() -> usize\n```\n\nReturns the answer.",
                }
            },
        })
    elif method == "textDocument/documentSymbol":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": [
                {
                    "name": "Demo",
                    "kind": 23,
                    "range": {"start": {"line": 0, "character": 0}, "end": {"line": 1, "character": 0}},
                    "selectionRange": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 4}},
                    "children": [
                        {
                            "name": "helper",
                            "kind": 6,
                            "range": {"start": {"line": 0, "character": 3}, "end": {"line": 0, "character": 9}},
                            "selectionRange": {"start": {"line": 0, "character": 3}, "end": {"line": 0, "character": 9}},
                        }
                    ],
                }
            ],
        })
    elif method == "workspace/symbol":
        q = params.get("query", "")
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": [
                {
                    "name": f"helper_{q}",
                    "kind": 12,
                    "location": {
                        "uri": opened_uri,
                        "range": {"start": {"line": 0, "character": 3}, "end": {"line": 0, "character": 9}},
                    },
                }
            ],
        })
    elif method == "shutdown":
        log("shutdown")
        send({"jsonrpc": "2.0", "id": req_id, "result": None})
    elif method == "exit":
        log("exit")
        break
"#;
        fs::write(&server_script, py_code).unwrap();

        let _guard = set_mock_override(ServerSpec {
            id: "mock-lsp".into(),
            cmd: python,
            args: vec![
                server_script.to_string_lossy().into_owned(),
                trace_file.to_string_lossy().into_owned(),
            ],
        });

        // 1. Introduce an error and call after_file_change -> expect formatted error + warning block
        fs::write(
            &file,
            "fn helper() -> usize { 42 }\nlet _ = BAD_TYPE;\n",
        )
        .unwrap();
        let diag_block = after_file_change(&tmp, &file).expect("should receive diagnostics");
        assert!(diag_block.replace('\\', "/").contains("[lsp diagnostics for src/foo.rs: 1 error, 1 warning]"), "{diag_block}");
        assert!(diag_block.contains("2:11 error[E0308]: mismatched types: expected `usize`, found `u64`"), "{diag_block}");
        assert!(diag_block.contains("1:4  warning[unused]: unused variable"), "{diag_block}");

        // Verify active_servers & status
        assert_eq!(active_servers(), vec!["mock-lsp".to_string()]);
        let st = status(&tmp);
        assert!(st.contains("mock-lsp"), "{st}");
        assert!(st.contains("1 error, 1 warning"), "{st}");

        // 2. Fix the file -> after_file_change sends didChange + didSave, gets 0 errors -> returns None!
        fs::write(
            &file,
            "fn helper() -> usize { 42 }\nfn caller() { let x = \"😀\"; helper(); }\n",
        )
        .unwrap();
        assert_eq!(after_file_change(&tmp, &file), None);

        // 3. Query definition (line 2, col 29 — after emoji '😀', testing UTF-16 conversion!)
        // Line 2: `fn caller() { let x = "😀"; helper(); }`
        // 'h' in helper is 1-based char col 29 -> UTF-16 col 29 (28 chars before it, 1 emoji adds +1 UTF-16 unit!)
        let def = query(&tmp, "definition", Some(&file), Some(2), Some(29), None)
            .unwrap()
            .expect("definition handled");
        assert!(def.replace('\\', "/").contains("src/foo.rs:1:4"), "{def}");
        assert!(def.contains("fn helper() -> usize { 42 }"), "{def}");

        // 4. Query references (verifying UTF-16 -> UTF-8 column back-conversion across emoji!)
        let refs = query(&tmp, "references", Some(&file), Some(1), Some(4), None)
            .unwrap()
            .expect("references handled");
        assert!(refs.replace('\\', "/").contains("src/foo.rs:1:4"), "{refs}");
        assert!(refs.replace('\\', "/").contains("src/foo.rs:2:29"), "{refs}");

        // 5. Query hover (Markdown fences stripped cleanly)
        let hover = query(&tmp, "hover", Some(&file), Some(1), Some(4), None)
            .unwrap()
            .expect("hover handled");
        assert!(hover.contains("fn helper() -> usize"), "{hover}");
        assert!(hover.contains("Returns the answer."), "{hover}");
        assert!(!hover.contains("```"), "{hover}");

        // 6. Query diagnostics (clean file) & workspace diagnostics
        let fdiag = query(&tmp, "diagnostics", Some(&file), None, None, None)
            .unwrap()
            .expect("file diagnostics handled");
        assert!(fdiag.contains("0 issues"), "{fdiag}");
        let wdiag = query(&tmp, "diagnostics", None, None, None, None)
            .unwrap()
            .expect("workspace diagnostics handled");
        assert!(wdiag.contains("0 issues"), "{wdiag}");

        // 7. Query outline (hierarchical DocumentSymbol)
        let outline = query(&tmp, "outline", Some(&file), None, None, None)
            .unwrap()
            .expect("outline handled");
        assert!(outline.replace('\\', "/").contains("src/foo.rs:1 struct Demo"), "{outline}");
        assert!(outline.replace('\\', "/").contains("  src/foo.rs:1 method helper"), "{outline}");

        // 8. Query workspace symbols (path = None uses active client!)
        let syms = query(&tmp, "symbols", None, None, None, Some("demo"))
            .unwrap()
            .expect("symbols handled");
        assert!(syms.replace('\\', "/").contains("src/foo.rs:1 fn helper_demo"), "{syms}");

        // 9. Graceful shutdown via stop_all -> server receives shutdown + exit cleanly
        stop_all();
        assert!(active_servers().is_empty());

        let trace = fs::read_to_string(&trace_file).unwrap();
        assert!(trace.contains("ack_progress:9001:None"), "trace:\n{trace}");
        assert!(trace.contains("ack_config:9002:[null, null]"), "trace:\n{trace}");
        assert!(trace.contains("initialized"), "trace:\n{trace}");
        assert!(trace.contains("didOpen:rust:v1"), "trace:\n{trace}");
        assert!(trace.contains("didChange:v2"), "trace:\n{trace}");
        assert!(trace.contains("didSave"), "trace:\n{trace}");
        assert!(trace.contains("definition:1:29"), "UTF-16 col across emoji should be 29; trace:\n{trace}");
        assert!(trace.contains("shutdown"), "trace:\n{trace}");
        assert!(trace.contains("exit"), "trace:\n{trace}");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn drop_terminates_client_cleanly() {
        let Some(python) = find_python() else {
            return;
        };
        let tmp = make_temp_dir("drop");
        let script = tmp.join("minimal_lsp.py");
        let done_flag = tmp.join("exited.txt");
        fs::write(
            &script,
            r#"
import json, sys
done_flag = sys.argv[1]
def send(obj):
    b = json.dumps(obj).encode()
    sys.stdout.buffer.write(f"Content-Length: {len(b)}\r\n\r\n".encode() + b)
    sys.stdout.buffer.flush()
def read_msg():
    n = None
    while True:
        l = sys.stdin.buffer.readline()
        if not l: return None
        s = l.decode().strip()
        if s == "" and n is not None: break
        if s.lower().startswith("content-length:"): n = int(s.split(":", 1)[1].strip())
    return json.loads(sys.stdin.buffer.read(n).decode())
while True:
    m = read_msg()
    if not m: break
    if m.get("method") == "initialize":
        send({"jsonrpc": "2.0", "id": m["id"], "result": {"capabilities": {}}})
    elif m.get("method") == "shutdown":
        send({"jsonrpc": "2.0", "id": m["id"], "result": None})
    elif m.get("method") == "exit":
        with open(done_flag, "w") as f: f.write("ok")
        break
"#,
        )
        .unwrap();

        let spec = ServerSpec {
            id: "drop-mock".into(),
            cmd: python,
            args: vec![
                script.to_string_lossy().into_owned(),
                done_flag.to_string_lossy().into_owned(),
            ],
        };
        let client = LspClient::start(&tmp, &spec).expect("start minimal mock lsp");
        assert!(client.is_alive());
        drop(client);

        assert_eq!(fs::read_to_string(&done_flag).ok().as_deref(), Some("ok"));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn drop_kills_unresponsive_server() {
        let Some(python) = find_python() else {
            return;
        };
        let tmp = make_temp_dir("stubborn");
        let script = tmp.join("stubborn_lsp.py");
        fs::write(
            &script,
            r#"
import json, sys, time
def send(obj):
    b = json.dumps(obj).encode()
    sys.stdout.buffer.write(f"Content-Length: {len(b)}\r\n\r\n".encode() + b)
    sys.stdout.buffer.flush()
def read_msg():
    n = None
    while True:
        l = sys.stdin.buffer.readline()
        if not l: return None
        s = l.decode().strip()
        if s == "" and n is not None: break
        if s.lower().startswith("content-length:"): n = int(s.split(":", 1)[1].strip())
    return json.loads(sys.stdin.buffer.read(n).decode())
m = read_msg()
if m and m.get("method") == "initialize":
    send({"jsonrpc": "2.0", "id": m["id"], "result": {"capabilities": {}}})
time.sleep(60)
"#,
        )
        .unwrap();

        let spec = ServerSpec {
            id: "stubborn-mock".into(),
            cmd: python,
            args: vec![script.to_string_lossy().into_owned()],
        };
        let client = LspClient::start(&tmp, &spec).expect("start stubborn mock lsp");
        let pid = client.child.lock().unwrap().id();
        let t0 = Instant::now();
        drop(client);
        // Should terminate swiftly via shutdown timeout + killpg/taskkill + wait (well under 2s).
        assert!(t0.elapsed() < Duration::from_secs(3));

        #[cfg(unix)]
        {
            unsafe extern "C" {
                fn kill(pid: i32, sig: i32) -> i32;
            }
            // Process should already be reaped; kill(pid, 0) must fail (-1).
            let res = unsafe { kill(pid as i32, 0) };
            assert_eq!(res, -1, "stubborn LSP process {pid} should be terminated and reaped");
        }
        #[cfg(not(unix))]
        let _ = pid;

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn hover_formatting_variants_and_truncation() {
        assert_eq!(format_hover(&Value::Null), "no hover info");
        assert_eq!(format_hover(&json!({"contents": "fn a()"})), "fn a()");
        assert_eq!(
            format_hover(&json!({"contents": {"language": "rust", "value": "fn b() -> i32"}})),
            "fn b() -> i32"
        );
        assert_eq!(
            format_hover(&json!({
                "contents": [
                    {"language": "rust", "value": "struct Foo"},
                    "Plain doc line"
                ]
            })),
            "struct Foo\n\nPlain doc line"
        );
        // UTF-8 safe truncation at MAX_HOVER_CHARS
        let long = "é".repeat(MAX_HOVER_CHARS + 50);
        let formatted = format_hover(&json!({"contents": {"kind": "plaintext", "value": long}}));
        assert_eq!(formatted.chars().count(), MAX_HOVER_CHARS + 1); // +1 for '…'
        assert!(formatted.ends_with('…'));
    }

    #[test]
    fn post_edit_diagnostics_filtering_and_capping() {
        let tmp = make_temp_dir("diagfmt");
        let file = tmp.join("a.rs");
        fs::write(&file, "fn main() {}\n").unwrap();

        // Warnings only -> None (0 extra tokens on clean edits!)
        let warns_only = vec![Diagnostic {
            line: 0,
            col: 0,
            severity: 2,
            code: Some("unused".into()),
            message: "unused".into(),
        }];
        assert_eq!(format_post_edit_diagnostics(&tmp, &file, &warns_only), None);

        // 15 errors -> capped at 12 with overflow summary
        let many_errors: Vec<Diagnostic> = (0..15)
            .map(|i| Diagnostic {
                line: i,
                col: 2,
                severity: 1,
                code: Some(format!("E{i:04}")),
                message: format!("err line {i}\nsecond line"),
            })
            .collect();
        let out = format_post_edit_diagnostics(&tmp, &file, &many_errors).unwrap();
        assert!(out.starts_with("[lsp diagnostics for a.rs: 15 errors]"), "{out}");
        assert!(out.contains("err line 0; second line"), "{out}");
        assert!(out.contains("… and 3 more errors"), "{out}");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn workspace_root_discovery_and_fallback() {
        let tmp = make_temp_dir("root");
        let sub = tmp.join("pkg").join("src");
        fs::create_dir_all(&sub).unwrap();
        fs::write(tmp.join("pkg").join("Cargo.toml"), "[package]\n").unwrap();
        let file = sub.join("lib.rs");
        fs::write(&file, "").unwrap();

        let found = find_workspace_root(&file, &tmp, &["Cargo.toml"]);
        assert_eq!(found, canonical_or_lexical(&tmp.join("pkg")));

        // Fallback to cwd when no root marker exists
        let fallback = find_workspace_root(&file, &tmp, &["nonexistent.marker"]);
        assert_eq!(fallback, canonical_or_lexical(&tmp));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn uri_to_path_utf8_safety_and_windows_verbatim_paths() {
        // Non-ASCII URIs where byte index 7 falls inside a multi-byte UTF-8 character must not panic.
        assert_eq!(uri_to_path("éééé"), None);
        assert_eq!(uri_to_path("🚀file:///tmp/a.rs"), None);
        assert_eq!(uri_to_path("日本語テスト"), None);
        assert_eq!(uri_to_path("FILE:///tmp/a.rs"), Some(PathBuf::from("/tmp/a.rs")));

        // Windows verbatim drive path must NOT be misclassified as UNC.
        let verbatim_drive = Path::new(r"\\?\C:\Users\dev\my project\main.rs");
        assert_eq!(path_to_uri(verbatim_drive), "file:///C:/Users/dev/my%20project/main.rs");

        // Verbatim UNC and standard UNC still produce UNC file URIs.
        let verbatim_unc = Path::new(r"\\?\UNC\fileserver\share\src\lib.rs");
        assert_eq!(path_to_uri(verbatim_unc), "file://fileserver/share/src/lib.rs");
        let plain_unc = Path::new(r"\\fileserver\share\src\lib.rs");
        assert_eq!(path_to_uri(plain_unc), "file://fileserver/share/src/lib.rs");
    }

    #[test]
    fn rpc_framing_caps_headers_and_distinguishes_oversize_from_bad_json() {
        // 1. Header line exceeding 16 KB -> Framing error without unbounded allocation.
        let huge_header = format!("X-Pad: {}\r\nContent-Length: 2\r\n\r\n{{}}", "a".repeat(MAX_HEADER_LINE_BYTES + 64));
        let mut cur = Cursor::new(huge_header.into_bytes());
        assert_eq!(read_rpc_message(&mut cur), Err(RpcReadError::Framing));

        // 2. Oversized Content-Length -> Framing error (not Json), so reader stops instead of desyncing.
        let oversize = format!("Content-Length: {}\r\n\r\n{{}}", MAX_FRAME_BYTES + 1);
        let mut cur2 = Cursor::new(oversize.into_bytes());
        assert_eq!(read_rpc_message(&mut cur2), Err(RpcReadError::Framing));

        // 3. Post-body malformed JSON -> Json error, and body IS consumed so next frame parses cleanly!
        let bad_then_good = "Content-Length: 5\r\n\r\n{bad!Content-Length: 10\r\n\r\n{\"ok\":123}";
        let mut cur3 = Cursor::new(bad_then_good.as_bytes());
        assert_eq!(read_rpc_message(&mut cur3), Err(RpcReadError::Json));
        assert_eq!(read_rpc_message(&mut cur3), Ok(Some(json!({"ok": 123}))));
        assert_eq!(read_rpc_message(&mut cur3), Ok(None));
    }

    #[test]
    fn did_save_respects_include_text_and_sync_rolls_back_when_dead() {
        let Some(python) = find_python() else {
            return;
        };

        for advertise_include_text in [false, true] {
            let tmp = make_temp_dir(if advertise_include_text { "savetext_on" } else { "savetext_off" });
            let file = tmp.join("a.rs");
            fs::write(&file, "fn v1() {}\n").unwrap();
            let trace = tmp.join("trace.txt");
            let script = tmp.join("save_lsp.py");
            let cap = if advertise_include_text {
                r#"{"textDocumentSync": {"openClose": True, "change": 1, "save": {"includeText": True}}}"#
            } else {
                r#"{"textDocumentSync": {"openClose": True, "change": 1, "save": True}}"#
            };
            let py = format!(
                r#"
import json, sys
trace_path = sys.argv[1]
def log(s):
    with open(trace_path, "a", encoding="utf-8") as f:
        f.write(s + "\n")
def send(obj):
    b = json.dumps(obj).encode("utf-8")
    sys.stdout.buffer.write(f"Content-Length: {{len(b)}}\r\n\r\n".encode("ascii") + b)
    sys.stdout.buffer.flush()
def read_msg():
    n = None
    while True:
        l = sys.stdin.buffer.readline()
        if not l: return None
        s = l.decode("utf-8", errors="replace").strip()
        if s == "" and n is not None: break
        if ":" in s:
            k, v = s.split(":", 1)
            if k.strip().lower() == "content-length": n = int(v.strip())
    data = sys.stdin.buffer.read(n)
    if len(data) < n: return None
    return json.loads(data.decode("utf-8"))
while True:
    m = read_msg()
    if not m: break
    meth = m.get("method")
    if meth == "initialize":
        send({{"jsonrpc": "2.0", "id": m["id"], "result": {{"capabilities": {cap}}}}})
    elif meth == "textDocument/didSave":
        has_text = "text" in (m.get("params") or {{}})
        log(f"didSave:has_text={{has_text}}")
        send({{"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {{"uri": m["params"]["textDocument"]["uri"], "diagnostics": []}}}})
    elif meth == "shutdown":
        send({{"jsonrpc": "2.0", "id": m["id"], "result": None}})
    elif meth == "exit":
        break
"#
            );
            fs::write(&script, py).unwrap();
            let spec = ServerSpec {
                id: "save-mock".into(),
                cmd: python.clone(),
                args: vec![
                    script.to_string_lossy().into_owned(),
                    trace.to_string_lossy().into_owned(),
                ],
            };
            let client = LspClient::start(&tmp, &spec).expect("start save mock");
            let uri = path_to_uri(&file);
            let uri_key = normalize_uri(&uri);
            assert_eq!(client.sync_document(&file, &uri, &uri_key, false).unwrap(), 1);
            fs::write(&file, "fn v2() {}\n").unwrap();
            let prev = client.diag_gen_for(&uri_key);
            assert_eq!(client.sync_document(&file, &uri, &uri_key, true).unwrap(), 2);
            let _ = client.wait_for_diagnostics(&uri_key, prev, 2, Duration::from_secs(2));

            // Simulate dead client -> sync_document fails AND does NOT advance stored doc version!
            client.alive.store(false, Ordering::SeqCst);
            fs::write(&file, "fn v3() {}\n").unwrap();
            assert!(client.sync_document(&file, &uri, &uri_key, true).is_err());
            assert_eq!(client.doc_version(&uri_key), Some(2));
            client.alive.store(true, Ordering::SeqCst);

            drop(client);
            let log = fs::read_to_string(&trace).unwrap();
            let expected = if advertise_include_text {
                "didSave:has_text=True"
            } else {
                "didSave:has_text=False"
            };
            assert!(log.contains(expected), "expected {expected} in:\n{log}");
            let _ = fs::remove_dir_all(&tmp);
        }
    }
}
