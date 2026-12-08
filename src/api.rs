use crate::Res;
use crate::config::{Auth, Config, claude_token};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, OnceLock, mpsc};
use std::time::Duration;

pub const INTERRUPTED: &str = "interrupted";
const THREADS_BETA: &str = "message-threads-2026-08-12";

/// Streaming progress, forwarded to the agent.
pub enum Delta {
    TextStart,
    Text(String),
    Thinking,
    /// Reasoning text as it streams (thinking summaries, reasoning_content).
    ThinkingText(String),
    Tool(String),
    /// A tool_use block finished streaming (input parsed); it can start now.
    ToolReady(Value),
    Retry(String),
}

#[derive(Default, Clone, Copy, Debug)]
pub struct Usage {
    pub input: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub output: u64,
}

impl Usage {
    pub fn prompt(&self) -> u64 {
        self.input + self.cache_read + self.cache_write
    }
}

/// Assistant reply, always in Anthropic content-block form.
pub struct Reply {
    pub id: String,
    pub model: String,
    pub content: Vec<Value>,
    pub stop: String,
    pub usage: Usage,
}

#[derive(Clone, Debug)]
pub struct ModelInfo {
    pub id: String,
    pub ctx: Option<u64>,
}

enum Mode {
    /// Full conversation, no thread.
    Plain,
    /// Full conversation, stored server-side as a new thread.
    Create,
    /// Only the messages the thread doesn't have yet.
    Continue(String),
}

pub struct Api {
    pub cfg: Config,
    http: ureq::Agent,
    token: Option<(String, u64)>,
    threads: bool,
    /// Response id to continue the thread from, and how many of our
    /// messages the thread already holds.
    prev: Option<String>,
    sent: usize,
    /// Per-session key that routes OpenAI requests to the same cache.
    pub cache_key: String,
}

impl Api {
    pub fn new(cfg: Config) -> Self {
        let http = shared_http();
        let threads = cfg.threads && cfg.auth != Auth::OpenAI;
        Api { cfg, http, token: None, threads, prev: None, sent: 0, cache_key: String::new() }
    }

    /// Call after anything that rewrites history or changes a thread's
    /// fixed fields (model, effort): the next request starts a new thread.
    pub fn reset_thread(&mut self) {
        self.prev = None;
    }

    /// Open the TCP+TLS connection ahead of time; it stays in the pool.
    pub fn warm(&self) {
        let url = match self.cfg.auth {
            Auth::OpenAI => format!("{}/models", self.cfg.base_url),
            _ => self.cfg.base_url.clone(),
        };
        match self.http.get(&url).timeout(Duration::from_secs(10)).call() {
            Ok(r) | Err(ureq::Error::Status(_, r)) => {
                let _ = r.into_string();
            }
            Err(_) => {}
        }
    }

    /// Refresh the prompt cache without generating (`max_tokens: 0`).
    /// The breakpoint goes on the last real message; a placeholder user
    /// turn follows when the conversation ends with the assistant.
    pub fn ping(&mut self, system: &str, tools: &Value, msgs: &mut Vec<Value>) -> Res<Usage> {
        if self.cfg.auth == Auth::OpenAI || msgs.is_empty() {
            return Ok(Usage::default());
        }
        let body = self.ping_body(system, tools, msgs);
        let h = self.headers(false)?;
        let never = AtomicBool::new(false);
        let r = post(&self.http, &anthropic_url(&self.cfg.base_url), &h, &body, &never, &mut |_| {})?;
        let v: Value = serde_json::from_reader(r.into_reader()).map_err(|e| e.to_string())?;
        let mut u = Usage::default();
        read_usage(&v["usage"], &mut u);
        Ok(u)
    }

    /// List the provider's models, with context windows where reported.
    pub fn models(&mut self) -> Res<Vec<ModelInfo>> {
        self.models_within(Duration::from_secs(10))
    }

