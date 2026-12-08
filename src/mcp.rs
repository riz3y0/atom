//! MCP client: tools from Model Context Protocol servers over stdio or
//! streamable HTTP, configured in config.json under `mcp_servers` (the same
//! shape as Claude Code's `mcpServers`).
//!
//! Servers start in the background at launch. The first request waits
//! briefly for them, so the tool list, which is part of the cached prompt
//! prefix, settles once. Small tool sets are exposed directly as
//! `mcp__server__tool`; big ones sit behind a single `mcp` tool that lists
//! them by name and shows a tool's parameters on request, so hundreds of
//! schemas don't ride along in every request.

use crate::Res;
use crate::config::{config_dir, data_dir};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

const PROTOCOL: &str = "2025-06-18";
/// Schema characters exposed as direct tools; bigger servers go behind `mcp`.
const DIRECT: usize = 30_000;
const SETUP: Duration = Duration::from_secs(60);

type Pending = Arc<Mutex<HashMap<u64, mpsc::Sender<Value>>>>;

enum Wire {
    Stdio { stdin: Arc<Mutex<ChildStdin>>, pending: Pending, child: Mutex<Child> },
    Http { url: String, headers: Vec<(String, String)>, session: Mutex<Option<String>> },
}

struct Server {
    name: String,
    wire: Wire,
    next: AtomicU64,
}

struct Tool {
    server: Arc<Server>,
    /// The name the model sees (mcp__server__tool) and the server's own.
    id: String,
    name: String,
    desc: String,
    schema: Value,
    read_only: bool,
    direct: bool,
}

struct Reg {
    starting: usize,
    servers: Vec<Arc<Server>>,
    tools: Vec<Tool>,
    status: Vec<String>,
    instructions: Vec<(String, String)>,
    /// Bumped whenever the tool set changes.
    generation: u64,
}

static REG: Mutex<Reg> = Mutex::new(Reg { starting: 0, servers: Vec::new(), tools: Vec::new(), status: Vec::new(), instructions: Vec::new(), generation: 0 });
static READY: Condvar = Condvar::new();

/// Connect every configured server in the background (once per process).
pub fn start(cwd: &Path) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let cfg = fs::read_to_string(config_dir().join("config.json")).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok()).unwrap_or_default();
        let list: Vec<(String, Value)> = cfg["mcp_servers"]
            .as_object()
            .or(cfg["mcpServers"].as_object())
            .into_iter()
            .flatten()
            .filter(|(_, c)| c["disabled"] != true && c["enabled"] != false)
            .map(|(n, c)| (n.clone(), c.clone()))
            .collect();
        REG.lock().unwrap().starting = list.len();
        for (name, c) in list {
            let cwd = cwd.to_path_buf();
            thread::spawn(move || {
                let r = connect(&name, &c, &cwd);
                let mut g = REG.lock().unwrap();
                g.starting -= 1;
                match r {
                    Ok((s, tools, instructions)) => {
                        g.status.push(format!("{name}: {} tools", tools.len()));
                        if let Some(i) = instructions {
                            g.instructions.push((name, i));
                            g.instructions.sort();
                        }
                        g.servers.push(s);
                        g.tools.extend(tools);
                        layout(&mut g);
                        g.generation += 1;
                    }
                    Err(e) => g.status.push(format!("{name}: failed: {e}")),
                }
                READY.notify_all();
            });
        }
    });
}

/// Wait up to `max` for servers still starting; returns the tool-set generation.
pub fn wait(max: Duration) -> u64 {
    let end = Instant::now() + max;
    let mut g = REG.lock().unwrap();
    while g.starting > 0 {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        g = READY.wait_timeout(g, left).unwrap().0;
    }
    g.generation
}

pub fn starting() -> usize {
    REG.lock().unwrap().starting
}

