//! Continue Claude Code, Codex, OpenCode and InfiniteOC sessions in atom, and
//! append atom's new turns back to their storage so the original harness can
//! continue too.
//!
//! Tool calls are kept structured: calls with an atom equivalent become atom
//! calls (and map back on export), others keep their input under a
//! `<harness>_` prefixed name. Codex gets atom's turns as text, since its
//! tools take JavaScript. OpenCode's SQLite database is read and written
//! through the sqlite3 CLI, which keeps atom free of a database library.

use crate::Res;
use crate::config::{home, now_ms};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

const RESULT_CHARS: usize = 1500;
const EXPORT_RESULT_CHARS: usize = 400;

#[derive(Clone)]
pub struct Foreign {
    /// "claude", "codex", "opencode" or "infiniteoc".
    pub kind: &'static str,
    pub id: String,
    pub path: PathBuf,
    pub title: String,
    pub when: SystemTime,
}

pub struct Imported {
    pub msgs: Vec<Value>,
    pub origin: Value,
    pub title: String,
    /// Characters of conversation imported (for a token estimate).
    pub chars: usize,
}

pub fn harness(kind: &str) -> &'static str {
    match kind {
        "codex" => "Codex",
        "opencode" => "OpenCode",
        "infiniteoc" => "InfiniteOC",
        _ => "Claude Code",
    }
}

fn is_db(kind: &str) -> bool {
    matches!(kind, "opencode" | "infiniteoc")
}

/// Sessions of other harnesses for this directory, newest first.
pub fn list(cwd: &Path) -> Vec<Foreign> {
    let mut v = claude_sessions(cwd);
    v.extend(codex_sessions(cwd));
    v.extend(opencode_sessions(cwd, &opencode_dbs()));
    v.sort_by(|a, b| b.when.cmp(&a.when));
    v.truncate(40);
    v
}

/// Claude Code keeps sessions under ~/.claude/projects/<cwd, non-alphanumerics as '-'>.
fn claude_dir(cwd: &Path) -> PathBuf {
    let m: String = cwd.to_string_lossy().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    home().join(".claude/projects").join(m)
}

/// The first `n` bytes of a file, for cheap title lookups.
fn head(p: &Path, n: usize) -> String {
    let mut b = vec![];
    let _ = fs::File::open(p).and_then(|f| f.take(n as u64).read_to_end(&mut b));
    String::from_utf8_lossy(&b).into_owned()
}

fn mtime(p: &Path) -> SystemTime {
    fs::metadata(p).and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH)
}

fn short(s: &str, n: usize) -> String {
    let s = s.trim();
    let mut o: String = s.chars().take(n).collect();
    if o.len() < s.len() {
        o.push('…');
    }
    o
}

fn claude_sessions(cwd: &Path) -> Vec<Foreign> {
    let mut v = vec![];
    for e in fs::read_dir(claude_dir(cwd)).into_iter().flatten().flatten() {
        let p = e.path();
        if p.extension().is_none_or(|x| x != "jsonl") {
            continue;
        }
        let (mut title, mut first) = (None, None);
        for l in head(&p, 256 << 10).lines() {
            let Ok(r) = serde_json::from_str::<Value>(l) else { continue };
            if let Some(t) = r["aiTitle"].as_str() {
                title = Some(t.to_string());
                break;
            }
            if first.is_none() && r["type"] == "user" && r["isMeta"] != true {
                first = r["message"]["content"].as_str().filter(|s| !s.starts_with('<')).map(|s| short(s, 70));
            }
        }
        let Some(title) = title.or(first) else { continue };
        let id = p.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        v.push(Foreign { kind: "claude", id, when: mtime(&p), path: p, title });
    }
    v
}

fn codex_sessions(cwd: &Path) -> Vec<Foreign> {
    let mut v = vec![];
    let mut stack = vec![home().join(".codex/sessions")];
    let cwd = cwd.to_string_lossy();
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
                continue;
            }
            if !p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("rollout-")) {
                continue;
            }
            let text = head(&p, 256 << 10);
            let Some(meta) = text.lines().next().and_then(|l| serde_json::from_str::<Value>(l).ok()) else { continue };
            if meta["payload"]["cwd"].as_str() != Some(&*cwd) {
                continue;
            }
            let title = text.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).find_map(|r| {
                let p = &r["payload"];
                (p["type"] == "message" && p["role"] == "user")
                    .then(|| p["content"].as_array()?.iter().find_map(|c| c["text"].as_str().filter(|t| !t.starts_with('<')).map(|t| short(t, 70))))
                    .flatten()
            });
            let Some(title) = title else { continue };
            let id = meta["payload"]["id"].as_str().unwrap_or_default().to_string();
            v.push(Foreign { kind: "codex", id, when: mtime(&p), path: p, title });
        }
    }
    v
}