    pub fn models_within(&mut self, limit: Duration) -> Res<Vec<ModelInfo>> {
        let base = self.cfg.base_url.clone();
        let url = match self.cfg.auth {
            Auth::OpenAI => format!("{base}/models"),
            _ if base.ends_with("/v1") => format!("{base}/models?limit=1000"),
            _ => format!("{base}/v1/models?limit=1000"),
        };
        let mut req = self.http.get(&url).timeout(limit);
        for (k, v) in self.headers(false)? {
            req = req.set(k, &v);
        }
        let v: Value = match req.call() {
            Ok(r) => serde_json::from_reader(r.into_reader()).map_err(|e| e.to_string())?,
            Err(ureq::Error::Status(c, r)) => {
                return Err(format!("HTTP {c}: {}", api_error(&r.into_string().unwrap_or_default())));
            }
            Err(e) => return Err(e.to_string()),
        };
        const SKIP: [&str; 7] = ["embed", "tts", "whisper", "dall-e", "moderation", "transcribe", "image"];
        let mut out: Vec<ModelInfo> = v["data"]
            .as_array()
            .or(v["models"].as_array())
            .into_iter()
            .flatten()
            .filter_map(|m| {
                let id = m["id"].as_str().or(m["name"].as_str())?;
                let ctx = ["max_input_tokens", "context_length", "context_window", "max_model_len", "max_context_length"]
                    .iter()
                    .find_map(|k| m[*k].as_u64())
                    .or(m["top_provider"]["context_length"].as_u64());
                Some(ModelInfo { id: id.into(), ctx })
            })
            .filter(|m| !SKIP.iter().any(|s| m.id.contains(s)))
            .collect();
        // Anthropic lists newest first; sort the rest by name.
        if self.cfg.auth == Auth::OpenAI {
            out.sort_by(|a, b| a.id.cmp(&b.id));
        }
        Ok(out)
    }

    /// The context a local server actually runs the model with, which its
    /// OpenAI-style model list doesn't say: Ollama (the loaded size, else the
    /// model's own), LM Studio, then llama.cpp's server settings.
    pub fn local_ctx(&self, model: &str) -> Option<u64> {
        let b = &self.cfg.base_url;
        let local = ["localhost", "127.0.0.1", "0.0.0.0", "[::1]", ".local", "ollama"].iter().any(|h| b.contains(h));
        if self.cfg.auth != Auth::OpenAI || !local {
            return None;
        }
        let root = b.trim_end_matches('/').trim_end_matches("/v1");
        let get = |path: &str| -> Option<Value> {
            let r = self.http.get(&format!("{root}{path}")).timeout(Duration::from_secs(2)).call().ok()?;
            serde_json::from_reader(r.into_reader()).ok()
        };
        if let Some(ps) = get("/api/ps") {
            let loaded = ps["models"].as_array().into_iter().flatten().find(|m| m["name"] == model || m["model"] == model);
            if let Some(n) = loaded.and_then(|m| m["context_length"].as_u64()) {
                return Some(n);
            }
            let r = self.http.post(&format!("{root}/api/show")).timeout(Duration::from_secs(2));
            let v: Value = serde_json::from_reader(r.send_string(&json!({"model": model}).to_string()).ok()?.into_reader()).ok()?;
            return v["model_info"].as_object()?.iter().find(|(k, _)| k.ends_with(".context_length")).and_then(|(_, v)| v.as_u64());
        }
        if let Some(m) = get(&format!("/api/v0/models/{model}")) {
            return m["loaded_context_length"].as_u64().or(m["max_context_length"].as_u64());
        }
        get("/props").and_then(|p| p["default_generation_settings"]["n_ctx"].as_u64().or(p["n_ctx"].as_u64()))
    }

    fn ping_body(&self, system: &str, tools: &Value, msgs: &mut Vec<Value>) -> String {
        let last = msgs.len() - 1;
        let placeholder = msgs[last]["role"] == "assistant";
        if placeholder {
            msgs.push(json!({"role": "user", "content": [{"type": "text", "text": "."}]}));
        }
        let body = self.anthropic_body(system, tools, msgs, &Mode::Plain, Some(last), true);
        if placeholder {
            msgs.pop();
        }
        body
    }