pub fn status() -> Vec<String> {
    let g = REG.lock().unwrap();
    let mut v = g.status.clone();
    v.sort();
    if g.starting > 0 {
        v.push(format!("{} still starting", g.starting));
    }
    if v.is_empty() {
        v.push("no MCP servers; add them to config.json under \"mcp_servers\"".into());
    }
    v
}

/// Tool definitions, and the servers' instructions for the system prompt.
pub fn defs(eager: bool) -> (Vec<Value>, String) {
    let g = REG.lock().unwrap();
    let mut v: Vec<Value> = g
        .tools
        .iter()
        .filter(|t| t.direct)
        .map(|t| json!({"name": t.id, "description": cut(&t.desc, 2000), "input_schema": t.schema}))
        .collect();
    let rest: Vec<&Tool> = g.tools.iter().filter(|t| !t.direct).collect();
    if !rest.is_empty() {
        let long = rest.len() > 150;
        let list: Vec<String> = rest
            .iter()
            .map(|t| {
                let first = t.desc.split(['\n', '.']).next().unwrap_or("").trim();
                if long || first.is_empty() { t.id.clone() } else { format!("{}: {}", t.id, cut(first, 90)) }
            })
            .collect();
        v.push(json!({
            "name": "mcp",
            "description": format!("Tools from MCP servers. Call with only `name` to see a tool's description and parameters, then with `name` and `arguments` to run it.\n\n{}", list.join("\n")),
            "input_schema": {"type": "object", "properties": {"name": {"type": "string"}, "arguments": {"type": "object"}}, "required": ["name"]},
        }));
    }
    if eager {
        for t in &mut v {
            t["eager_input_streaming"] = true.into();
        }
    }
    let mut instructions = String::new();
    for (n, i) in &g.instructions {
        instructions += &format!("\n\n## MCP server {n}\n{}", cut(i, 2000));
    }
    (v, instructions)
}

pub fn is_mcp(name: &str) -> bool {
    name == "mcp" || name.starts_with("mcp__")
}

fn find<'a>(g: &'a Reg, name: &str, i: &Value) -> Option<&'a Tool> {
    let id = if name == "mcp" { i["name"].as_str().unwrap_or("") } else { name };
    g.tools.iter().find(|t| t.id == id || t.name == id)
}

fn has_params(schema: &Value) -> bool {
    schema["properties"].as_object().is_some_and(|p| !p.is_empty())
}

/// Calls run the tool unless they only ask `mcp` for a schema; read-only
/// tools (by the server's annotation) run without asking.
pub fn needs_ok(name: &str, i: &Value) -> bool {
    let g = REG.lock().unwrap();
    match find(&g, name, i) {
        Some(t) => !t.read_only && (name != "mcp" || i["arguments"].is_object() || !has_params(&t.schema)),
        None => false,
    }
}

pub fn summary(name: &str, i: &Value) -> String {
    let (tool, args) = if name == "mcp" { (i["name"].as_str().unwrap_or(""), &i["arguments"]) } else { (name, i) };
    let args = if args.is_null() { String::new() } else { args.to_string() };
    cut(&format!("{tool} {args}"), 160)
}

pub fn call(name: &str, i: &Value, spill: &Path, cancel: &AtomicBool) -> Res<String> {
    let (server, tool, args) = {
        let g = REG.lock().unwrap();
        let t = find(&g, name, i).ok_or_else(|| format!("no MCP tool {}; see the list in the mcp tool's description", i["name"].as_str().unwrap_or(name)))?;
        if name == "mcp" && !i["arguments"].is_object() && has_params(&t.schema) {
            return Ok(format!("{}\n{}\n\nParameters (JSON schema): {}\nNow call mcp with this name and the arguments.", t.id, t.desc, t.schema));
        }
        let args = if name == "mcp" { &i["arguments"] } else { i };
        (t.server.clone(), t.name.clone(), if args.is_object() { args.clone() } else { json!({}) })
    };
    let r = server.request("tools/call", json!({"name": tool, "arguments": args}), Some(cancel), None)?;
    let out = render(&r, spill);
    if r["isError"] == true { Err(out) } else { Ok(out) }
}