/// A conversation flattened to alternating text turns (Codex write-back).
#[derive(Default)]
struct Turns(Vec<(&'static str, String)>);

impl Turns {
    fn push(&mut self, role: &'static str, text: &str) {
        let text = text.trim_end();
        if text.trim().is_empty() {
            return;
        }
        match self.0.last_mut() {
            Some((r, t)) if *r == role => {
                t.push('\n');
                t.push_str(text);
            }
            _ => self.0.push((role, text.to_string())),
        }
    }
}

fn result_text(c: &Value) -> String {
    match c {
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n"),
        Value::Null => String::new(),
        v => v.to_string(),
    }
}

/// One-line view of a foreign tool call's input.
fn call_summary(input: &Value) -> String {
    let s = ["command", "cmd", "file_path", "path", "pattern", "query", "url", "description", "prompt"]
        .iter()
        .find_map(|k| match &input[*k] {
            Value::String(s) => Some(s.clone()),
            Value::Array(a) => Some(a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(" ")),
            _ => None,
        })
        .unwrap_or_else(|| match input {
            Value::String(s) => s.clone(),
            v => v.to_string(),
        });
    short(&s.replace('\n', " "), 200)
}

/// A conversation being rebuilt as atom messages, keeping every tool call
/// paired with exactly one result and results ahead of text.
#[derive(Default)]
struct Conv {
    msgs: Vec<Value>,
    /// tool_use ids still waiting for their result.
    pending: Vec<String>,
}

impl Conv {
    fn block(&mut self, role: &str, b: Value) {
        match self.msgs.last_mut() {
            Some(m) if m["role"] == role => m["content"].as_array_mut().unwrap().push(b),
            _ => self.msgs.push(json!({"role": role, "content": [b]})),
        }
    }

    /// Calls that never got a result (interrupted, crashed) get a placeholder.
    fn close(&mut self) {
        for id in std::mem::take(&mut self.pending) {
            self.block("user", json!({"type": "tool_result", "tool_use_id": id, "content": "(no result recorded)", "is_error": true}));
        }
    }

    fn text(&mut self, role: &str, t: &str) {
        if t.trim().is_empty() {
            return;
        }
        if role == "user" || self.msgs.last().is_some_and(|m| m["role"] == "user") {
            self.close();
        }
        self.block(role, json!({"type": "text", "text": t}));
    }

    fn call(&mut self, id: &str, name: String, input: Value) {
        if self.msgs.last().is_some_and(|m| m["role"] == "user") {
            self.close();
        }
        let id = clean_id(id);
        self.block("assistant", json!({"type": "tool_use", "id": id, "name": name, "input": input}));
        self.pending.push(id);
    }

    fn result(&mut self, id: &str, content: String, err: bool) {
        let id = clean_id(id);
        let Some(i) = self.pending.iter().position(|p| *p == id) else { return };
        self.pending.remove(i);
        let mut b = json!({"type": "tool_result", "tool_use_id": id, "content": short(&content, RESULT_CHARS)});
        if err {
            b["is_error"] = true.into();
        }
        self.block("user", b);
    }
}

/// Tool ids must match [A-Za-z0-9_-]+ for the APIs.
fn clean_id(id: &str) -> String {
    let s: String = id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect();
    if s.is_empty() { "call".into() } else { s }
}

fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// `offset`/`limit` of a read, carried over when set (1-based everywhere).
fn page(mut v: Value, i: &Value) -> Value {
    for k in ["offset", "limit"] {
        if i[k].is_u64() {
            v[k] = i[k].clone();
        }
    }
    v
}

/// A Claude Code tool call as the atom tool that does the same thing;
/// anything else keeps its input under a `claude_` name.
fn from_claude(name: &str, i: &Value) -> (String, Value) {
    let path = i["file_path"].clone();
    let at = || i["path"].as_str().unwrap_or(".").to_string();
    let v = match name {
        "Bash" => json!({"command": i["command"]}),
        "Read" => page(json!({"path": path}), i),
        "Write" => json!({"path": path, "content": i["content"]}),
        "Edit" => json!({"path": path, "old_string": i["old_string"], "new_string": i["new_string"], "replace_all": i["replace_all"].as_bool().unwrap_or(false)}),
        "WebFetch" => json!({"url": i["url"]}),
        "WebSearch" => json!({"query": i["query"]}),
        "Task" | "Agent" => json!({"prompt": i["prompt"]}),
        "Grep" => json!({"command": format!("rg -n {} {}", quote(i["pattern"].as_str().unwrap_or("")), quote(&at()))}),
        "Glob" => json!({"command": format!("fd --glob {} {}", quote(i["pattern"].as_str().unwrap_or("")), quote(&at()))}),
        _ => return (format!("claude_{}", clean_id(name)), i.clone()),
    };
    let atom = match name {
        "Bash" | "Grep" | "Glob" => "bash",
        "Task" | "Agent" => "task",
        "WebFetch" => "fetch",
        "WebSearch" => "search",
        n => return (n.to_lowercase(), v),
    };
    (atom.into(), v)
}

/// An atom tool call as Claude Code's equivalent (inverse of from_claude).
fn to_claude(name: &str, i: &Value) -> (String, Value) {
    let path = i["path"].clone();
    let v = match name {
        "bash" => json!({"command": i["command"], "description": "run by atom"}),
        "read" => page(json!({"file_path": path}), i),
        "write" => json!({"file_path": path, "content": i["content"]}),
        "edit" => json!({"file_path": path, "old_string": i["old_string"], "new_string": i["new_string"], "replace_all": i["replace_all"].as_bool().unwrap_or(false)}),
        "fetch" => json!({"url": i["url"], "prompt": "Fetched by atom."}),
        "search" => json!({"query": i["query"]}),
        "task" => json!({"description": short(i["prompt"].as_str().unwrap_or("subtask"), 40), "prompt": i["prompt"], "subagent_type": "general-purpose"}),
        n => {
            let n = n.strip_prefix("claude_").map(String::from).unwrap_or_else(|| format!("atom_{n}"));
            return (n, i.clone());
        }
    };
    let n = match name {
        "bash" => "Bash",
        "read" => "Read",
        "write" => "Write",
        "edit" => "Edit",
        "fetch" => "WebFetch",
        "search" => "WebSearch",
        _ => "Task",
    };
    (n.into(), v)
}

pub fn import(f: &Foreign, budget_chars: usize) -> Res<Imported> {
    let (mut conv, mut origin) = if is_db(f.kind) {
        opencode_conv(f)?
    } else {
        let text = fs::read_to_string(&f.path).map_err(|e| format!("{}: {e}", f.path.display()))?;
        let recs: Vec<Value> = text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
        if f.kind == "codex" { codex_conv(&recs) } else { claude_conv(&recs) }
    };
    conv.close();
    let msgs = conv.msgs;
    // Keep the newest part that fits, starting at a user message with text
    // in it; results there whose calls were cut off are dropped with them.
    let size = |m: &Value| m.to_string().len();
    let has_text = |m: &Value| m["role"] == "user" && m["content"].as_array().is_some_and(|a| a.iter().any(|b| b["type"] == "text"));
    let (mut start, mut total) = (msgs.len(), 0);
    for i in (0..msgs.len()).rev() {
        total += size(&msgs[i]);
        if total > budget_chars && start < msgs.len() {
            break;
        }
        if has_text(&msgs[i]) {
            start = i;
        }
    }
    let start = if start == msgs.len() { 0 } else { start };
    let mut msgs = msgs[start..].to_vec();
    if start > 0 {
        msgs[0]["content"].as_array_mut().unwrap().retain(|b| b["type"] != "tool_result");
    }
    let db = is_db(f.kind);
    let source = if db { format!("session {} in the SQLite database {} (open it with sqlite3 -readonly)", f.id, f.path.display()) } else { f.path.display().to_string() };
    let mut note = format!(
        "[This conversation was started in {h} and continues in atom. Tool calls named {p}_… were made with {h} tools atom doesn't have; use atom's tools from here on. Full original transcript: {source}",
        h = harness(f.kind),
        p = if db { "opencode" } else { f.kind },
    );
    if start > 0 {
        note += &format!("; the first {start} messages are omitted here, {} for them", if db { "query it" } else { "rg the transcript" });
    }
    note.push(']');
    let note = json!({"type": "text", "text": note});
    match msgs.first_mut() {
        Some(m) if m["role"] == "user" => m["content"].as_array_mut().unwrap().insert(0, note),
        _ => msgs.insert(0, json!({"role": "user", "content": [note]})),
    }
    let chars = msgs.iter().map(size).sum();
    origin["kind"] = f.kind.into();
    origin["path"] = f.path.to_string_lossy().into_owned().into();
    Ok(Imported { msgs, origin, title: f.title.clone(), chars })
}

fn claude_conv(recs: &[Value]) -> (Conv, Value) {
    let by: HashMap<&str, &Value> = recs.iter().filter_map(|r| Some((r["uuid"].as_str()?, r))).collect();
    // The active branch ends at the newest main-chain record.
    let leaf = recs.iter().rev().find(|r| r["uuid"].is_string() && r["isSidechain"] != true).and_then(|r| r["uuid"].as_str());
    let mut chain = vec![];
    let mut cur = leaf;
    while let Some(u) = cur {
        let Some(r) = by.get(u) else { break };
        chain.push(*r);
        cur = r["parentUuid"].as_str();
        if chain.len() > by.len() {
            break;
        }
    }
    chain.reverse();
    let mut c = Conv::default();
    let mut last: Option<&Value> = None;
    for r in chain {
        let role = r["type"].as_str().unwrap_or("");
        if !matches!(role, "user" | "assistant") || r["isMeta"] == true {
            continue;
        }
        last = Some(r);
        let content = &r["message"]["content"];
        if let Some(s) = content.as_str() {
            // Slash-command echoes and local command output are UI noise.
            if !(s.starts_with("<local-command") || s.starts_with("<command-")) {
                c.text(role, s);
            }
            continue;
        }
        for b in content.as_array().into_iter().flatten() {
            match (role, b["type"].as_str().unwrap_or("")) {
                (_, "text") => c.text(role, b["text"].as_str().unwrap_or("")),
                ("user", "image") => c.text("user", "[image]"),
                ("user", "tool_result") => {
                    c.result(b["tool_use_id"].as_str().unwrap_or(""), result_text(&b["content"]), b["is_error"] == true)
                }
                ("assistant", "tool_use") => {
                    let (name, input) = from_claude(b["name"].as_str().unwrap_or("tool"), &b["input"]);
                    c.call(b["id"].as_str().unwrap_or(""), name, input);
                }
                _ => {}
            }
        }
    }
    let last = last.unwrap_or(&Value::Null);
    let origin = json!({
        "leaf": leaf,
        "session": last["sessionId"],
        "version": last["version"],
        "cwd": last["cwd"],
        "branch": last["gitBranch"],
    });
    (c, origin)
}

fn codex_conv(recs: &[Value]) -> (Conv, Value) {
    let item = |c: &mut Conv, p: &Value| {
        let id = p["call_id"].as_str().unwrap_or("");
        match p["type"].as_str().unwrap_or("") {
            "message" => {
                let role = p["role"].as_str().unwrap_or("");
                for part in p["content"].as_array().into_iter().flatten() {
                    let s = part["text"].as_str().unwrap_or("");
                    match role {
                        // Injected context blocks (<environment_context>, …) aren't the user's words.
                        "user" if !s.starts_with('<') => c.text("user", s),
                        "assistant" => c.text("assistant", s),
                        _ => {}
                    }
                }
            }
            "function_call" => {
                let args: Value = serde_json::from_str(p["arguments"].as_str().unwrap_or("")).unwrap_or(p["arguments"].clone());
                let name = p["name"].as_str().unwrap_or("tool");
                let cmd = match &args["command"] {
                    Value::Array(a) => {
                        let parts: Vec<&str> = a.iter().filter_map(|x| x.as_str()).collect();
                        match parts.as_slice() {
                            ["bash" | "sh" | "zsh", "-lc" | "-c", script] => Some(script.to_string()),
                            p => Some(p.join(" ")),
                        }
                    }
                    Value::String(s) => Some(s.clone()),
                    _ => args["cmd"].as_str().map(String::from),
                };
                match (name, cmd) {
                    ("shell" | "exec_command" | "container.exec", Some(cmd)) => c.call(id, "bash".into(), json!({"command": cmd})),
                    _ => c.call(id, format!("codex_{}", clean_id(name)), args),
                }
            }
            "custom_tool_call" => {
                let name = p["name"].as_str().unwrap_or("tool");
                c.call(id, format!("codex_{}", clean_id(name)), json!({"input": p["input"]}));
            }
            "local_shell_call" => {
                let cmd = p["action"]["command"].as_array().map(|a| a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(" "));
                c.call(id, "bash".into(), json!({"command": cmd.unwrap_or_default()}));
            }
            "function_call_output" | "custom_tool_call_output" | "local_shell_call_output" => {
                let o = &p["output"];
                let s = o.as_str().map(String::from).unwrap_or_else(|| if o.is_array() { result_text(o) } else { result_text(&o["content"]) });
                c.result(id, s, false);
            }
            _ => {}
        }
    };
    let mut c = Conv::default();
    for r in recs {
        match r["type"].as_str().unwrap_or("") {
            // A compaction replaces everything before it.
            "compacted" => {
                c = Conv::default();
                for p in r["payload"]["replacement_history"].as_array().into_iter().flatten() {
                    item(&mut c, p);
                }
            }
            "response_item" => item(&mut c, &r["payload"]),
            _ => {}
        }
    }
    (c, json!({}))
}

/// OpenCode keeps sessions in $XDG_DATA_HOME/opencode/opencode.db; InfiniteOC
/// (an OpenCode build on its own channel) in opencode-infiniteoc.db next to it.
fn opencode_dbs() -> [(&'static str, PathBuf); 2] {
    let data = std::env::var_os("XDG_DATA_HOME").filter(|d| !d.is_empty()).map(PathBuf::from).unwrap_or_else(|| home().join(".local/share"));
    let d = data.join("opencode");
    [("opencode", d.join("opencode.db")), ("infiniteoc", d.join("opencode-infiniteoc.db"))]
}

fn sql_str(s: &str) -> String {
    format!("'{}'", s.replace('\0', "").replace('\'', "''"))
}

/// Run SQL through the sqlite3 CLI; rows of every statement come back as JSON.
fn sqlite(db: &Path, sql: &str, write: bool) -> Res<Vec<Value>> {
    let mut cmd = Command::new("sqlite3");
    if !write {
        cmd.arg("-readonly");
    }
    let mut child = cmd
        .args(["-bail", "-json", "-cmd", ".timeout 5000"])
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("sqlite3: {e} (it is needed for OpenCode sessions)"))?;
    child.stdin.take().unwrap().write_all(sql.as_bytes()).map_err(|e| format!("sqlite3: {e}"))?;
    let out = child.wait_with_output().map_err(|e| format!("sqlite3: {e}"))?;
    if !out.status.success() {
        return Err(format!("sqlite3 {}: {}", db.display(), String::from_utf8_lossy(&out.stderr).trim()));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut rows = vec![];
    for v in serde_json::Deserializer::from_str(&text).into_iter::<Value>().flatten() {
        if let Value::Array(a) = v {
            rows.extend(a);
        }
    }
    Ok(rows)
}

/// A JSON column, which sqlite3 hands over as a string.
fn column(v: &Value) -> Value {
    v.as_str().and_then(|s| serde_json::from_str(s).ok()).unwrap_or_default()
}

fn opencode_sessions(cwd: &Path, dbs: &[(&'static str, PathBuf)]) -> Vec<Foreign> {
    let mut v = vec![];
    for (kind, db) in dbs {
        if !db.exists() {
            continue;
        }
        let q = format!(
            "select id, coalesce(nullif(title, ''), slug) title, time_updated from session_v2 where directory = {} and parent_id is null and time_archived is null order by time_updated desc limit 40;",
            sql_str(&cwd.to_string_lossy())
        );
        for r in sqlite(db, &q, false).unwrap_or_default() {
            let (Some(id), Some(title)) = (r["id"].as_str(), r["title"].as_str()) else { continue };
            let when = SystemTime::UNIX_EPOCH + Duration::from_millis(r["time_updated"].as_u64().unwrap_or(0));
            v.push(Foreign { kind, id: id.into(), path: db.clone(), title: short(title, 70), when });
        }
    }
    v
}

fn opencode_conv(f: &Foreign) -> Res<(Conv, Value)> {
    let sid = sql_str(&f.id);
    let rows = sqlite(&f.path, &format!("select id, type, data from session_message where session_id = {sid} order by seq;"), false)?;
    // With experimental.part_rows, assistant parts are rows of their own,
    // read ahead of any inline content (as OpenCode does).
    let mut parts: HashMap<String, Vec<Value>> = HashMap::new();
    let q = format!("select message_id, type, data from session_part where session_id = {sid} order by message_id, ordinal;");
    for p in sqlite(&f.path, &q, false).unwrap_or_default() {
        let mut d = column(&p["data"]);
        d["type"] = p["type"].clone();
        parts.entry(p["message_id"].as_str().unwrap_or("").into()).or_default().push(d);
    }
    let mut c = Conv::default();
    let mut last = Value::Null;
    for r in &rows {
        let d = column(&r["data"]);
        match r["type"].as_str().unwrap_or("") {
            "user" => {
                let mut t = d["text"].as_str().unwrap_or("").to_string();
                for file in d["files"].as_array().into_iter().flatten() {
                    t += &format!("\n[attached {}]", file["filename"].as_str().or(file["name"].as_str()).unwrap_or("a file"));
                }
                c.text("user", &t);
            }
            // Context OpenCode put in front of the model.
            "synthetic" => c.text("user", d["text"].as_str().unwrap_or("")),
            "shell" => {
                let out = short(d["output"]["output"].as_str().unwrap_or(""), RESULT_CHARS);
                c.text("user", &format!("[ran in the shell] $ {}\n{out}", d["command"].as_str().unwrap_or("")));
            }
            // A summary compaction replaces everything before it.
            "compaction" if d["status"] == "completed" && d["summary"].as_str().is_some_and(|s| !s.trim().is_empty()) => {
                c = Conv::default();
                c.text("user", &format!("<summary>\n{}\n</summary>\n(OpenCode compacted the earlier conversation into this summary.)", d["summary"].as_str().unwrap_or("")));
            }
            "assistant" => {
                let mut content = parts.remove(r["id"].as_str().unwrap_or("")).unwrap_or_default();
                content.extend(d["content"].as_array().cloned().unwrap_or_default());
                // A row is one step: its calls run together, then their results.
                for b in &content {
                    match b["type"].as_str().unwrap_or("") {
                        "text" => c.text("assistant", b["text"].as_str().unwrap_or("")),
                        "tool" => {
                            let (name, input) = from_opencode(b["name"].as_str().unwrap_or("tool"), &b["state"]["input"]);
                            c.call(b["id"].as_str().unwrap_or(""), name, input);
                        }
                        _ => {}
                    }
                }
                for b in content.iter().filter(|b| b["type"] == "tool") {
                    let s = &b["state"];
                    let mut out = result_text(&s["content"]);
                    match s["status"].as_str() {
                        Some("completed") => c.result(b["id"].as_str().unwrap_or(""), out, false),
                        Some("error") => {
                            if out.is_empty() {
                                out = s["error"]["message"].as_str().unwrap_or("failed").into();
                            }
                            c.result(b["id"].as_str().unwrap_or(""), out, true)
                        }
                        _ => {}
                    }
                }
                last = d;
            }
            _ => {}
        }
    }
    Ok((c, json!({"session": f.id, "model": last["model"], "agent": last["agent"]})))
}

/// An OpenCode tool call as the atom tool that does the same thing;
/// anything else keeps its input under an `opencode_` name.
fn from_opencode(name: &str, i: &Value) -> (String, Value) {
    let at = || i["path"].as_str().unwrap_or(".").to_string();
    let pattern = || quote(i["pattern"].as_str().unwrap_or(""));
    let v = match name {
        "shell" => json!({"command": i["command"]}),
        "read" => page(json!({"path": i["path"]}), i),
        "write" => json!({"path": i["path"], "content": i["content"]}),
        "edit" => json!({"path": i["path"], "old_string": i["oldString"], "new_string": i["newString"], "replace_all": i["replaceAll"].as_bool().unwrap_or(false)}),
        "grep" => {
            let mut c = String::from("rg -n");
            if i["literal"] == true {
                c += " -F";
            }
            if i["caseSensitive"] == false {
                c += " -i";
            }
            if let Some(g) = i["include"].as_str() {
                c += &format!(" -g {}", quote(g));
            }
            json!({"command": format!("{c} {} {}", pattern(), quote(&at()))})
        }
        "glob" => json!({"command": format!("fd --glob {} {}", pattern(), quote(&at()))}),
        "webfetch" => json!({"url": i["url"]}),
        "websearch" => json!({"query": i["query"]}),
        "subagent" => json!({"prompt": i["prompt"]}),
        _ => return (format!("opencode_{}", clean_id(name)), i.clone()),
    };
    let atom = match name {
        "shell" | "grep" | "glob" => "bash",
        "webfetch" => "fetch",
        "websearch" => "search",
        "subagent" => "task",
        n => n,
    };
    (atom.into(), v)
}

/// An atom tool call as OpenCode's equivalent (inverse of from_opencode).
fn to_opencode(name: &str, i: &Value) -> (String, Value) {
    let v = match name {
        "bash" => json!({"command": i["command"]}),
        "read" => page(json!({"path": i["path"]}), i),
        "write" => json!({"path": i["path"], "content": i["content"]}),
        "edit" => json!({"path": i["path"], "oldString": i["old_string"], "newString": i["new_string"], "replaceAll": i["replace_all"].as_bool().unwrap_or(false)}),
        "fetch" => json!({"url": i["url"], "format": "markdown"}),
        "search" => json!({"query": i["query"]}),
        "task" => json!({"agent": "general", "description": short(i["prompt"].as_str().unwrap_or("subtask"), 40), "prompt": i["prompt"]}),
        n => return (n.strip_prefix("opencode_").map(String::from).unwrap_or_else(|| format!("atom_{n}")), i.clone()),
    };
    let n = match name {
        "bash" => "shell",
        "fetch" => "webfetch",
        "search" => "websearch",
        "task" => "subagent",
        n => n,
    };
    (n.into(), v)
}

/// An ascending OpenCode id: 48 bits of ms·4096 + counter, then 14 base62.
fn opencode_id(ms: u64, n: u64) -> String {
    const B62: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let mut r = [0u8; 14];
    rand_bytes(&mut r);
    let tail: String = r.iter().map(|b| B62[*b as usize % 62] as char).collect();
    format!("msg_{:012x}{tail}", (ms << 12 | n) & 0xffff_ffff_ffff)
}

/// SQL appending atom messages to an OpenCode session: a row per prompt and
/// per assistant step, each tool's result inside its call as OpenCode keeps
/// them. Rows carry metadata.atom so they can be told apart later.
fn opencode_sql(origin: &Value, msgs: &[Value], model: &str) -> Option<String> {
    let now = now_ms();
    let results: HashMap<&str, &Value> = msgs
        .iter()
        .flat_map(|m| m["content"].as_array().into_iter().flatten())
        .filter(|b| b["type"] == "tool_result")
        .filter_map(|b| Some((b["tool_use_id"].as_str()?, b)))
        .collect();
    let model = if origin["model"].is_object() { origin["model"].clone() } else { json!({"id": model, "providerID": "atom"}) };
    let agent = origin["agent"].as_str().unwrap_or("build");
    let meta = json!({"atom": true});
    let mut rows: Vec<(&str, Value)> = vec![];
    for m in msgs {
        let blocks = m["content"].as_array().into_iter().flatten();
        if m["role"] == "user" {
            let text: Vec<&str> = blocks.filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).filter(|t| !internal(t)).collect();
            if !text.is_empty() {
                rows.push(("user", json!({"metadata": meta, "time": {"created": now}, "text": text.join("\n"), "files": []})));
            }
            continue;
        }
        let content: Vec<Value> = blocks
            .filter_map(|b| match b["type"].as_str()? {
                "text" => Some(json!({"type": "text", "text": b["text"]})),
                "tool_use" => {
                    let (name, input) = to_opencode(b["name"].as_str().unwrap_or(""), &b["input"]);
                    let r = results.get(b["id"].as_str().unwrap_or(""));
                    let mut out = r.map(|r| result_text(&r["content"])).unwrap_or_default();
                    if r.is_some_and(|r| r["is_error"] == true) {
                        out = format!("Error: {out}");
                    }
                    if out.trim().is_empty() {
                        out = "(no output)".into();
                    }
                    Some(json!({
                        "type": "tool",
                        "id": clean_id(b["id"].as_str().unwrap_or("")),
                        "name": name,
                        "state": {"status": "completed", "input": input, "content": [{"type": "text", "text": short(&out, RESULT_CHARS)}], "metadata": {}},
                        "time": {"created": now, "ran": now, "completed": now},
                    }))
                }
                _ => None,
            })
            .collect();
        if content.is_empty() {
            continue;
        }
        let finish = if content.iter().any(|b| b["type"] == "tool") { "tool-calls" } else { "stop" };
        rows.push((
            "assistant",
            json!({"metadata": meta, "time": {"created": now, "completed": now}, "agent": agent, "model": model, "content": content, "finish": finish}),
        ));
    }
    if rows.last()?.0 == "assistant" {
        rows.push(("idle", json!({"metadata": meta, "time": {"created": now}, "outcome": "succeeded"})));
    }
    let s = sql_str(origin["session"].as_str()?);
    // seq continues the session's event sequence, which OpenCode also
    // advances to number its own next writes.
    let next = format!(
        "max(coalesce((select max(seq) from session_message where session_id = {s}), 0), coalesce((select seq from event_sequence where aggregate_id = {s}), 0)) + 1"
    );
    let mut sql = String::from("begin immediate;\n");
    for (n, (kind, data)) in rows.iter().enumerate() {
        sql += &format!(
            "insert into session_message (id, session_id, type, seq, time_created, time_updated, data) values ({}, {s}, '{kind}', {next}, {now}, {now}, {});\n",
            sql_str(&opencode_id(now, n as u64 + 1)),
            sql_str(&data.to_string()),
        );
    }
    sql += &format!(
        "insert into event_sequence (aggregate_id, seq) select {s}, max(seq) from session_message where session_id = {s} on conflict (aggregate_id) do update set seq = max(seq, excluded.seq);\n\
         update session_v2 set time_updated = {now} where id = {s};\ncommit;\n"
    );
    Some(sql)
}

/// atom-internal notes that the other harness shouldn't get.
fn internal(s: &str) -> bool {
    ["<summary>", "<user-messages>", "<files>", "[The user interrupted", "[background job", "[This conversation was started in", "Continue the task from where"]
        .iter()
        .any(|p| s.starts_with(p))
}

/// atom messages as text turns (for Codex, whose tools take JavaScript):
/// tool calls and short results inline.
fn flatten(msgs: &[Value]) -> Turns {
    let mut t = Turns::default();
    for m in msgs {
        let user = m["role"] == "user";
        for b in m["content"].as_array().into_iter().flatten() {
            match b["type"].as_str().unwrap_or("") {
                "text" if !internal(b["text"].as_str().unwrap_or("")) => t.push(if user { "user" } else { "assistant" }, b["text"].as_str().unwrap_or("")),
                "image" | "document" if user => t.push("user", "[attachment]"),
                "tool_use" => t.push("assistant", &format!("(ran {} {})", b["name"].as_str().unwrap_or(""), call_summary(&b["input"]))),
                "tool_result" => t.push("assistant", &format!("(result: {})", short(&result_text(&b["content"]), EXPORT_RESULT_CHARS))),
                _ => {}
            }
        }
    }
    t
}

/// Append atom messages from `origin.exported` on to the original file.
pub fn export(origin: &mut Value, msgs: &[Value], model: &str) -> Res<()> {
    let from = origin["exported"].as_u64().unwrap_or(0) as usize;
    // Never write half a tool round: calls go out together with their results.
    let open = msgs.last().is_some_and(|m| m["role"] == "assistant" && m["content"].as_array().is_some_and(|a| a.iter().any(|b| b["type"] == "tool_use")));
    let end = msgs.len() - open as usize;
    if from >= end {
        origin["exported"] = end.min(from).into();
        return Ok(());
    }
    let path = PathBuf::from(origin["path"].as_str().ok_or("origin without path")?);
    // One backup before atom first touches the file.
    let mut bak = path.clone().into_os_string();
    bak.push(".atom-bak");
    let bak = PathBuf::from(bak);
    if is_db(origin["kind"].as_str().unwrap_or("")) {
        if let Some(sql) = opencode_sql(origin, &msgs[from..end], model) {
            let s = origin["session"].as_str().unwrap_or("");
            if sqlite(&path, &format!("select id from session_v2 where id = {};", sql_str(s)), false)?.is_empty() {
                return Err(format!("session {s} is gone from {}", path.display()));
            }
            if !bak.exists() {
                sqlite(&path, &format!(".backup {}", sql_str(&bak.to_string_lossy())), false)?;
            }
            sqlite(&path, &sql, true)?;
        }
    } else {
        let lines = if origin["kind"] == "codex" { codex_lines(&flatten(&msgs[from..end])) } else { claude_lines(origin, &msgs[from..end], model) };
        if !lines.is_empty() {
            if !bak.exists() {
                fs::copy(&path, &bak).map_err(|e| format!("backup {}: {e}", bak.display()))?;
            }
            let mut f = fs::OpenOptions::new().append(true).open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            f.write_all(lines.as_bytes()).map_err(|e| format!("{}: {e}", path.display()))?;
        }
    }
    origin["exported"] = end.into();
    Ok(())
}

/// Claude Code records for atom messages, with tools mapped to Claude Code's.
fn claude_lines(origin: &mut Value, msgs: &[Value], model: &str) -> String {
    let mut out = String::new();
    let mut parent = origin["leaf"].as_str().map(String::from);
    let mut last_prompt = None;
    for m in msgs {
        let user = m["role"] == "user";
        let blocks: Vec<Value> = m["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|b| match b["type"].as_str().unwrap_or("") {
                "text" if !internal(b["text"].as_str().unwrap_or("")) => Some(json!({"type": "text", "text": b["text"]})),
                "tool_use" => {
                    let (name, input) = to_claude(b["name"].as_str().unwrap_or(""), &b["input"]);
                    Some(json!({"type": "tool_use", "id": clean_id(b["id"].as_str().unwrap_or("")), "name": name, "input": input}))
                }
                "tool_result" => {
                    let mut r = json!({"type": "tool_result", "tool_use_id": clean_id(b["tool_use_id"].as_str().unwrap_or("")), "content": short(&result_text(&b["content"]), RESULT_CHARS)});
                    if b["is_error"] == true {
                        r["is_error"] = true.into();
                    }
                    Some(r)
                }
                _ => None,
            })
            .collect();
        if blocks.is_empty() {
            continue;
        }
        let uuid = uuid4();
        let message = if user {
            let text: Vec<&str> = blocks.iter().filter_map(|b| b["text"].as_str()).collect();
            if !text.is_empty() && blocks.iter().all(|b| b["type"] == "text") {
                last_prompt = Some((uuid.clone(), text.join("\n")));
            }
            json!({"role": "user", "content": blocks})
        } else {
            json!({
                "id": format!("msg_atom_{}", uuid.replace('-', "")),
                "type": "message",
                "role": "assistant",
                "model": model,
                "content": blocks,
                "stop_reason": if blocks.iter().any(|b| b["type"] == "tool_use") { "tool_use" } else { "end_turn" },
                "stop_sequence": null,
                "usage": {"input_tokens": 0, "output_tokens": 0},
            })
        };
        let line = json!({
            "parentUuid": parent,
            "isSidechain": false,
            "userType": "external",
            "cwd": origin["cwd"],
            "sessionId": origin["session"],
            "version": origin["version"],
            "gitBranch": origin["branch"],
            "type": if user { "user" } else { "assistant" },
            "message": message,
            "uuid": uuid,
            "timestamp": iso_now(),
        });
        out += &format!("{line}\n");
        parent = Some(uuid);
    }
    if let Some((leaf, text)) = last_prompt {
        out += &format!("{}\n", json!({"type": "last-prompt", "lastPrompt": text, "leafUuid": leaf, "sessionId": origin["session"]}));
    }
    if parent.is_some() {
        origin["leaf"] = parent.into();
    }
    out
}

fn codex_lines(turns: &Turns) -> String {
    let mut out = String::new();
    for (role, text) in &turns.0 {
        let kind = if *role == "user" { "input_text" } else { "output_text" };
        let line = json!({
            "timestamp": iso_now(),
            "type": "response_item",
            "payload": {"type": "message", "role": role, "content": [{"type": kind, "text": text}]},
        });
        out += &format!("{line}\n");
    }
    out
}

fn rand_bytes(b: &mut [u8]) {
    if fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(b)).is_err() {
        // No /dev/urandom (Windows): the clock alone repeats within a
        // millisecond, so mix in nanoseconds and a counter.
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut x = (nanos ^ (std::process::id() as u64) << 32 ^ n.wrapping_mul(0x9E37_79B9_7F4A_7C15)) | 1;
        for c in b {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *c = x as u8;
        }
    }
}

fn uuid4() -> String {
    let mut b = [0u8; 16];
    rand_bytes(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

fn iso_now() -> String {
    let ms = now_ms();
    let (y, m, d) = crate::agent::civil((ms / 86_400_000) as i64);
    let t = (ms % 86_400_000) / 1000;
    format!("{y}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z", t / 3600, t % 3600 / 60, t % 60, ms % 1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str, lines: &[Value]) -> PathBuf {
        let d = std::env::temp_dir().join(format!("atom-interop-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let p = d.join(name);
        fs::write(&p, lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
        let _ = fs::remove_file(p.with_extension("jsonl.atom-bak"));
        p
    }

    fn foreign(kind: &'static str, path: PathBuf) -> Foreign {
        Foreign { kind, id: "x".into(), path, title: "t".into(), when: SystemTime::now() }
    }

    /// Every tool_use is answered by exactly one tool_result in the next
    /// message, and results come before any text there.
    fn assert_well_formed(msgs: &[Value]) {
        for (i, m) in msgs.iter().enumerate() {
            let ids: Vec<&str> = m["content"].as_array().unwrap().iter().filter(|b| b["type"] == "tool_use").map(|b| b["id"].as_str().unwrap()).collect();
            if ids.is_empty() {
                continue;
            }
            let next = msgs[i + 1]["content"].as_array().unwrap();
            let res: Vec<&str> = next.iter().filter(|b| b["type"] == "tool_result").map(|b| b["tool_use_id"].as_str().unwrap()).collect();
            assert_eq!(ids, res, "message {i}");
            assert!(next.iter().take(res.len()).all(|b| b["type"] == "tool_result"));
        }
    }

    #[test]
    fn claude_round_trip() {
        let base = |t: &str, u: &str, p: Value, m: Value| {
            json!({"type": t, "uuid": u, "parentUuid": p, "sessionId": "s1", "version": "2.1", "cwd": "/w", "gitBranch": "main", "message": m})
        };
        let asst = |c: Value| json!({"role": "assistant", "content": c});
        let user = |c: Value| json!({"role": "user", "content": c});
        let p = tmp(
            "c.jsonl",
            &[
                base("user", "a", Value::Null, user("fix the parser".into())),
                base("assistant", "b", "a".into(), asst(json!([{"type": "thinking", "thinking": "hmm", "signature": "s"}]))),
                // Parallel calls, one line each, as Claude Code writes them.
                base("assistant", "c", "b".into(), asst(json!([{"type": "tool_use", "id": "t1", "name": "Read", "input": {"file_path": "/w/p.rs", "offset": 5}}]))),
                base("assistant", "c2", "c".into(), asst(json!([{"type": "tool_use", "id": "t2", "name": "Grep", "input": {"pattern": "fn parse", "path": "src"}}]))),
                base("user", "d", "c2".into(), user(json!([{"type": "tool_result", "tool_use_id": "t1", "content": "fn parse() {}"}]))),
                base("user", "d2", "d".into(), user(json!([{"type": "tool_result", "tool_use_id": "t2", "content": [{"type": "text", "text": "src/p.rs:1"}]}]))),
                json!({"type": "attachment", "uuid": "e", "parentUuid": "d2", "isSidechain": false}),
                json!({"type": "user", "uuid": "z", "parentUuid": "d2", "isSidechain": true, "message": user("sidechain noise".into())}),
                // A call that never got a result, then an unknown tool.
                base("assistant", "f", "e".into(), asst(json!([{"type": "tool_use", "id": "t3", "name": "Bash", "input": {"command": "cargo test"}}]))),
                base("user", "g", "f".into(), user("stop, it hangs".into())),
                base("assistant", "h", "g".into(), asst(json!([{"type": "tool_use", "id": "t4", "name": "TodoWrite", "input": {"todos": []}}]))),
                base("user", "i", "h".into(), user(json!([{"type": "tool_result", "tool_use_id": "t4", "content": "ok"}]))),
                base("assistant", "j", "i".into(), asst(json!([{"type": "text", "text": "Done."}]))),
                json!({"type": "last-prompt", "leafUuid": "g", "lastPrompt": "stop, it hangs"}),
            ],
        );
        let f = foreign("claude", p.clone());
        let imp = import(&f, 1 << 20).unwrap();
        let m = &imp.msgs;
        assert_well_formed(m);
        assert!(m[0]["content"][0]["text"].as_str().unwrap().contains("started in Claude Code"));
        assert_eq!(m[0]["content"][1]["text"], "fix the parser");
        assert_eq!(m[1]["content"][0], json!({"type": "tool_use", "id": "t1", "name": "read", "input": {"path": "/w/p.rs", "offset": 5}}));
        assert_eq!(m[1]["content"][1]["input"]["command"], "rg -n 'fn parse' 'src'");
        assert_eq!(m[2]["content"][1]["content"], "src/p.rs:1");
        assert_eq!(m[3]["content"][0]["name"], "bash");
        assert_eq!(m[4]["content"][0]["content"], "(no result recorded)");
        assert_eq!(m[4]["content"][1]["text"], "stop, it hangs");
        assert_eq!(m[5]["content"][0]["name"], "claude_TodoWrite");
        assert_eq!(m.last().unwrap()["content"][0]["text"], "Done.");
        assert!(!m.to_vec().iter().any(|x| x.to_string().contains("thinking") || x.to_string().contains("sidechain")));
        assert_eq!(imp.origin["leaf"], "j");

        // atom continues, then writes back as Claude Code tool calls.
        let mut origin = imp.origin.clone();
        origin["exported"] = m.len().into();
        let mut msgs = m.clone();
        msgs.push(json!({"role": "user", "content": [{"type": "text", "text": "now add tests"}]}));
        msgs.push(json!({"role": "assistant", "content": [{"type": "text", "text": "Adding."}, {"type": "tool_use", "id": "call_0:1", "name": "bash", "input": {"command": "cargo test"}}]}));
        // Half a tool round is not written yet.
        export(&mut origin, &msgs, "m").unwrap();
        let n0 = fs::read_to_string(&p).unwrap().lines().count();
        let lines: Vec<Value> = fs::read_to_string(&p).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines[n0 - 2]["message"]["content"][0]["text"], "now add tests");
        msgs.push(json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "call_0:1", "content": "ok"}]}));
        msgs.push(json!({"role": "assistant", "content": [{"type": "text", "text": "Tests pass."}]}));
        export(&mut origin, &msgs, "m").unwrap();
        assert!(p.with_extension("jsonl.atom-bak").exists());
        let lines: Vec<Value> = fs::read_to_string(&p).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let n = lines.len();
        let call = &lines[n - 3]["message"]["content"];
        assert_eq!((call[1]["name"].as_str(), call[1]["id"].as_str(), call[1]["input"]["command"].as_str()), (Some("Bash"), Some("call_0_1"), Some("cargo test")));
        assert_eq!(lines[n - 3]["parentUuid"], lines[n0 - 2]["uuid"]);
        assert_eq!(lines[n - 2]["message"]["content"][0]["tool_use_id"], "call_0_1");
        assert_eq!(lines[n - 1]["message"]["content"][0]["text"], "Tests pass.");
        // Nothing new: nothing appended.
        export(&mut origin, &msgs, "m").unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap().lines().count(), n);
        // Re-importing gives atom's own calls back as atom tools.
        let again = import(&f, 1 << 20).unwrap().msgs;
        assert_well_formed(&again);
        let k = again.len();
        assert_eq!(again[k - 3]["content"][1]["name"], "bash");
        assert_eq!(again[k - 1]["content"][0]["text"], "Tests pass.");
    }

    #[test]
    fn codex_calls_and_compaction() {
        let item = |p: Value| json!({"type": "response_item", "payload": p});
        let msg = |role: &str, kind: &str, t: &str| json!({"type": "message", "role": role, "content": [{"type": kind, "text": t}]});
        let p = tmp(
            "rollout-x.jsonl",
            &[
                json!({"type": "session_meta", "payload": {"id": "x", "cwd": "/w"}}),
                item(msg("user", "input_text", "old stuff")),
                json!({"type": "compacted", "payload": {"replacement_history": [msg("user", "input_text", "summary of before")]}}),
                item(msg("user", "input_text", "<environment_context>…</environment_context>")),
                item(msg("user", "input_text", "run the tests")),
                item(json!({"type": "function_call", "name": "shell", "arguments": "{\"command\":[\"bash\",\"-lc\",\"cargo test\"]}", "call_id": "c1"})),
                item(json!({"type": "function_call_output", "call_id": "c1", "output": "2 passed"})),
                item(json!({"type": "custom_tool_call", "name": "exec", "input": "text(await tools.ls())", "call_id": "c2"})),
                item(json!({"type": "custom_tool_call_output", "call_id": "c2", "output": [{"type": "input_text", "text": "a.rs"}]})),
                item(json!({"type": "reasoning", "encrypted_content": "zzz"})),
                item(msg("assistant", "output_text", "Tests pass.")),
            ],
        );
        let imp = import(&foreign("codex", p.clone()), 1 << 20).unwrap();
        let m = &imp.msgs;
        assert_well_formed(m);
        let all = serde_json::to_string(m).unwrap();
        assert!(!all.contains("old stuff") && !all.contains("environment_context") && !all.contains("zzz"));
        assert_eq!(m[0]["content"][2]["text"], "run the tests");
        assert_eq!(m[1]["content"][0], json!({"type": "tool_use", "id": "c1", "name": "bash", "input": {"command": "cargo test"}}));
        assert_eq!(m[3]["content"][0]["name"], "codex_exec");
        assert_eq!(m[4]["content"][0]["content"], "a.rs");
        assert_eq!(m[5]["content"][0]["text"], "Tests pass.");
        let mut origin = imp.origin.clone();
        origin["exported"] = m.len().into();
        let mut msgs = m.clone();
        msgs.push(json!({"role": "user", "content": [{"type": "text", "text": "ship it"}]}));
        export(&mut origin, &msgs, "m").unwrap();
        let last: Value = serde_json::from_str(fs::read_to_string(&p).unwrap().lines().last().unwrap()).unwrap();
        assert_eq!(last["payload"], msg("user", "input_text", "ship it"));
    }

    #[test]
    fn opencode_ids_match_opencodes_encoding() {
        // msg_22733b4ee001… was made by OpenCode at 1795954029806 ms, counter 1.
        let id = opencode_id(1795954029806, 1);
        assert!(id.starts_with("msg_22733b4ee001"), "{id}");
        assert_eq!(id.len(), 30);
        assert!(opencode_id(1795954029806, 2) > id);
    }

    #[test]
    fn opencode_round_trip() {
        if Command::new("sqlite3").arg("-version").output().is_err() {
            return eprintln!("sqlite3 missing, skipped");
        }
        let d = std::env::temp_dir().join(format!("atom-oc-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let db = d.join("opencode.db");
        let _ = fs::remove_file(&db);
        let _ = fs::remove_file(d.join("opencode.db.atom-bak"));
        let mut sql = String::from(
            "create table session_v2 (id text primary key, slug text not null, directory text not null, title text, parent_id text, time_archived integer, time_updated integer not null);
             create table session_message (id text primary key, session_id text not null, type text not null, seq integer not null, time_created integer not null, time_updated integer not null, data text not null);
             create unique index session_message_session_seq_idx on session_message (session_id, seq);
             create table session_part (message_id text not null, session_id text not null, ordinal integer not null, type text not null, call_id text, time_created integer not null, time_updated integer not null, data text not null, primary key (message_id, ordinal));
             create table event_sequence (aggregate_id text primary key, seq integer not null, owner_id text);
             insert into session_v2 values ('ses_1', 'quiet-pixel', '/w', 'parser work', null, null, 5), ('ses_2', 'sub', '/w', 'child', 'ses_1', null, 6), ('ses_3', 'old', '/w', 'archived', null, 9, 7);
             insert into event_sequence values ('ses_1', 20, null);
             insert into session_part values ('msg_09', 'ses_1', 0, 'text', null, 1, 1, '{\"text\":\"Looking.\"}');\n",
        );
        let model = json!({"id": "m", "providerID": "mock", "variant": "default"});
        let asst = |content: Value| json!({"time": {"created": 1}, "agent": "build", "model": model, "content": content});
        let done = |out: &str| json!({"status": "completed", "input": {}, "content": [{"type": "text", "text": out}]});
        let tool = |id: &str, name: &str, input: Value, mut state: Value| {
            state["input"] = input;
            json!({"type": "tool", "id": id, "name": name, "state": state, "time": {"created": 1}})
        };
        let rows = [
            (1, "user", json!({"text": "old question"})),
            (2, "assistant", asst(json!([{"type": "text", "text": "old answer"}]))),
            (3, "compaction", json!({"status": "completed", "reason": "auto", "summary": "They fixed the parser."})),
            (5, "user", json!({"text": "now run tests", "files": [{"filename": "log.txt"}]})),
            (
                6,
                "assistant",
                asst(json!([
                    {"type": "reasoning", "text": "hmm"},
                    {"type": "text", "text": "Running."},
                    tool("call_1", "shell", json!({"command": "cargo test"}), done("ok")),
                    tool("call_2", "edit", json!({"path": "a.rs", "oldString": "x", "newString": "y"}), json!({"status": "error", "error": {"message": "no match"}})),
                ])),
            ),
            (9, "assistant", asst(json!([tool("call_3", "grep", json!({"pattern": "parse", "path": "src", "include": "*.rs"}), done("src/p.rs:1"))]))),
            (12, "assistant", asst(json!([tool("call_4", "shell", json!({"command": "sleep 99"}), json!({"status": "running", "metadata": {}}))]))),
            (13, "user", json!({"text": "stop"})),
            (14, "assistant", asst(json!([{"type": "text", "text": "Stopped."}]))),
            (15, "idle", json!({"outcome": "succeeded"})),
        ];
        for (seq, t, data) in rows {
            sql += &format!("insert into session_message values ('msg_{seq:02}', 'ses_1', '{t}', {seq}, 1, 1, {});\n", sql_str(&data.to_string()));
        }
        sqlite(&db, &sql, true).unwrap();

        let found = opencode_sessions(Path::new("/w"), &[("opencode", db.clone())]);
        assert_eq!(found.iter().map(|f| (&*f.id, &*f.title)).collect::<Vec<_>>(), [("ses_1", "parser work")]);
        let imp = import(&found[0], 1 << 20).unwrap();
        let m = &imp.msgs;
        assert_well_formed(m);
        let all = serde_json::to_string(m).unwrap();
        assert!(!all.contains("old question") && all.contains("They fixed the parser.") && all.contains("[attached log.txt]"));
        let calls: Vec<(&str, &str)> = m
            .iter()
            .flat_map(|x| x["content"].as_array().unwrap())
            .filter(|b| b["type"] == "tool_use")
            .map(|b| (b["name"].as_str().unwrap(), b["input"]["command"].as_str().unwrap_or("")))
            .collect();
        assert_eq!(calls, [("bash", "cargo test"), ("edit", ""), ("bash", "rg -n -g '*.rs' 'parse' 'src'"), ("bash", "sleep 99")]);
        let result = |id: &str| m.iter().flat_map(|x| x["content"].as_array().unwrap()).find(|b| b["tool_use_id"] == id).unwrap().clone();
        assert_eq!((result("call_2")["content"].as_str(), result("call_2")["is_error"].as_bool()), (Some("no match"), Some(true)));
        assert_eq!(result("call_4")["content"], "(no result recorded)");
        // The part row comes ahead of the inline tool call.
        assert!(all.find("Looking.").unwrap() < all.find("rg -n").unwrap());
        assert_eq!(imp.origin["model"], model);

        // atom continues: a prompt, a tool round, an answer.
        let mut origin = imp.origin.clone();
        origin["exported"] = m.len().into();
        let mut msgs = m.clone();
        msgs.extend([
            json!({"role": "user", "content": [{"type": "text", "text": "add a test"}]}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "Adding."}, {"type": "tool_use", "id": "t9", "name": "bash", "input": {"command": "cargo test it"}}]}),
            json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t9", "content": "1 passed"}]}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "Done."}]}),
        ]);
        export(&mut origin, &msgs, "x").unwrap();
        export(&mut origin, &msgs, "x").unwrap();
        assert!(d.join("opencode.db.atom-bak").exists());
        let new = sqlite(&db, "select id, type, seq, data from session_message where seq > 15 order by seq;", false).unwrap();
        let kinds: Vec<(&str, u64)> = new.iter().map(|r| (r["type"].as_str().unwrap(), r["seq"].as_u64().unwrap())).collect();
        assert_eq!(kinds, [("user", 21), ("assistant", 22), ("assistant", 23), ("idle", 24)]);
        let ids: Vec<&str> = new.iter().map(|r| r["id"].as_str().unwrap()).collect();
        assert!(ids.windows(2).all(|w| w[0] < w[1]) && ids.iter().all(|i| i.len() == 30));
        let step = column(&new[1]["data"]);
        assert_eq!(step["model"], model);
        assert_eq!(step["content"][1]["name"], "shell");
        assert_eq!(step["content"][1]["state"]["content"][0]["text"], "1 passed");
        assert_eq!(sqlite(&db, "select seq from event_sequence where aggregate_id = 'ses_1';", false).unwrap()[0]["seq"], 24);

        // And OpenCode's view, read back by atom, has atom's turns as real calls.
        let back = import(&opencode_sessions(Path::new("/w"), &[("opencode", db.clone())])[0], 1 << 20).unwrap();
        assert_well_formed(&back.msgs);
        let tail = serde_json::to_string(&back.msgs[back.msgs.len() - 3..]).unwrap();
        assert!(tail.contains(r#""name":"bash""#) && tail.contains("cargo test it") && tail.contains("1 passed") && tail.contains("Done."), "{tail}");
    }

    #[test]
    fn long_sessions_keep_the_tail_at_a_clean_boundary() {
        let item = |p: Value| json!({"type": "response_item", "payload": p});
        let mut lines = vec![];
        for i in 0..50 {
            lines.push(item(json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": format!("question {i} {}", "x".repeat(100))}]})));
            lines.push(item(json!({"type": "function_call", "name": "shell", "arguments": "{\"command\":\"ls\"}", "call_id": format!("c{i}")})));
            lines.push(item(json!({"type": "function_call_output", "call_id": format!("c{i}"), "output": "a"})));
        }
        let imp = import(&foreign("codex", tmp("rollout-long.jsonl", &lines)), 2000).unwrap();
        let m = &imp.msgs;
        assert_well_formed(m);
        assert!(m[0]["content"][0]["text"].as_str().unwrap().contains("messages are omitted"));
        assert!(m[0]["content"][1]["text"].as_str().unwrap().starts_with("question"));
        assert!(m.len() < 40 && m.last().unwrap()["content"][0]["type"] == "tool_result");
    }
}

/// `cargo test real_sessions -- --ignored`: import every local Claude Code and
/// Codex session (read-only) and check the tool rounds are well formed.
#[cfg(test)]
#[test]
#[ignore]
fn real_sessions() {
    let mut files: Vec<(&'static str, PathBuf)> = vec![];
    for d in fs::read_dir(home().join(".claude/projects")).into_iter().flatten().flatten() {
        for f in fs::read_dir(d.path()).into_iter().flatten().flatten() {
            if f.path().extension().is_some_and(|x| x == "jsonl") {
                files.push(("claude", f.path()));
            }
        }
    }
    let mut stack = vec![home().join(".codex/sessions")];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).into_iter().flatten().flatten() {
            if e.path().is_dir() {
                stack.push(e.path());
            } else if e.file_name().to_string_lossy().starts_with("rollout-") {
                files.push(("codex", e.path()));
            }
        }
    }
    let (mut ok, mut calls, mut mapped, mut empty) = (0, 0, 0, 0);
    for (kind, path) in &files {
        let f = Foreign { kind, id: String::new(), path: path.clone(), title: String::new(), when: SystemTime::now() };
        let m = import(&f, usize::MAX).unwrap().msgs;
        if m.len() <= 1 {
            empty += 1;
            continue;
        }
        assert_eq!(m[0]["role"], "user", "{}", path.display());
        for (i, x) in m.iter().enumerate() {
            let c = x["content"].as_array().unwrap();
            assert!(!c.is_empty() && (i == 0 || m[i - 1]["role"] != x["role"]), "{} message {i}", path.display());
            let ids: Vec<&str> = c.iter().filter(|b| b["type"] == "tool_use").map(|b| b["id"].as_str().unwrap()).collect();
            calls += ids.len();
            mapped += c.iter().filter(|b| b["type"] == "tool_use" && !b["name"].as_str().unwrap().contains('_')).count();
            if !ids.is_empty() {
                let next = m[i + 1]["content"].as_array().unwrap();
                let mut res: Vec<&str> = next.iter().take_while(|b| b["type"] == "tool_result").map(|b| b["tool_use_id"].as_str().unwrap()).collect();
                let mut ids = ids;
                // Parallel calls may finish in any order; the API accepts that.
                ids.sort_unstable();
                res.sort_unstable();
                assert_eq!(ids, res, "{} message {i}", path.display());
            }
        }
        ok += 1;
    }
    eprintln!("{ok} sessions well formed ({empty} without messages) · {calls} tool calls, {mapped} mapped to atom tools");
}