    pub fn send(
        &mut self,
        system: &str,
        tools: &Value,
        msgs: &mut [Value],
        cancel: &Arc<AtomicBool>,
        on: &mut dyn FnMut(Delta),
    ) -> Res<Reply> {
        if self.cfg.auth == Auth::OpenAI {
            let body = self.openai_body(system, tools, msgs);
            let h = self.headers(false)?;
            let url = format!("{}/chat/completions", self.cfg.base_url);
            return run_stream(&self.http, url, h, body, true, cancel, on);
        }
        let n = msgs.len();
        if self.threads {
            // take(): any failure below leaves no thread, so the next request replays.
            if let Some(prev) = self.prev.take().filter(|_| self.sent <= n) {
                match self.stream(system, tools, msgs, Mode::Continue(prev), cancel, on) {
                    Ok(r) => return Ok(self.keep(r, n)),
                    Err(e) if thread_error(&e) => {
                        if e.contains("thread_unsupported_request") || e.contains("fingerprint") {
                            self.threads = false;
                        }
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        if self.threads {
            match self.stream(system, tools, msgs, Mode::Create, cancel, on) {
                Ok(r) => return Ok(self.keep(r, n)),
                Err(e) if thread_error(&e) => self.threads = false,
                Err(e) => return Err(e),
            }
        }
        self.stream(system, tools, msgs, Mode::Plain, cancel, on)
    }

    fn keep(&mut self, r: Reply, n: usize) -> Reply {
        // A refusal, an empty reply or a fallback model's reply isn't stored
        // in the thread (or isn't kept by us): replay next time.
        let stored = !r.id.is_empty()
            && r.stop != "refusal"
            && !r.content.is_empty()
            && (r.model.is_empty() || r.model == self.cfg.model);
        self.prev = stored.then(|| r.id.clone());
        self.sent = n + 1;
        r
    }

    fn stream(
        &mut self,
        system: &str,
        tools: &Value,
        msgs: &mut [Value],
        mode: Mode,
        cancel: &Arc<AtomicBool>,
        on: &mut dyn FnMut(Delta),
    ) -> Res<Reply> {
        let mark = matches!(mode, Mode::Plain).then(|| msgs.len().saturating_sub(1));
        let body = self.anthropic_body(system, tools, msgs, &mode, mark, false);
        let h = self.headers(!matches!(mode, Mode::Plain))?;
        let mut r = match run_stream(&self.http, anthropic_url(&self.cfg.base_url), h.clone(), body, false, cancel, on) {
            // A provider or model that rejects the thinking display: drop it once.
            Err(e) if e.starts_with("HTTP 400") && e.contains("thinking") && self.cfg.show_thinking => {
                self.cfg.show_thinking = false;
                let body = self.anthropic_body(system, tools, msgs, &mode, mark, false);
                run_stream(&self.http, anthropic_url(&self.cfg.base_url), h, body, false, cancel, on)?
            }
            r => r?,
        };
        // Empty text blocks are rejected when replayed.
        r.content.retain(|b| b["type"] != "text" || b["text"].as_str().is_some_and(|t| !t.is_empty()));
        Ok(r)
    }

    fn headers(&mut self, thread: bool) -> Res<Vec<(&'static str, String)>> {
        let mut h = vec![];
        let key = &self.cfg.api_key;
        match self.cfg.auth {
            Auth::Claude => h.push(("authorization", format!("Bearer {}", claude_token(&mut self.token)?))),
            Auth::Anthropic if !key.is_empty() => h.push(("x-api-key", key.clone())),
            Auth::OpenAI if !key.is_empty() => h.push(("authorization", format!("Bearer {key}"))),
            _ => {}
        }
        if self.cfg.auth != Auth::OpenAI {
            h.push(("anthropic-version", "2023-06-01".into()));
            let mut betas = vec![];
            if self.cfg.auth == Auth::Claude {
                betas.push("oauth-2025-04-20");
            }
            if self.cfg.fallbacks {
                betas.push("server-side-fallback-2026-07-01");
            }
            if thread {
                betas.push(THREADS_BETA);
            }
            if !betas.is_empty() {
                h.push(("anthropic-beta", betas.join(",")));
            }
        }
        Ok(h)
    }

    fn anthropic_body(
        &self,
        system: &str,
        tools: &Value,
        msgs: &mut [Value],
        mode: &Mode,
        mark: Option<usize>,
        ping: bool,
    ) -> String {
        let max = if ping { 0 } else { self.cfg.max_tokens.max(1) };
        let mut b = json!({"model": self.cfg.model, "max_tokens": max, "stream": !ping});
        if !matches!(mode, Mode::Continue(_)) {
            let mut sys = vec![];
            if self.cfg.auth == Auth::Claude {
                sys.push(json!({"type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude."}));
            }
            // Breakpoint 1: tools + system, stable for the whole session.
            sys.push(json!({"type": "text", "text": system, "cache_control": {"type": "ephemeral"}}));
            b["system"] = sys.into();
            b["tools"] = tools.clone();
        }
        if let Some(e) = &self.cfg.effort {
            b["output_config"] = json!({"effort": e});
        }
        if self.cfg.fallbacks {
            b["fallbacks"] = "default".into();
        }
        if self.cfg.fast {
            b["speed"] = "fast".into();
        }
        // Readable thinking summaries instead of empty blocks, so the UI can
        // show reasoning live. Only on models that think by default anyway.
        if self.cfg.show_thinking && thinks_by_default(&self.cfg.model) {
            b["thinking"] = json!({"type": "adaptive", "display": "summarized"});
        }
        match mode {
            // Breakpoint 2: the end of the conversation, so the next request
            // reads everything up to here from cache.
            Mode::Plain => {
                let i = mark.unwrap_or(msgs.len().saturating_sub(1));
                mark_at(msgs, i, true);
                let s = splice(b, "messages", msgs);
                mark_at(msgs, i, false);
                s
            }
            // Threads can't move breakpoints, so use top-level automatic caching.
            Mode::Create => {
                b["thread"] = json!({"type": "create"});
                b["cache_control"] = json!({"type": "ephemeral"});
                splice(b, "messages", msgs)
            }
            Mode::Continue(prev) => {
                b["thread"] = json!({"type": "continue", "previous_message_id": prev});
                b["cache_control"] = json!({"type": "ephemeral"});
                splice(b, "messages", &msgs[self.sent.min(msgs.len())..])
            }
        }
    }

    fn openai_body(&self, system: &str, tools: &Value, msgs: &[Value]) -> String {
        let tools: Vec<Value> = tools
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|t| json!({"type": "function", "function": {"name": t["name"], "description": t["description"], "parameters": t["input_schema"]}}))
                    .collect()
            })
            .unwrap_or_default();
        let mut b = json!({
            "model": self.cfg.model,
            "stream": true,
            "stream_options": {"include_usage": true},
            "tools": tools,
            "messages": to_openai(system, msgs),
        });
        if self.cfg.max_tokens > 0 {
            b["max_tokens"] = self.cfg.max_tokens.into();
        }
        if let Some(e) = &self.cfg.effort {
            b["reasoning_effort"] = e.as_str().into();
        }
        if self.cfg.base_url.contains("api.openai.com") && !self.cache_key.is_empty() {
            b["prompt_cache_key"] = self.cache_key.as_str().into();
        }
        b.to_string()
    }
}

/// One connection pool for every Api (main agent, subagents, discovery,
/// login), so warm TLS connections get reused.
pub fn shared_http() -> ureq::Agent {
    static A: OnceLock<ureq::Agent> = OnceLock::new();
    A.get_or_init(|| {
        ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(30))
            .timeout_read(Duration::from_secs(600))
            .max_idle_connections_per_host(8)
            .build()
    })
    .clone()
}