/// Stop the stdio servers (on exit).
pub fn stop() {
    for s in &REG.lock().unwrap().servers {
        if let Wire::Stdio { child, .. } = &s.wire {
            let _ = child.lock().unwrap().kill();
        }
    }
}

fn cut(s: &str, n: usize) -> String {
    match s.char_indices().nth(n) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

/// Names must match [A-Za-z0-9_-]{1,64} for the APIs.
fn clean(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect()
}

/// `${VAR}` and `${VAR:-default}` from the environment, as Claude Code does.
fn expand(s: &str) -> String {
    let (mut out, mut rest) = (String::new(), s);
    while let Some(i) = rest.find("${") {
        out += &rest[..i];
        let Some(j) = rest[i..].find('}') else {
            out += &rest[i..];
            return out;
        };
        let inner = &rest[i + 2..i + j];
        let (var, default) = inner.split_once(":-").unwrap_or((inner, ""));
        out += &std::env::var(var).unwrap_or_else(|_| default.to_string());
        rest = &rest[i + j + 1..];
    }
    out + rest
}

fn connect(name: &str, c: &Value, cwd: &Path) -> Res<(Arc<Server>, Vec<Tool>, Option<String>)> {
    let pairs = |v: &Value| -> Vec<(String, String)> { v.as_object().into_iter().flatten().filter_map(|(k, v)| Some((k.clone(), expand(v.as_str()?)))).collect() };
    let wire = if let Some(url) = c["url"].as_str() {
        if c["type"] == "sse" {
            return Err("the old SSE transport isn't supported; use the server's streamable HTTP URL (often ending in /mcp)".into());
        }
        Wire::Http { url: expand(url), headers: pairs(&c["headers"]), session: Mutex::new(None) }
    } else {
        // "command": "x" with "args", or OpenCode's "command": ["x", …].
        let mut cmd: Vec<String> = match &c["command"] {
            Value::String(s) => vec![expand(s)],
            Value::Array(a) => a.iter().filter_map(|x| x.as_str()).map(expand).collect(),
            _ => vec![],
        };
        cmd.extend(c["args"].as_array().into_iter().flatten().filter_map(|x| x.as_str()).map(expand));
        let Some((prog, args)) = cmd.split_first() else { return Err("needs a command or a url".into()) };
        let _ = fs::create_dir_all(data_dir());
        let log = fs::File::create(data_dir().join(format!("mcp-{}.log", clean(name))));
        let mut child = Command::new(prog)
            .args(args)
            .envs(pairs(&c["env"]).into_iter().chain(pairs(&c["environment"])))
            .current_dir(c["cwd"].as_str().map_or(cwd.to_path_buf(), PathBuf::from))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(log.map_or(Stdio::null(), Stdio::from))
            .spawn()
            .map_err(|e| format!("{prog}: {e}"))?;
        let stdin = Arc::new(Mutex::new(child.stdin.take().unwrap()));
        let pending = Pending::default();
        reader(child.stdout.take().unwrap(), stdin.clone(), pending.clone(), cwd.to_path_buf());
        Wire::Stdio { stdin, pending, child: Mutex::new(child) }
    };
    let s = Arc::new(Server { name: name.into(), wire, next: AtomicU64::new(1) });
    let hello = json!({"protocolVersion": PROTOCOL, "capabilities": {"roots": {}}, "clientInfo": {"name": "atom", "version": env!("CARGO_PKG_VERSION")}});
    let init = s.request("initialize", hello, None, Some(SETUP))?;
    s.notify("notifications/initialized");
    let (mut tools, mut cursor) = (vec![], Value::Null);
    loop {
        let params = if cursor.is_string() { json!({"cursor": cursor}) } else { json!({}) };
        let r = s.request("tools/list", params, None, Some(SETUP))?;
        for t in r["tools"].as_array().into_iter().flatten() {
            let Some(tool) = t["name"].as_str() else { continue };
            let mut id: String = format!("mcp__{}__{}", clean(name), clean(tool)).chars().take(64).collect();
            while tools.iter().any(|x: &Tool| x.id == id) {
                id = format!("{}_", &id[..id.len().min(63)]);
            }
            let mut schema = t["inputSchema"].clone();
            if !schema.is_object() {
                schema = json!({});
            }
            schema["type"] = "object".into();
            if !schema["properties"].is_object() {
                schema["properties"] = json!({});
            }
            let desc = t["description"].as_str().or(t["title"].as_str()).unwrap_or("").trim().to_string();
            let read_only = t["annotations"]["readOnlyHint"] == true;
            tools.push(Tool { server: s.clone(), id, name: tool.into(), desc, schema, read_only, direct: false });
        }
        cursor = r["nextCursor"].clone();
        if !cursor.is_string() {
            break;
        }
    }
    let instructions = init["instructions"].as_str().filter(|i| !i.trim().is_empty()).map(String::from);
    Ok((s, tools, instructions))
}

/// Direct tools for the smallest servers while they fit the budget, in a
/// stable order (by server name) so the cached prefix doesn't shuffle.
fn layout(g: &mut Reg) {
    g.tools.sort_by(|a, b| a.server.name.cmp(&b.server.name));
    let mut sizes: Vec<(String, usize)> = vec![];
    for t in &g.tools {
        let n = t.desc.len().min(2000) + t.schema.to_string().len() + t.id.len();
        match sizes.iter_mut().find(|(s, _)| *s == t.server.name) {
            Some((_, size)) => *size += n,
            None => sizes.push((t.server.name.clone(), n)),
        }
    }
    sizes.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));
    let mut used = 0;
    let direct: Vec<String> = sizes
        .into_iter()
        .take_while(|(_, n)| {
            used += n;
            used <= DIRECT
        })
        .map(|(s, _)| s)
        .collect();
    for t in &mut g.tools {
        t.direct = direct.contains(&t.server.name);
    }
}