enum Wire {
    D(Delta),
    End(Res<Reply>),
}

/// POST and parse on a reader thread so an interrupt returns at once,
/// even while the server is silent; the abandoned stream just ends.
fn run_stream(
    http: &ureq::Agent,
    url: String,
    headers: Vec<(&'static str, String)>,
    body: String,
    openai: bool,
    cancel: &Arc<AtomicBool>,
    on: &mut dyn FnMut(Delta),
) -> Res<Reply> {
    let (tx, rx) = mpsc::channel();
    let (http, c) = (http.clone(), cancel.clone());
    std::thread::spawn(move || {
        let mut send = |d| {
            let _ = tx.send(Wire::D(d));
        };
        let r = post(&http, &url, &headers, &body, &c, &mut send).and_then(|resp| {
            let r = BufReader::with_capacity(16 << 10, resp.into_reader());
            if openai { parse_openai(r, &c, &mut send) } else { parse_anthropic(r, &c, &mut send) }
        });
        let _ = tx.send(Wire::End(r));
    });
    loop {
        match rx.recv_timeout(Duration::from_millis(20)) {
            Ok(Wire::D(d)) => on(d),
            Ok(Wire::End(r)) => return r,
            Err(mpsc::RecvTimeoutError::Timeout) if cancel.load(Relaxed) => return Err(INTERRUPTED.into()),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(_) => return Err("stream reader stopped".into()),
        }
    }
}

/// The host a request went to, for errors: which provider said no.
fn host(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    rest.split('/').next().unwrap_or(rest)
}

fn post(
    http: &ureq::Agent,
    url: &str,
    headers: &[(&str, String)],
    body: &str,
    cancel: &AtomicBool,
    on: &mut dyn FnMut(Delta),
) -> Res<ureq::Response> {
    let mut wait = 1;
    for attempt in 0.. {
        let mut req = http.post(url).set("content-type", "application/json");
        for (k, v) in headers {
            req = req.set(k, v);
        }
        let (retry, msg, after) = match req.send_string(body) {
            Ok(r) => return Ok(r),
            Err(ureq::Error::Status(code, r)) => {
                let after = r.header("retry-after").and_then(|s| s.trim().parse::<u64>().ok());
                let text = r.into_string().unwrap_or_default();
                (matches!(code, 408 | 409 | 429 | 500..=599), format!("HTTP {code}: {} ({})", api_error(&text), host(url)), after)
            }
            Err(e) => (true, e.to_string(), None),
        };
        if !retry || attempt >= 4 {
            return Err(msg);
        }
        let secs = after.unwrap_or(wait).min(60);
        on(Delta::Retry(format!("{msg} (retrying in {secs}s)")));
        for _ in 0..secs * 10 {
            if cancel.load(Relaxed) {
                return Err(INTERRUPTED.into());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        wait *= 2;
    }
    unreachable!()
}

/// Models whose thinking is on even when the request omits `thinking`.
fn thinks_by_default(model: &str) -> bool {
    ["opus-5", "sonnet-5", "fable", "mythos", "haiku-5"].iter().any(|k| model.contains(k))
}

fn thread_error(e: &str) -> bool {
    e.starts_with("HTTP 4") && e.to_ascii_lowercase().contains("thread")
}

fn anthropic_url(base: &str) -> String {
    if base.ends_with("/v1") { format!("{base}/messages") } else { format!("{base}/v1/messages") }
}

fn api_error(body: &str) -> String {
    let Ok(v) = serde_json::from_str::<Value>(body) else {
        return body.chars().take(500).collect();
    };
    let msg = v["error"]["message"].as_str().or(v["message"].as_str()).unwrap_or(body);
    match v["error"]["details"]["error_code"].as_str() {
        Some(code) => format!("{msg} [{code}]"),
        None => msg.to_string(),
    }
}

/// Serialize `b` with `key: v` appended, without cloning `v` into a Value.
pub fn splice(b: Value, key: &str, v: &[Value]) -> String {
    let mut s = b.to_string();
    s.pop();
    s.push_str(&format!(",\"{key}\":"));
    s.push_str(&serde_json::to_string(v).unwrap_or_else(|_| "[]".into()));
    s.push('}');
    s
}

fn mark_at(msgs: &mut [Value], i: usize, on: bool) {
    let Some(m) = msgs.get_mut(i) else { return };
    if let Some(s) = m["content"].as_str().map(str::to_owned) {
        m["content"] = json!([{"type": "text", "text": s}]);
    }
    if let Some(b) = m["content"].as_array_mut().and_then(|a| a.last_mut()).and_then(|b| b.as_object_mut()) {
        if on {
            b.insert("cache_control".into(), json!({"type": "ephemeral"}));
        } else {
            b.remove("cache_control");
        }
    }
}

fn blocks(m: &Value) -> Vec<Value> {
    match &m["content"] {
        Value::String(s) => vec![json!({"type": "text", "text": s})],
        Value::Array(a) => a.clone(),
        _ => vec![],
    }
}

pub fn result_text(c: &Value) -> String {
    match c {
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

fn to_openai(system: &str, msgs: &[Value]) -> Vec<Value> {
    let mut out = vec![json!({"role": "system", "content": system})];
    for m in msgs {
        let bs = blocks(m);
        let text: Vec<&str> = bs.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect();
        let text = text.join("\n");
        if m["role"] == "assistant" {
            let calls: Vec<Value> = bs
                .iter()
                .filter(|b| b["type"] == "tool_use")
                .map(|b| json!({"id": b["id"], "type": "function", "function": {"name": b["name"], "arguments": b["input"].to_string()}}))
                .collect();
            let mut o = json!({"role": "assistant", "content": if text.is_empty() { Value::Null } else { text.into() }});
            if !calls.is_empty() {
                o["tool_calls"] = calls.into();
            }
            out.push(o);
        } else {
            // Tool messages are text-only here: images they carried follow as a user message.
            let mut parts: Vec<Value> = vec![];
            for b in bs.iter().filter(|b| b["type"] == "tool_result") {
                out.push(json!({"role": "tool", "tool_call_id": b["tool_use_id"], "content": result_text(&b["content"])}));
                parts.extend(b["content"].as_array().into_iter().flatten().filter_map(image_part));
            }
            parts.extend(bs.iter().filter_map(image_part));
            if parts.is_empty() {
                if !text.is_empty() {
                    out.push(json!({"role": "user", "content": text}));
                }
            } else {
                if !text.is_empty() {
                    parts.insert(0, json!({"type": "text", "text": text}));
                }
                out.push(json!({"role": "user", "content": parts}));
            }
        }
    }
    out
}

fn image_part(b: &Value) -> Option<Value> {
    if b["type"] != "image" {
        return None;
    }
    let s = &b["source"];
    let url = format!("data:{};base64,{}", s["media_type"].as_str()?, s["data"].as_str()?);
    Some(json!({"type": "image_url", "image_url": {"url": url}}))
}

fn sse_data(line: &str) -> Option<&str> {
    line.strip_prefix("data:").map(str::trim)
}

fn append(b: &mut Value, k: &str, t: &str) {
    match b.get_mut(k) {
        Some(Value::String(s)) => s.push_str(t),
        _ => b[k] = t.into(),
    }
}

fn parse_input(s: &str) -> Value {
    if s.trim().is_empty() {
        return json!({});
    }
    serde_json::from_str(s).unwrap_or_else(|_| json!({"_invalid_json": s}))
}

fn parse_anthropic(r: impl BufRead, cancel: &AtomicBool, on: &mut dyn FnMut(Delta)) -> Res<Reply> {
    let (mut content, mut bufs): (Vec<Value>, Vec<String>) = (vec![], vec![]);
    let (mut usage, mut stop, mut id, mut model) = (Usage::default(), String::new(), String::new(), String::new());
    for line in r.lines() {
        if cancel.load(Relaxed) {
            return Err(INTERRUPTED.into());
        }
        let line = line.map_err(|e| format!("stream: {e}"))?;
        let Some(d) = sse_data(&line) else { continue };
        let Ok(v) = serde_json::from_str::<Value>(d) else { continue };
        let i = v["index"].as_u64().unwrap_or(0) as usize;
        match v["type"].as_str().unwrap_or("") {
            "message_start" => {
                let m = &v["message"];
                id = m["id"].as_str().unwrap_or("").into();
                model = m["model"].as_str().unwrap_or("").into();
                read_usage(&m["usage"], &mut usage);
            }
            "content_block_start" => {
                let b = v["content_block"].clone();
                match b["type"].as_str().unwrap_or("") {
                    "text" => on(Delta::TextStart),
                    "thinking" | "redacted_thinking" => on(Delta::Thinking),
                    "tool_use" => on(Delta::Tool(b["name"].as_str().unwrap_or("").into())),
                    _ => {}
                }
                content.push(b);
                bufs.push(String::new());
            }
            "content_block_delta" if i < content.len() => {
                let (b, dl) = (&mut content[i], &v["delta"]);
                let s = |k: &str| dl[k].as_str().unwrap_or("");
                match s("type") {
                    "text_delta" => {
                        append(b, "text", s("text"));
                        on(Delta::Text(s("text").into()));
                    }
                    "thinking_delta" => {
                        append(b, "thinking", s("thinking"));
                        if !s("thinking").is_empty() {
                            on(Delta::ThinkingText(s("thinking").into()));
                        }
                    }
                    "signature_delta" => append(b, "signature", s("signature")),
                    "input_json_delta" => bufs[i].push_str(s("partial_json")),
                    _ => {}
                }
            }
            "content_block_stop" if i < content.len() => {
                if content[i]["type"] == "tool_use" {
                    content[i]["input"] = parse_input(&bufs[i]);
                    on(Delta::ToolReady(content[i].clone()));
                }
            }
            "message_delta" => {
                if let Some(s) = v["delta"]["stop_reason"].as_str() {
                    stop = s.into();
                }
                read_usage(&v["usage"], &mut usage);
            }
            "error" => return Err(format!("stream error: {}", v["error"]["message"].as_str().unwrap_or(d))),
            _ => {}
        }
    }
    Ok(Reply { id, model, content, stop, usage })
}

fn read_usage(u: &Value, out: &mut Usage) {
    let f = |k: &str| u[k].as_u64();
    if let Some(n) = f("input_tokens") {
        out.input = n;
    }
    if let Some(n) = f("cache_read_input_tokens") {
        out.cache_read = n;
    }
    if let Some(n) = f("cache_creation_input_tokens") {
        out.cache_write = n;
    }
    if let Some(n) = f("output_tokens") {
        out.output = n;
    }
}

fn parse_openai(r: impl BufRead, cancel: &AtomicBool, on: &mut dyn FnMut(Delta)) -> Res<Reply> {
    let mut text = String::new();
    let mut calls: Vec<(String, String, String)> = vec![];
    let (mut usage, mut finish, mut thinking, mut done) = (Usage::default(), String::new(), false, false);
    for line in r.lines() {
        if cancel.load(Relaxed) {
            return Err(INTERRUPTED.into());
        }
        let line = line.map_err(|e| format!("stream: {e}"))?;
        // Keep reading to EOF after [DONE] so the connection goes back to the pool.
        let Some(d) = sse_data(&line).filter(|_| !done) else { continue };
        if d == "[DONE]" {
            done = true;
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(d) else { continue };
        if v.get("error").is_some_and(|e| !e.is_null()) {
            return Err(format!("stream error: {}", v["error"]["message"].as_str().unwrap_or(d)));
        }
        let u = &v["usage"];
        if u.is_object() {
            let cached = u["prompt_tokens_details"]["cached_tokens"]
                .as_u64()
                .or(u["prompt_cache_hit_tokens"].as_u64())
                .unwrap_or(0);
            usage.cache_read = cached;
            usage.input = u["prompt_tokens"].as_u64().unwrap_or(0).saturating_sub(cached);
            usage.output = u["completion_tokens"].as_u64().unwrap_or(0);
        }
        let ch = &v["choices"][0];
        let dl = &ch["delta"];
        if let Some(t) = dl["content"].as_str().filter(|t| !t.is_empty()) {
            if text.is_empty() {
                on(Delta::TextStart);
            }
            text.push_str(t);
            on(Delta::Text(t.into()));
        }
        if let Some(r) = dl["reasoning_content"].as_str().or(dl["reasoning"].as_str()).filter(|s| !s.is_empty()) {
            if !thinking {
                thinking = true;
                on(Delta::Thinking);
            }
            on(Delta::ThinkingText(r.into()));
        }
        for tc in dl["tool_calls"].as_array().into_iter().flatten() {
            let i = tc["index"].as_u64().unwrap_or(calls.len() as u64) as usize;
            if calls.len() <= i {
                // Calls stream one after another: the previous one is complete,
                // so it can start running while the rest streams.
                if let Some((id, name, args)) = calls.last().filter(|c| !c.1.is_empty()) {
                    let id = if id.is_empty() { format!("call_{}", calls.len() - 1) } else { id.clone() };
                    on(Delta::ToolReady(json!({"type": "tool_use", "id": id, "name": name, "input": parse_input(args)})));
                }
                calls.resize(i + 1, Default::default());
            }
            if let Some(id) = tc["id"].as_str() {
                calls[i].0 = id.into();
            }
            if let Some(n) = tc["function"]["name"].as_str() {
                calls[i].1.push_str(n);
                on(Delta::Tool(n.into()));
            }
            if let Some(a) = tc["function"]["arguments"].as_str() {
                calls[i].2.push_str(a);
            }
        }
        if let Some(f) = ch["finish_reason"].as_str() {
            finish = f.into();
        }
    }
    let mut content = vec![];
    if !text.is_empty() {
        content.push(json!({"type": "text", "text": text}));
    }
    for (i, (id, name, args)) in calls.iter().enumerate().filter(|(_, c)| !c.1.is_empty()) {
        let id = if id.is_empty() { format!("call_{i}") } else { id.clone() };
        content.push(json!({"type": "tool_use", "id": id, "name": name, "input": parse_input(args)}));
    }
    let stop = if content.iter().any(|b| b["type"] == "tool_use") {
        "tool_use"
    } else if finish == "length" {
        "max_tokens"
    } else {
        "end_turn"
    };
    Ok(Reply { id: String::new(), model: String::new(), content, stop: stop.into(), usage })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect(f: impl FnOnce(&mut dyn FnMut(Delta)) -> Res<Reply>) -> (Reply, String, usize) {
        let (mut text, mut ready) = (String::new(), 0);
        let r = f(&mut |d| match d {
            Delta::Text(t) => text.push_str(&t),
            Delta::ToolReady(_) => ready += 1,
            _ => {}
        })
        .unwrap();
        (r, text, ready)
    }

    #[test]
    fn anthropic_stream() {
        let sse = r#"event: message_start
data: {"type":"message_start","message":{"id":"msg_1","model":"m","usage":{"input_tokens":5,"cache_read_input_tokens":100,"cache_creation_input_tokens":7,"output_tokens":1}}}

data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}
data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig"}}
data: {"type":"content_block_stop","index":0}
data: {"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}
data: {"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Hel"}}
data: {"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"lo"}}
data: {"type":"content_block_stop","index":1}
data: {"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"t1","name":"bash","input":{}}}
data: {"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"command\":"}}
data: {"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"\"ls\"}"}}
data: {"type":"content_block_stop","index":2}
data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":42}}
data: {"type":"message_stop"}
"#;
        let c = AtomicBool::new(false);
        let (r, text, ready) = collect(|on| parse_anthropic(sse.as_bytes(), &c, on));
        assert_eq!((text.as_str(), ready, r.id.as_str()), ("Hello", 1, "msg_1"));
        assert_eq!(r.stop, "tool_use");
        assert_eq!(r.content[0]["signature"], "sig");
        assert_eq!(r.content[2]["input"]["command"], "ls");
        assert_eq!((r.usage.input, r.usage.cache_read, r.usage.cache_write, r.usage.output), (5, 100, 7, 42));
    }

    #[test]
    fn openai_stream() {
        let sse = r#"data: {"choices":[{"delta":{"content":"Hi"}}]}
data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"read","arguments":"{\"pa"}}]}}]}
data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"th\":\"a\"}"}}]}}]}
data: {"choices":[{"delta":{"tool_calls":[{"index":1,"id":"c2","function":{"name":"read","arguments":"{\"path\":\"b\"}"}}]},"finish_reason":"tool_calls"}]}
data: {"choices":[],"usage":{"prompt_tokens":50,"completion_tokens":9,"prompt_tokens_details":{"cached_tokens":40}}}
data: [DONE]
"#;
        let c = AtomicBool::new(false);
        let (r, text, ready) = collect(|on| parse_openai(sse.as_bytes(), &c, on));
        assert_eq!(text, "Hi");
        // The first call is handed over as soon as the second one starts.
        assert_eq!(ready, 1);
        assert_eq!(r.content[2]["input"]["path"], "b");
        assert_eq!(r.stop, "tool_use");
        assert_eq!(r.content[1]["input"]["path"], "a");
        assert_eq!((r.usage.input, r.usage.cache_read, r.usage.output), (10, 40, 9));
    }

    #[test]
    fn openai_history() {
        let msgs = vec![
            json!({"role": "user", "content": [{"type": "text", "text": "q"}]}),
            json!({"role": "assistant", "content": [{"type": "thinking", "thinking": ""}, {"type": "tool_use", "id": "a", "name": "bash", "input": {"command": "ls"}}]}),
            json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "a", "content": "x"}]}),
        ];
        let o = to_openai("sys", &msgs);
        assert_eq!(o.len(), 4);
        assert_eq!(o[2]["tool_calls"][0]["function"]["arguments"], "{\"command\":\"ls\"}");
        assert_eq!(o[3]["role"], "tool");
    }

    #[test]
    fn cache_marker_is_removed() {
        let mut m = vec![json!({"role": "user", "content": "hi"})];
        mark_at(&mut m, 0, true);
        assert!(m[0]["content"][0]["cache_control"].is_object());
        mark_at(&mut m, 0, false);
        assert_eq!(m[0], json!({"role": "user", "content": [{"type": "text", "text": "hi"}]}));
    }

    #[test]
    fn ping_body_keeps_prefix() {
        let mut cfg = crate::config::Config {
            raw: serde_json::Value::Null,
            auth: Auth::Anthropic,
            base_url: "x".into(),
            api_key: String::new(),
            model: "m".into(),
            max_tokens: 100,
            effort: Some("high".into()),
            compact_at: 1,
            fallbacks: false,
            threads: true,
            eager: false,
            fast: false,
            keepalive_min: 30,
            compact_auto: false,
            compact_cap: 1,
            search_key: None,
            subagent_model: None,
            show_thinking: true,
        };
        cfg.fast = true;
        let api = Api::new(cfg);
        let mut msgs = vec![
            json!({"role": "user", "content": [{"type": "text", "text": "q"}]}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "a"}]}),
        ];
        let b: Value = serde_json::from_str(&api.ping_body("sys", &json!([]), &mut msgs)).unwrap();
        assert_eq!((b["max_tokens"].as_u64(), b["stream"].as_bool()), (Some(0), Some(false)));
        assert_eq!((b["speed"].as_str(), b["output_config"]["effort"].as_str()), (Some("fast"), Some("high")));
        let m = b["messages"].as_array().unwrap();
        assert_eq!(m.len(), 3);
        assert!(m[1]["content"][0]["cache_control"].is_object());
        assert_eq!(m[2]["role"], "user");
        assert!(b.get("thread").is_none());
        assert_eq!(msgs.len(), 2);
        assert!(msgs[1]["content"][0].get("cache_control").is_none());
    }

    #[test]
    fn thread_errors() {
        assert!(thread_error("HTTP 404: thread expired [thread_not_found]"));
        assert!(!thread_error("HTTP 404: model not found"));
        assert_eq!(api_error(r#"{"error":{"message":"m","details":{"error_code":"thread_not_found"}}}"#), "m [thread_not_found]");
    }
}