fn reader(out: ChildStdout, stdin: Arc<Mutex<ChildStdin>>, pending: Pending, cwd: PathBuf) {
    thread::spawn(move || {
        for line in BufReader::new(out).lines() {
            let Ok(line) = line else { break };
            let Ok(m) = serde_json::from_str::<Value>(&line) else { continue };
            if m.get("method").is_some() {
                if m.get("id").is_some() {
                    let _ = writeln!(stdin.lock().unwrap(), "{}", answer(&m, &cwd));
                }
                continue;
            }
            if let Some(tx) = m["id"].as_u64().and_then(|id| pending.lock().unwrap().remove(&id)) {
                let _ = tx.send(m);
            }
        }
        // The server is gone: waiting calls fail instead of hanging.
        pending.lock().unwrap().clear();
    });
}

/// Replies to a server's own requests: ping and roots; nothing else is offered.
fn answer(m: &Value, cwd: &Path) -> Value {
    let id = &m["id"];
    match m["method"].as_str() {
        Some("ping") => json!({"jsonrpc": "2.0", "id": id, "result": {}}),
        Some("roots/list") => json!({"jsonrpc": "2.0", "id": id, "result": {"roots": [{"uri": format!("file://{}", cwd.display()), "name": "workspace"}]}}),
        _ => json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "not supported by this client"}}),
    }
}

impl Server {
    fn request(self: &Arc<Self>, method: &str, params: Value, cancel: Option<&AtomicBool>, limit: Option<Duration>) -> Res<Value> {
        let id = self.next.fetch_add(1, Relaxed);
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let (tx, rx) = mpsc::channel();
        match &self.wire {
            Wire::Stdio { stdin, pending, .. } => {
                pending.lock().unwrap().insert(id, tx);
                writeln!(stdin.lock().unwrap(), "{msg}").map_err(|e| format!("{}: {e}", self.name))?;
            }
            Wire::Http { .. } => {
                let s = self.clone();
                thread::spawn(move || {
                    let _ = tx.send(s.post(&msg).unwrap_or_else(|e| json!({"error": {"message": e}})));
                });
            }
        }
        let t0 = Instant::now();
        loop {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(m) => {
                    return match m.get("error") {
                        Some(e) => Err(e["message"].as_str().map_or_else(|| e.to_string(), String::from)),
                        None => Ok(m["result"].clone()),
                    };
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(format!("MCP server {} stopped", self.name)),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let late = limit.is_some_and(|l| t0.elapsed() > l);
                    if late || cancel.is_some_and(|c| c.load(Relaxed)) {
                        if let Wire::Stdio { pending, .. } = &self.wire {
                            pending.lock().unwrap().remove(&id);
                        }
                        let s = self.clone();
                        thread::spawn(move || s.send(&json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": id}})));
                        return Err(if late { format!("MCP server {} didn't answer {method}", self.name) } else { "interrupted".into() });
                    }
                }
            }
        }
    }

    fn notify(&self, method: &str) {
        self.send(&json!({"jsonrpc": "2.0", "method": method}));
    }

    fn send(&self, msg: &Value) {
        match &self.wire {
            Wire::Stdio { stdin, .. } => {
                let _ = writeln!(stdin.lock().unwrap(), "{msg}");
            }
            Wire::Http { .. } => {
                let _ = self.post(msg);
            }
        }
    }

    /// One streamable-HTTP exchange; the reply comes as JSON or as an SSE stream.
    fn post(&self, msg: &Value) -> Res<Value> {
        let Wire::Http { url, headers, session } = &self.wire else { return Err("not an HTTP server".into()) };
        let mut req = crate::api::shared_http()
            .post(url)
            .set("content-type", "application/json")
            .set("accept", "application/json, text/event-stream")
            .set("mcp-protocol-version", PROTOCOL);
        for (k, v) in headers {
            req = req.set(k, v);
        }
        if let Some(s) = session.lock().unwrap().clone() {
            req = req.set("mcp-session-id", &s);
        }
        let r = match req.send_string(&msg.to_string()) {
            Ok(r) => r,
            Err(ureq::Error::Status(code, r)) => return Err(format!("HTTP {code}: {}", cut(&r.into_string().unwrap_or_default(), 300))),
            Err(e) => return Err(e.to_string()),
        };
        if let Some(s) = r.header("mcp-session-id") {
            *session.lock().unwrap() = Some(s.to_string());
        }
        let id = &msg["id"];
        if id.is_null() {
            return Ok(Value::Null);
        }
        let mine = |v: &Value| (v["id"] == *id && v.get("method").is_none()).then(|| v.clone());
        if r.content_type() == "text/event-stream" {
            let mut data = String::new();
            for line in BufReader::new(r.into_reader()).lines() {
                let line = line.map_err(|e| e.to_string())?;
                if let Some(d) = line.strip_prefix("data:") {
                    data += d.strip_prefix(' ').unwrap_or(d);
                    data.push('\n');
                } else if line.is_empty() && !data.is_empty() {
                    if let Some(v) = serde_json::from_str::<Value>(&data).ok().and_then(|v| mine(&v)) {
                        return Ok(v);
                    }
                    data.clear();
                }
            }
            serde_json::from_str::<Value>(&data).ok().and_then(|v| mine(&v)).ok_or_else(|| "the stream ended without a reply".into())
        } else {
            let v: Value = serde_json::from_str(&r.into_string().map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
            match &v {
                Value::Array(a) => a.iter().find_map(mine),
                v => mine(v),
            }
            .ok_or_else(|| "no reply in the response".into())
        }
    }
}

/// A tool result as text; the first image becomes an attachment.
fn render(r: &Value, spill: &Path) -> String {
    let (mut text, mut media) = (vec![], None);
    for c in r["content"].as_array().into_iter().flatten() {
        match c["type"].as_str().unwrap_or("") {
            "text" => text.push(c["text"].as_str().unwrap_or("").to_string()),
            "image" if media.is_none() => match save(c, spill) {
                Ok(m) => media = Some(m),
                Err(e) => text.push(format!("[image not attached: {e}]")),
            },
            "resource" => {
                let res = &c["resource"];
                text.push(res["text"].as_str().map_or_else(|| format!("[resource {}]", res["uri"].as_str().unwrap_or("")), String::from));
            }
            "resource_link" => text.push(format!("[resource {} {}]", c["name"].as_str().unwrap_or(""), c["uri"].as_str().unwrap_or(""))),
            t => text.push(format!("[{t} content not shown]")),
        }
    }
    if text.is_empty() && !r["structuredContent"].is_null() {
        text.push(r["structuredContent"].to_string());
    }
    let text = text.join("\n");
    match media {
        Some(m) => format!("{m}\n{}", cut(&text, 20_000)),
        None => text,
    }
}

fn save(c: &Value, spill: &Path) -> Res<String> {
    let data = crate::media::unbase64(c["data"].as_str().unwrap_or("")).ok_or("bad base64")?;
    let kind = crate::media::sniff(&data).ok_or("unknown image type")?;
    static N: AtomicU64 = AtomicU64::new(0);
    let _ = fs::create_dir_all(spill);
    let path = spill.join(format!("mcp-{}-{}.{}", std::process::id(), N.fetch_add(1, Relaxed), kind.rsplit('/').next().unwrap_or("img")));
    fs::write(&path, &data).map_err(|e| e.to_string())?;
    crate::media::tool_output(&path, &data, kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_expansion() {
        // SAFETY: no other test reads this variable.
        unsafe { std::env::set_var("ATOM_MCP_T", "v") };
        assert_eq!(expand("a${ATOM_MCP_T}b ${ATOM_MCP_NONE:-d} ${ATOM_MCP_NONE}|${x"), "avb d |${x");
    }

    /// Streamable HTTP: a session id from initialize, replies as JSON or SSE.
    #[test]
    fn http_round_trip() {
        use std::io::{BufRead, Read};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        thread::spawn(move || {
            for s in l.incoming().flatten() {
                thread::spawn(move || {
                    let (mut r, mut w) = (BufReader::new(s.try_clone().unwrap()), s);
                    loop {
                        let (mut len, mut session) = (0, false);
                        loop {
                            let mut line = String::new();
                            if r.read_line(&mut line).unwrap_or(0) == 0 {
                                return;
                            }
                            let low = line.to_ascii_lowercase();
                            if line == "\r\n" {
                                break;
                            }
                            if let Some(v) = low.strip_prefix("content-length:") {
                                len = v.trim().parse().unwrap();
                            }
                            session |= low.starts_with("mcp-session-id: abc");
                        }
                        let mut body = vec![0; len];
                        r.read_exact(&mut body).unwrap();
                        let m: Value = serde_json::from_slice(&body).unwrap();
                        let id = &m["id"];
                        let (code, kind, out) = match m["method"].as_str().unwrap() {
                            "initialize" => (200, "application/json", json!({"jsonrpc": "2.0", "id": id, "result": {"capabilities": {}}}).to_string()),
                            _ if !session => (400, "text/plain", "no session".into()),
                            "notifications/initialized" => (202, "text/plain", String::new()),
                            "tools/list" => (200, "text/event-stream", format!(
                                "data: {}\n\ndata: {}\n\n",
                                json!({"jsonrpc": "2.0", "method": "notifications/progress", "params": {}}),
                                json!({"jsonrpc": "2.0", "id": id, "result": {"tools": [{"name": "add", "inputSchema": {"type": "object", "properties": {"a": {"type": "number"}}}}]}})
                            )),
                            _ => (200, "application/json", json!([{"jsonrpc": "2.0", "id": id, "result": {"content": [{"type": "text", "text": format!("got {}", m["params"]["arguments"]["a"])}]}}]).to_string()),
                        };
                        let extra = if m["method"] == "initialize" { "mcp-session-id: abc\r\n" } else { "" };
                        let _ = write!(w, "HTTP/1.1 {code} X\r\ncontent-type: {kind}\r\n{extra}content-length: {}\r\n\r\n{out}", out.len());
                    }
                });
            }
        });
        let (s, tools, _) = connect("web", &json!({"type": "http", "url": format!("http://127.0.0.1:{port}/mcp")}), Path::new("/")).unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(s.request("tools/call", json!({"name": "add", "arguments": {"a": 2}}), None, None).unwrap()["content"][0]["text"], "got 2");
    }

    /// A stdio server written in shell: answers initialize, tools/list and
    /// tools/call, and asks atom for its roots once.
    #[test]
    #[cfg(unix)]
    fn stdio_round_trip() {
        let script = r#"
while IFS= read -r l; do
  id=$(printf '%s' "$l" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$l" in
    *'"initialize"'*) printf '{"jsonrpc":"2.0","method":"roots/list","id":"r1"}\n'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{"name":"t"},"instructions":"Use echo for tests."}}\n' "$id" ;;
    *'"tools/list"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"echo","description":"Echo text. More.","inputSchema":{"type":"object","properties":{"text":{"type":"string"}}},"annotations":{"readOnlyHint":true}},{"name":"boom","inputSchema":{}}]}}\n' "$id" ;;
    *'"name":"echo"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"said hi"}]}}\n' "$id" ;;
    *'"name":"boom"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"it broke"}],"isError":true}}\n' "$id" ;;
    *'"result"'*) printf '%s\n' "$l" > "$ROOTS_FILE" ;;
  esac
done"#;
        let d = std::env::temp_dir().join(format!("atom-mcp-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let roots = d.join("roots");
        let c = json!({"command": "sh", "args": ["-c", script], "env": {"ROOTS_FILE": roots.to_string_lossy()}});
        let (s, tools, instructions) = connect("t s", &c, &d).unwrap();
        assert_eq!(instructions.as_deref(), Some("Use echo for tests."));
        assert_eq!(tools.iter().map(|t| &*t.id).collect::<Vec<_>>(), ["mcp__t_s__echo", "mcp__t_s__boom"]);
        assert!(tools[0].read_only && tools[1].schema["type"] == "object");
        let mut g = REG.lock().unwrap();
        g.instructions.push(("t s".into(), instructions.unwrap()));
        g.servers.push(s);
        g.tools.extend(tools);
        layout(&mut g);
        drop(g);
        let no = AtomicBool::new(false);
        assert_eq!(call("mcp__t_s__echo", &json!({"text": "hi"}), &d, &no), Ok("said hi".into()));
        assert_eq!(call("mcp__t_s__boom", &json!({}), &d, &no), Err("it broke".into()));
        // Through the `mcp` tool: a schema lookup first, then the call.
        assert!(call("mcp", &json!({"name": "mcp__t_s__echo"}), &d, &no).unwrap().contains(r#""text":{"type":"string"}"#));
        assert_eq!(call("mcp", &json!({"name": "mcp__t_s__echo", "arguments": {"text": "x"}}), &d, &no), Ok("said hi".into()));
        assert!(!needs_ok("mcp__t_s__echo", &json!({})) && needs_ok("mcp__t_s__boom", &json!({})));
        assert!(!needs_ok("mcp", &json!({"name": "mcp__t_s__echo"})));
        assert!(fs::read_to_string(&roots).unwrap().contains("file://"));
        let (defs, instr) = defs(false);
        assert!(defs.iter().any(|t| t["name"] == "mcp__t_s__echo") && instr.contains("## MCP server t s"));
        stop();
    }
}
